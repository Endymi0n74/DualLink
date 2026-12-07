mod adb;
mod logger;
mod monitor;
mod network;
mod proc;

use std::sync::Arc;
use tauri::{
    image::Image,
    menu::{MenuBuilder, MenuItemBuilder},
    tray::TrayIconBuilder,
    Emitter, Manager,
};
use tokio::sync::RwLock;

use monitor::{FailoverConfig, FailoverState, MonitorState, Settings};
use network::{AdapterDetails, NetworkAdapter};

struct AppState {
    monitor_state: Arc<RwLock<MonitorState>>,
    settings: Arc<RwLock<Settings>>,
}

/// Exécute un appel bloquant (PowerShell, ping.exe) hors du runtime async.
///
/// Les commandes Tauri tournent sur le runtime Tokio: y appeler
/// `Command::output()` bloquerait un worker du pool, donc toutes les autres
/// commandes et l'émission des événements de monitoring. La fermeture doit
/// renvoyer `Result<T, String>`: les erreurs sont formatées sur place et
/// simplement remontées à l'appelant.
async fn blocking<T, F>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tauri::async_runtime::spawn_blocking(f).await {
        Ok(result) => result,
        Err(join_err) => Err(format!("Blocking task failed: {join_err}")),
    }
}

/// Journalise une commande réseau qui renvoie `Result<(), String>`.
fn log_unit_result(cmd: &str, result: &Result<(), String>) {
    if let Err(e) = result {
        logger::log_file(&format!("CMD {cmd} ERROR: {e}"));
    }
}

/// Applique les métriques nominales: primaire=10, secondaire=100.
///
/// Trois chemins les rétablissent (activation, désactivation, sortie de
/// l'app): une seule implémentation évite qu'ils divergent.
async fn set_nominal_metrics(primary_index: u32, secondary_index: u32) -> Result<(), String> {
    blocking(move || {
        network::set_routing_metric(primary_index, network::METRIC_PRIMARY)
            .map_err(|e| format!("{e:#}"))?;
        network::set_routing_metric(secondary_index, network::METRIC_SECONDARY)
            .map_err(|e| format!("{e:#}"))
    })
    .await
}

// ─── Tauri Commands ───────────────────────────────────────────────

#[tauri::command]
async fn list_adapters() -> Result<Vec<NetworkAdapter>, String> {
    logger::log_file("CMD list_adapters");

    let result = blocking(|| network::list_adapters().map_err(|e| format!("{e:#}"))).await;

    match &result {
        Ok(adapters) => logger::log_file(&format!("CMD list_adapters: {} found", adapters.len())),
        Err(e) => logger::log_file(&format!("CMD list_adapters ERROR: {e}")),
    }

    result
}

#[tauri::command]
async fn enable_adapter(name: String) -> Result<(), String> {
    logger::log_file(&format!("CMD enable_adapter: {name}"));
    let label = format!("enable_adapter '{name}'");

    let result =
        blocking(move || network::enable_adapter(&name).map_err(|e| format!("{e:#}"))).await;

    log_unit_result(&label, &result);
    result
}

#[tauri::command]
async fn disable_adapter(name: String) -> Result<(), String> {
    logger::log_file(&format!("CMD disable_adapter: {name}"));
    let label = format!("disable_adapter '{name}'");

    let result =
        blocking(move || network::disable_adapter(&name).map_err(|e| format!("{e:#}"))).await;

    log_unit_result(&label, &result);
    result
}

#[tauri::command]
async fn configure_load_balancing(primary_index: u32, secondary_index: u32) -> Result<(), String> {
    logger::log_file(&format!(
        "CMD configure_load_balancing: {primary_index} / {secondary_index}"
    ));

    // Ce n'est pas du load balancing: une destination ne suit qu'une seule
    // interface, la plus basse métrique. C'est une répartition de priorité.
    let result = blocking(move || {
        network::configure_load_balancing(primary_index, secondary_index)
            .map_err(|e| format!("{e:#}"))
    })
    .await;

    log_unit_result(
        &format!("configure_load_balancing({primary_index}, {secondary_index})"),
        &result,
    );
    result
}

#[tauri::command]
async fn enable_auto_failover(
    state: tauri::State<'_, AppState>,
    primary_index: u32,
    secondary_index: u32,
    primary_name: String,
    secondary_name: String,
) -> Result<FailoverState, String> {
    logger::log_file(&format!(
        "CMD enable_auto_failover: {primary_name}({primary_index}) -> {secondary_name}({secondary_index})"
    ));

    // Toute activation modifie la table de routage (métriques, routes):
    // refusée sans élévation, avec un message clair plutôt qu'une sortie
    // PowerShell tronquée.
    network::ensure_elevated().map_err(|e| e.to_string())?;

    // La route hôte de test exige une adresse IPv4 numérique: `route.exe`
    // refuse un nom d'hôte. Sans résolution, chaque sonde échouerait et le
    // failover basculerait sur le secondaire alors que le primaire répond.
    let ping_target = state.settings.read().await.ping_target.clone();
    let resolved = blocking({
        let target = ping_target.clone();
        move || network::resolve_ipv4(&target).map_err(|e| format!("{e:#}"))
    })
    .await;

    let probe_target = match resolved {
        Ok(ip) => ip,
        Err(e) => {
            let msg = format!(
                "Cible de test '{ping_target}' introuvable en IPv4: \
                 le failover automatique ne peut pas être activé ({e:#})"
            );
            logger::log_file(&format!("ERROR enable_auto_failover: {msg}"));
            return Err(msg);
        }
    };

    // Résolution des identifiants de route du primaire AVANT toute modification:
    // sans IP ni passerelle, la route hôte de test ne peut pas être créée et le
    // failover testerait la route par défaut, donc le secondaire. Mieux vaut
    // refuser l'activation que d'activer un failover qui ne fonctionne pas.
    let primary_details = blocking({
        let name = primary_name.clone();
        move || network::get_adapter_details(&name).map_err(|e| format!("{e:#}"))
    })
    .await?;

    if primary_details.default_gateway.trim().is_empty() || primary_details.default_gateway == "N/A"
    {
        let msg = format!(
            "Passerelle introuvable sur '{primary_name}' (if {primary_index}): \
             le failover automatique ne peut pas être activé"
        );
        logger::log_file(&format!("ERROR enable_auto_failover: {msg}"));
        return Err(msg);
    }

    if primary_details.ip_address.trim().is_empty() || primary_details.ip_address == "N/A" {
        let msg = format!(
            "Adresse IP introuvable sur '{primary_name}' (if {primary_index}): \
             le failover automatique ne peut pas être activé"
        );
        logger::log_file(&format!("ERROR enable_auto_failover: {msg}"));
        return Err(msg);
    }

    let gateway = primary_details.default_gateway.clone();
    let primary_ip = primary_details.ip_address.clone();

    // Deux à trois cibles: une cible unique qui filtre l'ICMP faisait basculer
    // un primaire pourtant sain. Les secours complètent la cible de
    // l'utilisateur, sans doublon.
    let probe_targets = monitor::probe_list(std::slice::from_ref(&probe_target), "");

    // Métriques initiales: primaire=10, secondaire=100. Un échec ici est
    // remonté au frontend plutôt que d'ignoré: le failover resterait inactif
    // côté table de routage alors que l'UI afficherait « standby ».
    set_nominal_metrics(primary_index, secondary_index).await?;

    let failover = {
        let mut monitor = state.monitor_state.write().await;
        monitor.failover = FailoverState {
            config: FailoverConfig {
                enabled: true,
                primary_index,
                secondary_index,
                primary_name,
                secondary_name,
                primary_gateway: Some(gateway),
                primary_ip: Some(primary_ip),
                probe_targets,
            },
            is_failed_over: false,
            failover_count: 0,
            last_switch: "Never".to_string(),
        };
        monitor.failover.clone()
    };

    persist_failover(&state, &failover.config).await;
    Ok(failover)
}

#[tauri::command]
async fn disable_auto_failover(state: tauri::State<'_, AppState>) -> Result<FailoverState, String> {
    logger::log_file("CMD disable_auto_failover");

    // Désactivation et lecture de la bascule sous le MÊME verrou d'écriture.
    // Le monitor vérifie `enabled` sous ce verrou avant de publier une bascule
    // (voir monitor.rs): une bascule en cours d'application est donc soit vue
    // ici et restaurée, soit annulée par le monitor. Le verrou est relâché
    // avant toute I/O réseau.
    let (was_failed_over, primary_idx, secondary_idx) = {
        let mut monitor = state.monitor_state.write().await;
        let was = monitor.failover.is_failed_over;
        monitor.failover.config.enabled = false;
        monitor.failover.is_failed_over = false;
        (
            was,
            monitor.failover.config.primary_index,
            monitor.failover.config.secondary_index,
        )
    };
    let mut restore_error: Option<String> = None;

    if was_failed_over {
        // Désactivation TOUJOURS effective, même si la restauration des
        // métriques échoue: avec un `?` ici, la commande renverrait une
        // erreur, le failover resterait actif et l'utilisateur ne pourrait
        // plus jamais le couper. L'échec est loggé et signalé dans
        // `last_switch`, la commande réussit pour que l'UI bascule.
        let restore = set_nominal_metrics(primary_idx, secondary_idx).await;

        match restore {
            Ok(()) => {
                logger::log_file("CMD disable_auto_failover: restored primary metrics");
            }
            Err(e) => {
                logger::log_file(&format!(
                    "ERROR disable_auto_failover: restoration des metriques impossible: {e}"
                ));
                restore_error = Some(e);
            }
        }
    }

    let failover = {
        let mut monitor = state.monitor_state.write().await;
        if let Some(e) = restore_error {
            monitor.failover.last_switch = format!(
                "{} | WARN failover desactive mais metriques non restaurees: {e}",
                monitor.failover.last_switch
            );
        }
        monitor.failover.clone()
    };

    persist_failover(&state, &failover.config).await;
    Ok(failover)
}

#[tauri::command]
async fn get_settings(state: tauri::State<'_, AppState>) -> Result<Settings, String> {
    let s = state.settings.read().await;
    Ok(s.clone())
}

#[derive(serde::Serialize)]
struct LogUpdate {
    length: u64,
    content: String,
}

/// Log du jour, seulement s'il a grandi depuis `known_len`.
///
/// L'onglet Logs interrogeait le fichier toutes les 3 s et transférait tout son
/// contenu (des centaines de Ko) même sans nouvelle ligne. `None` évite le
/// transfert, le rendu et le défilement inutiles.
#[tauri::command]
fn get_logs_if_changed(known_len: u64) -> Result<Option<LogUpdate>, String> {
    Ok(logger::read_today_log_since(known_len)
        .map(|(length, content)| LogUpdate { length, content }))
}

/// Élévation du processus courant.
///
/// Alimente la bannière d'avertissement du frontend: sans jeton élevé,
/// toutes les cmdlets Net* et route.exe sont refusées par Windows, et
/// l'utilisateur doit relancer l'app en administrateur pour que les
/// actions aient un effet.
#[tauri::command]
fn get_elevation_status() -> Result<bool, String> {
    Ok(network::is_elevated())
}

/// Version de l'application, lue depuis `Cargo.toml`.
///
/// Le frontend affiche cette valeur: la écrire en dur dans le JS obligerait
/// à toucher deux fichiers à chaque release, et l'affichage finirait par
/// mentir. `CARGO_PKG_VERSION` suit le bump de version du crate.
#[tauri::command]
fn get_app_version() -> Result<String, String> {
    Ok(env!("CARGO_PKG_VERSION").to_string())
}

#[tauri::command]
fn get_log_files() -> Result<Vec<String>, String> {
    Ok(logger::list_log_files())
}

#[tauri::command]
fn get_log_by_date(date: String) -> Result<String, String> {
    Ok(logger::read_log_file(&date))
}

#[tauri::command]
async fn get_all_adapter_details() -> Result<Vec<AdapterDetails>, String> {
    logger::log_file("CMD get_all_adapter_details");

    let result =
        blocking(|| network::get_all_adapter_details().map_err(|e| format!("{e:#}"))).await;

    if let Err(e) = &result {
        logger::log_file(&format!("CMD get_all_adapter_details ERROR: {e}"));
    }

    result
}

#[tauri::command]
async fn save_settings(
    state: tauri::State<'_, AppState>,
    interval_secs: u64,
    ping_target: String,
    adapter_refresh_secs: u64,
    usb_tether_auto: bool,
    adb_path: String,
) -> Result<Settings, String> {
    logger::log_file(&format!(
        "CMD save_settings: interval={interval_secs}s target={ping_target} refresh={adapter_refresh_secs}s usb_auto={usb_tether_auto}"
    ));

    // La validation est appliquée ici comme au chargement: `Settings::load`
    // relit ce fichier au prochain démarrage, un fichier non borné aurait donc
    // un effet différent selon le moment où il est relu.
    // Le failover n'est pas piloté par cet écran: sa configuration est
    // conservée telle quelle, sinon enregistrer un réglage l'effacerait.
    let failover = state.settings.read().await.failover.clone();
    let requested = Settings {
        interval_secs,
        ping_target: ping_target.clone(),
        adapter_refresh_secs,
        usb_tether_auto,
        adb_path,
        failover,
    };
    let new_settings = requested.clone().validated();

    if new_settings.interval_secs != requested.interval_secs
        || new_settings.adapter_refresh_secs != requested.adapter_refresh_secs
        || new_settings.ping_target != requested.ping_target
    {
        logger::log_file(&format!(
            "WARN save_settings: valeurs hors bornes corrigées -> {new_settings:?}"
        ));
    }

    new_settings.save()?;

    let mut s = state.settings.write().await;
    *s = new_settings.clone();
    Ok(new_settings)
}

// ─── Partage USB du téléphone (ADB) ───────────────────────────────

/// Un téléphone connu du serveur ADB.
#[derive(serde::Serialize)]
struct AdbDeviceInfo {
    serial: String,
    state: String,
    ready: bool,
}

/// État de la chaîne ADB, pour l'écran de réglages.
#[derive(serde::Serialize)]
struct AdbStatus {
    adb_path: Option<String>,
    devices: Vec<AdbDeviceInfo>,
}

/// Active le partage USB du téléphone branché (fonction USB en `rndis`).
///
/// Renvoie un message lisible: l'UI l'affiche tel quel.
#[tauri::command]
async fn arm_usb_tethering(state: tauri::State<'_, AppState>) -> Result<String, String> {
    logger::log_file("CMD arm_usb_tethering");
    let adb_path = state.settings.read().await.adb_path.clone();

    let outcome = blocking(move || {
        let mut client = adb::Adb::open(&adb_path)?;
        Ok::<_, String>(client.check())
    })
    .await?;

    let message = match outcome {
        adb::Outcome::Present => "Partage USB déjà actif sur le téléphone".to_string(),
        adb::Outcome::NoDevice => {
            "Aucun téléphone autorisé: activez le débogage USB sur le téléphone".to_string()
        }
        adb::Outcome::Armed(serial) => format!("Partage USB activé sur {serial}"),
        adb::Outcome::Failed(reason) => reason,
    };

    logger::log_file(&format!("CMD arm_usb_tethering: {message}"));
    Ok(message)
}

/// Ouvre l'écran de partage de connexion sur le téléphone.
///
/// Le point d'accès Wi-Fi ne s'allume pas depuis le shell sur les builds
/// grand public: on ouvre l'écran, l'utilisateur bascule l'interrupteur.
#[tauri::command]
async fn open_tethering_screen(state: tauri::State<'_, AppState>) -> Result<String, String> {
    logger::log_file("CMD open_tethering_screen");
    let adb_path = state.settings.read().await.adb_path.clone();

    blocking(move || adb::open_tethering_screen(&adb_path)).await?;

    Ok("Écran de partage ouvert sur le téléphone".to_string())
}

/// État d'ADB: binaire trouvé, téléphones autorisés.
#[tauri::command]
async fn adb_status(state: tauri::State<'_, AppState>) -> Result<AdbStatus, String> {
    let adb_path = state.settings.read().await.adb_path.clone();

    blocking(move || {
        let located = adb::locate(&adb_path);
        let devices = match &located {
            Some(path) => adb::list_devices(path).unwrap_or_default(),
            None => Vec::new(),
        };

        Ok::<_, String>(AdbStatus {
            adb_path: located.map(|path| path.to_string_lossy().to_string()),
            devices: devices
                .iter()
                .map(|device| AdbDeviceInfo {
                    serial: device.serial.clone(),
                    state: device.state.clone(),
                    ready: device.state == adb::STATE_READY,
                })
                .collect(),
        })
    })
    .await
}

/// Enregistre la configuration failover dans `settings.json`.
///
/// Un échec d'écriture est journalisé, pas remonté: la table de routage est
/// déjà modifiée à ce stade, refuser la commande laisserait l'UI en arrière
/// d'un failover pourtant actif.
async fn persist_failover(state: &tauri::State<'_, AppState>, config: &FailoverConfig) {
    let mut settings = state.settings.write().await;
    settings.failover = config.clone();

    match settings.save() {
        Ok(()) => logger::log_file("Failover enregistre dans settings.json"),
        Err(e) => logger::log_file(&format!("ERROR sauvegarde failover: {e}")),
    }
}

/// Métrique IPv4 lue pour une interface, si la carte existe.
fn metric_of(details: &[AdapterDetails], interface_index: u32) -> Option<u32> {
    details
        .iter()
        .find(|d| d.interface_index == interface_index)
        .and_then(|d| d.routing_metric)
}

/// État failover restauré depuis `settings.json`, réaligné sur la table de
/// routage réelle.
///
/// La lecture des métriques demande une élévation: sans elle, l'état est
/// repris tel quel plutôt que d'être deviné.
fn restore_failover(config: &FailoverConfig) -> FailoverState {
    let state = FailoverState {
        config: config.clone(),
        ..FailoverState::default()
    };

    if !config.enabled {
        return state;
    }

    logger::log_file(&format!(
        "Reprise failover: {}({}) -> {}({})",
        config.primary_name, config.primary_index, config.secondary_name, config.secondary_index
    ));

    if !network::is_elevated() {
        logger::log_file("WARN reprise failover: sans elevation, metriques non relues");
        return state;
    }

    let metrics = match network::get_all_adapter_details() {
        Ok(details) => (
            metric_of(&details, config.primary_index),
            metric_of(&details, config.secondary_index),
        ),
        Err(e) => {
            logger::log_file(&format!(
                "ERROR reprise failover: lecture des metriques: {e:#}"
            ));
            (None, None)
        }
    };

    let (restored, message) = monitor::reconcile_failover(state, metrics.0, metrics.1);
    if let Some(line) = message {
        logger::log_file(&line);
    }
    restored
}

/// Rétablit les métriques nominales (primaire=10, secondaire=100) si un
/// failover est actif. Appelé à la sortie de l'app.
async fn restore_nominal_metrics_if_failed_over(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let (failed_over, primary_idx, secondary_idx) = {
        let monitor = state.monitor_state.read().await;
        (
            monitor.failover.is_failed_over,
            monitor.failover.config.primary_index,
            monitor.failover.config.secondary_index,
        )
    };
    if !failed_over {
        return;
    }

    let result = set_nominal_metrics(primary_idx, secondary_idx).await;

    match result {
        Ok(()) => logger::log_file("CMD quit: métriques nominales restaurées"),
        Err(e) => logger::log_file(&format!(
            "ERROR CMD quit: restauration des métriques impossible: {e}"
        )),
    }
}

// ─── App Entry ────────────────────────────────────────────────────

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    logger::init();
    logger::log_file("DualLink starting...");
    // Sans jeton élevé, toutes les cmdlets Net* échoueront (bug #29):
    // trace l'état dès le démarrage pour diagnostiquer en un coup d'œil.
    logger::log_file(&format!("Elevated: {}", network::is_elevated()));

    let loaded_settings = Settings::load();

    // ── Reprise du failover après un arrêt de l'app ──
    // L'état publié repartait de zéro: un redémarrage en pleine bascule
    // affichait « aucun failover » alors que le secondaire restait
    // prioritaire. Config relue dans settings.json et réalignée sur les
    // métriques réellement en place.
    let monitor_state = Arc::new(RwLock::new(MonitorState {
        failover: restore_failover(&loaded_settings.failover),
        ..MonitorState::default()
    }));

    // ── Nettoyage des routes de test orphelines ──
    // Si l'app meurt entre la pose et le retrait d'une route hôte /32 sur la
    // cible de ping, la route reste en place à métrique 1 et détourne tout le
    // trafic vers la cible par le primaire, même coupé. Nettoyé au
    // démarrage; un échec est loggé mais ne bloque jamais le démarrage.
    if network::is_elevated() {
        // Les routes de test sont posées vers l'adresse résolue: nettoyer la
        // cible brute (nom d'hôte) ne retirerait aucune route.
        let cleanup_target = network::resolve_ipv4(&loaded_settings.ping_target)
            .unwrap_or_else(|_| loaded_settings.ping_target.clone());
        match network::cleanup_stale_test_routes(&cleanup_target) {
            Ok(0) => logger::log_file("Nettoyage routes orphelines: aucune route residuelle"),
            Ok(n) => logger::log_file(&format!(
                "Nettoyage routes orphelines: {n} route(s) retiree(s)"
            )),
            Err(e) => logger::log_file(&format!("ERROR nettoyage routes orphelines: {e:#}")),
        }
    } else {
        logger::log_file("WARN nettoyage des routes orphelines saute: pas d'eleveation");
    }

    let settings = Arc::new(RwLock::new(loaded_settings));

    tauri::Builder::default()
        // Doit être enregistré en premier: le plugin prend le verrou d'instance
        // unique au démarrage. Un 2e lancement transmet ses arguments ici et
        // se termine, pendant que la fenêtre existante est réaffichée.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            logger::log_file("Second instance detected, focusing main window");
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .manage(AppState {
            monitor_state: monitor_state.clone(),
            settings: settings.clone(),
        })
        .invoke_handler(tauri::generate_handler![
            list_adapters,
            enable_adapter,
            disable_adapter,
            configure_load_balancing,
            enable_auto_failover,
            disable_auto_failover,
            get_settings,
            save_settings,
            arm_usb_tethering,
            open_tethering_screen,
            adb_status,
            get_logs_if_changed,
            get_app_version,
            get_elevation_status,
            get_log_files,
            get_log_by_date,
            get_all_adapter_details,
        ])
        .setup(move |app| {
            // ── System Tray ──
            let show_i = MenuItemBuilder::with_id("show", "Afficher DualLink").build(app)?;
            let quit_i = MenuItemBuilder::with_id("quit", "Quitter").build(app)?;
            let menu = MenuBuilder::new(app)
                .item(&show_i)
                .separator()
                .item(&quit_i)
                .build()?;

            // Tray icon loaded from an embedded png file.
            // Dedicated 32x32 asset: `icon.png` is now 512x512 for the
            // installer, too heavy to downscale in the system tray.
            let icon_bytes = include_bytes!("../icons/tray-icon.png");
            let tray_icon = Image::from_bytes(icon_bytes).expect("Failed to load tray icon");

            let _tray = TrayIconBuilder::new()
                .icon(tray_icon)
                .tooltip("DualLink - Gestionnaire réseau")
                .menu(&menu)
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => {
                        // Les métriques nominales sont rétablies AVANT la sortie: un
                        // failover actif laisserait sinon le secondaire prioritaire
                        // après la fermeture de l'app.
                        let app_handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            restore_nominal_metrics_if_failed_over(&app_handle).await;
                            if let Some(w) = app_handle.get_webview_window("main") {
                                let _ = w.destroy();
                            }
                            app_handle.exit(0);
                        });
                    }
                    _ => {}
                })
                .build(app)?;

            // ── Window close = hide to tray ──
            // X hides the window; only "Quitter" in tray menu exits.
            // The first hide shows an in-app notice before the window
            // disappears, so the user knows the app is still running and
            // where to find it (many don't look in the notification area).
            if let Some(window) = app.get_webview_window("main") {
                let w_clone = window.clone();
                let app_handle = app.handle().clone();
                let hide_notice_shown = Arc::new(std::sync::atomic::AtomicBool::new(false));

                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();

                        let first_hide =
                            !hide_notice_shown.swap(true, std::sync::atomic::Ordering::Relaxed);

                        if first_hide {
                            // Émet l'info, laisse le toast s'afficher, puis
                            // cache. 4s: le message nomme deux actions
                            // (« zone de notification », « clic droit →
                            // Quitter »), illisible en 1,5s.
                            let _ = app_handle.emit("hide-to-tray-notice", ());
                            let w = w_clone.clone();
                            tauri::async_runtime::spawn(async move {
                                tokio::time::sleep(std::time::Duration::from_millis(4000)).await;
                                let _ = w.hide();
                            });
                        } else {
                            let _ = w_clone.hide();
                        }
                    }
                });
            }

            // ── Start background monitoring ──
            let handle = app.handle().clone();
            monitor::start_monitor(handle, monitor_state, settings);

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running DualLink");
}
