mod adb;
mod logger;
mod monitor;
mod network;
mod proc;
mod routing;

use std::future::Future;
use std::sync::Arc;
use tauri::{
    image::Image,
    menu::{MenuBuilder, MenuItemBuilder},
    tray::TrayIconBuilder,
    Emitter, Manager,
};
use tokio::sync::{Mutex, RwLock};

use monitor::{FailoverConfig, FailoverState, MonitorState, Settings};
use network::{AdapterDetails, NetworkAdapter};

struct AppState {
    monitor_state: Arc<RwLock<MonitorState>>,
    settings: Arc<RwLock<Settings>>,
    /// Sérialise les écritures de métriques du monitor et les restaurations
    /// de disable/quit: sans lui, une bascule en cours écrasait les originales
    /// que la restauration venait de reposer.
    apply_lock: Arc<Mutex<()>>,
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

/// Résultat de l'orchestration prepare → publish → restore/nominal.
enum RestoreOutcome {
    Report(routing::RestoreReport),
    /// Le repli nominal a été tenté; son erreur reste non fatale à disable.
    Nominal(Result<(), String>),
    Nothing,
}

/// Étape en échec, pour conserver les messages de log de disable/quit.
#[derive(Debug)]
enum RestoreFailure {
    Prepare(String),
    Restore(String),
}

impl From<RestoreFailure> for String {
    fn from(failure: RestoreFailure) -> Self {
        match failure {
            RestoreFailure::Prepare(e) | RestoreFailure::Restore(e) => e,
        }
    }
}

/// Possède l'ordre commun disable/quit: lecture stricte, publication de
/// l'état, restauration, puis repli nominal seulement si aucun journal
/// n'existe. Une erreur de lecture sort avant `publish`.
async fn restore_after_prepare<P, PF, Pending, S, SF, R, RF, N, NF>(
    prepare: P,
    publish: S,
    restore: R,
    nominal: N,
) -> Result<RestoreOutcome, RestoreFailure>
where
    P: FnOnce() -> PF,
    PF: Future<Output = Result<Option<Pending>, String>>,
    S: FnOnce() -> SF,
    SF: Future<Output = (u32, u32, bool)>,
    R: FnOnce(Pending) -> RF,
    RF: Future<Output = Result<routing::RestoreReport, String>>,
    N: FnOnce(u32, u32) -> NF,
    NF: Future<Output = Result<(), String>>,
{
    let pending = prepare().await.map_err(RestoreFailure::Prepare)?;
    let (primary, secondary, failed_over) = publish().await;
    match pending {
        Some(pending) => Ok(RestoreOutcome::Report(
            restore(pending).await.map_err(RestoreFailure::Restore)?,
        )),
        None if failed_over => Ok(RestoreOutcome::Nominal(nominal(primary, secondary).await)),
        None => Ok(RestoreOutcome::Nothing),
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

#[cfg(test)]
thread_local! {
    static CORE_CALLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marque l'appel au cœur. En production c'est un no-op; en test il permet
/// de prouver qu'un adaptateur ne recopie pas la séquence à sa place.
pub(crate) fn mark_core_call() {
    #[cfg(test)]
    CORE_CALLED.with(|called| called.set(true));
}

#[cfg(test)]
fn take_core_called() -> bool {
    CORE_CALLED.with(|called| called.replace(false))
}

type JournalFn = Box<dyn for<'a> FnOnce(&'a [AdapterDetails]) -> Result<(), String> + Send>;

/// Préflight d'activation: élévation puis résolution IPv4 de la cible, avec
/// le formatage et le log de l'erreur déplacés hors du wrapper Tauri.
struct EnablePreflight<E, R, O> {
    target: String,
    elevate: E,
    resolve: R,
    offload: O,
}

impl<E, R, O, OF> EnablePreflight<E, R, O>
where
    E: FnOnce() -> Result<(), String> + Send + 'static,
    R: FnOnce(&str) -> Result<String, String> + Send + 'static,
    O: FnOnce(Box<dyn FnOnce() -> Result<String, String> + Send>) -> OF,
    OF: Future<Output = Result<String, String>>,
{
    async fn run(self) -> Result<String, String> {
        let target = self.target;
        let task: Box<dyn FnOnce() -> Result<String, String> + Send> = Box::new(move || {
            (self.elevate)()?;
            (self.resolve)(&target).map_err(|e| {
                let msg = format!(
                    "Cible de test '{target}' introuvable en IPv4: \
                     le failover automatique ne peut pas être activé ({e})"
                );
                logger::log_file(&format!("ERROR enable_auto_failover: {msg}"));
                msg
            })
        });
        (self.offload)(task).await
    }
}

/// Valide la carte primaire et expose les identifiants nécessaires à la route
/// hôte de test. La closure d'activation appelle ce point unique, testable
/// sans Tauri, sans table de routage ni élévation.
fn enable_details_for(
    details: &[AdapterDetails],
    primary_index: u32,
    primary_name: &str,
) -> Result<routing::EnableDetails, String> {
    let primary = details
        .iter()
        .find(|d| d.interface_index == primary_index)
        .cloned()
        .ok_or_else(|| format!("Carte primaire introuvable (if {primary_index})"))?;

    if primary.default_gateway.trim().is_empty() || primary.default_gateway == "N/A" {
        return Err(format!(
            "Passerelle introuvable sur '{primary_name}' (if {primary_index}): \
             le failover automatique ne peut pas être activé"
        ));
    }

    if primary.ip_address.trim().is_empty() || primary.ip_address == "N/A" {
        return Err(format!(
            "Adresse IP introuvable sur '{primary_name}' (if {primary_index}): \
             le failover automatique ne peut pas être activé"
        ));
    }

    Ok(routing::EnableDetails {
        probe_target: String::new(),
        primary_gateway: primary.default_gateway,
        primary_ip: primary.ip_address,
    })
}

type BoxFuture<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

/// Primitive d'offload du préflight, injectable sans perdre le type concret
/// de la tâche bloquante.
type PreflightOffload =
    fn(Box<dyn FnOnce() -> Result<String, String> + Send>) -> BoxFuture<Result<String, String>>;
type ResolveFn = Box<dyn FnOnce(&str) -> Result<String, String> + Send>;
type ApplyFn = Box<dyn FnOnce(u32, u32) -> BoxFuture<Result<(), String>> + Send>;
type PersistFn = Box<dyn FnOnce(Arc<RwLock<Settings>>, FailoverConfig) -> BoxFuture<()> + Send>;

/// Ports de production de configure. Le wrapper ne fournit que l'état et ce
/// bundle; les closures réseau et le journal restent dans la couche adaptateur.
struct ConfigurePorts {
    preflight: Box<dyn FnOnce() -> Result<(), String> + Send>,
    details: Box<dyn FnOnce() -> Result<Vec<AdapterDetails>, String> + Send>,
    apply: Box<dyn FnOnce(u32, u32) -> Result<(), String> + Send>,
    journal: Option<JournalFn>,
}

impl ConfigurePorts {
    fn production() -> Self {
        Self {
            preflight: Box::new(|| network::ensure_elevated().map_err(|e| e.to_string())),
            details: Box::new(|| network::get_all_adapter_details().map_err(|e| format!("{e:#}"))),
            apply: Box::new(|primary_index, secondary_index| {
                network::configure_load_balancing(primary_index, secondary_index)
                    .map_err(|e| format!("{e:#}"))
            }),
            journal: None,
        }
    }
}

/// Adaptateur non-Tauri de configure utilisé par la commande. Il possède le
/// verrou, les logs, le journal par défaut, la validation et la construction
/// de l'application. `None` sélectionne les ports de production; les tests
/// injectent `Some` pour observer chaque primitive sans réseau réel.
async fn configure_load_balancing_adapter<O, OF>(
    state: &AppState,
    primary_index: u32,
    secondary_index: u32,
    ports: Option<ConfigurePorts>,
    offload: O,
) -> Result<(), String>
where
    O: FnOnce(Box<dyn FnOnce() -> Result<(), String> + Send>) -> OF,
    OF: Future<Output = Result<(), String>>,
{
    logger::log_file(&format!(
        "CMD configure_load_balancing: {primary_index} / {secondary_index}"
    ));

    let ConfigurePorts {
        preflight,
        details,
        apply,
        journal,
    } = ports.unwrap_or_else(ConfigurePorts::production);
    let _guard = state.apply_lock.lock().await;
    let write: JournalFn = journal.unwrap_or_else(|| {
        Box::new(move |details| {
            routing::ensure_snapshot_from(details, [primary_index, secondary_index]).map(|_| ())
        })
    });
    let result = routing::configure_load_balancing_core(
        preflight,
        details,
        move |_| routing::validate_pair_for_command([primary_index, secondary_index]),
        write,
        move || apply(primary_index, secondary_index),
        offload,
    )
    .await;

    log_unit_result(
        &format!("configure_load_balancing({primary_index}, {secondary_index})"),
        &result,
    );
    result
}

/// Ports de production de l'activation. Le préflight garde l'élévation, la
/// résolution et le message DNS; l'application et la persistance sont aussi
/// des primitives remplaçables en test.
struct EnablePorts {
    elevate: Box<dyn FnOnce() -> Result<(), String> + Send>,
    resolve: ResolveFn,
    preflight_offload: PreflightOffload,
    details: Box<dyn FnOnce() -> Result<Vec<AdapterDetails>, String> + Send>,
    apply: ApplyFn,
    persist: PersistFn,
    journal: Option<JournalFn>,
}

fn production_preflight_offload(
    task: Box<dyn FnOnce() -> Result<String, String> + Send>,
) -> BoxFuture<Result<String, String>> {
    Box::pin(blocking(task))
}

fn production_persist_failover(
    settings: Arc<RwLock<Settings>>,
    config: FailoverConfig,
) -> BoxFuture<()> {
    Box::pin(async move {
        let mut settings = settings.write().await;
        store_failover(&mut settings, config, |s| s.save());
    })
}

/// Applique la configuration puis sauvegarde. Isolé pour tester l'ordre
/// écriture→sauvegarde sans toucher au vrai settings.json.
fn store_failover<F>(settings: &mut Settings, config: FailoverConfig, save: F)
where
    F: FnOnce(&Settings) -> Result<(), String>,
{
    settings.failover = config;
    match save(settings) {
        Ok(()) => logger::log_file("Failover enregistre dans settings.json"),
        Err(e) => logger::log_file(&format!("ERROR sauvegarde failover: {e}")),
    }
}

/// Construit l'état publié après une activation réussie. Fonction pure hors
/// I/O, utilisée par l'adaptateur et testable sans Tauri.
fn failover_state_for(
    primary_index: u32,
    secondary_index: u32,
    primary_name: String,
    secondary_name: String,
    outcome: routing::EnableDetails,
) -> FailoverState {
    let probe_targets = monitor::probe_list(std::slice::from_ref(&outcome.probe_target), "");
    FailoverState {
        config: FailoverConfig {
            enabled: true,
            primary_index,
            secondary_index,
            primary_name,
            secondary_name,
            primary_gateway: Some(outcome.primary_gateway),
            primary_ip: Some(outcome.primary_ip),
            probe_targets,
        },
        is_failed_over: false,
        probe_measurable: true,
        routing_ready: true,
        failover_count: 0,
        last_switch: "Never".to_string(),
    }
}

impl EnablePorts {
    fn production() -> Self {
        Self {
            elevate: Box::new(|| network::ensure_elevated().map_err(|e| e.to_string())),
            resolve: Box::new(|target: &str| {
                network::resolve_ipv4(target).map_err(|e| format!("{e:#}"))
            }),
            preflight_offload: production_preflight_offload,
            details: Box::new(|| network::get_all_adapter_details().map_err(|e| format!("{e:#}"))),
            apply: Box::new(|primary_index, secondary_index| {
                Box::pin(async move { set_nominal_metrics(primary_index, secondary_index).await })
            }),
            persist: Box::new(production_persist_failover),
            journal: None,
        }
    }
}

/// Adaptateur non-Tauri de l'activation utilisé par la commande. Il possède
/// préflight (avant verrou), verrou, journal, application et publication;
/// le guard du cœur reste tenu jusqu'à la persistance de l'état. `None`
/// sélectionne les ports de production, `Some` les primitives de test.
async fn enable_auto_failover_adapter<O, OF>(
    state: &AppState,
    primary_index: u32,
    secondary_index: u32,
    primary_name: String,
    secondary_name: String,
    ports: Option<EnablePorts>,
    offload: O,
) -> Result<FailoverState, String>
where
    O: FnOnce(Box<dyn FnOnce() -> Result<routing::EnableDetails, String> + Send>) -> OF,
    OF: Future<Output = Result<routing::EnableDetails, String>>,
{
    logger::log_file(&format!(
        "CMD enable_auto_failover: {primary_name}({primary_index}) -> {secondary_name}({secondary_index})"
    ));

    let ping_target = state.settings.read().await.ping_target.clone();
    let apply_lock = state.apply_lock.clone();
    let settings = state.settings.clone();
    let monitor_state = state.monitor_state.clone();
    let publish_primary_name = primary_name.clone();
    let publish_secondary_name = secondary_name.clone();
    let EnablePorts {
        elevate,
        resolve,
        preflight_offload,
        details,
        apply,
        persist,
        journal,
    } = ports.unwrap_or_else(EnablePorts::production);
    let write: JournalFn = journal.unwrap_or_else(|| {
        Box::new(move |details| {
            routing::ensure_snapshot_from(details, [primary_index, secondary_index]).map(|_| ())
        })
    });
    let preflight = EnablePreflight {
        target: ping_target,
        elevate,
        resolve,
        offload: preflight_offload,
    };
    let (outcome, guard) = routing::enable_auto_failover_core(
        move || preflight.run(),
        || apply_lock.lock(),
        details,
        move |details| {
            let result = enable_details_for(details, primary_index, &primary_name);
            if let Err(e) = &result {
                logger::log_file(&format!("ERROR enable_auto_failover: {e}"));
            }
            result
        },
        write,
        move || apply(primary_index, secondary_index),
        offload,
    )
    .await?;

    let next_failover = failover_state_for(
        primary_index,
        secondary_index,
        publish_primary_name,
        publish_secondary_name,
        outcome,
    );
    let failover = {
        let mut monitor = monitor_state.write().await;
        monitor.failover = next_failover;
        monitor.failover.clone()
    };
    persist(settings, failover.config.clone()).await;
    drop(guard);
    logger::log_file("CMD enable_auto_failover: OK");
    Ok(failover)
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
async fn configure_load_balancing(
    state: tauri::State<'_, AppState>,
    primary_index: u32,
    secondary_index: u32,
) -> Result<(), String> {
    configure_load_balancing_adapter(&state, primary_index, secondary_index, None, blocking).await
}

#[tauri::command]
async fn enable_auto_failover(
    state: tauri::State<'_, AppState>,
    primary_index: u32,
    secondary_index: u32,
    primary_name: String,
    secondary_name: String,
) -> Result<FailoverState, String> {
    enable_auto_failover_adapter(
        &state,
        primary_index,
        secondary_index,
        primary_name,
        secondary_name,
        None,
        blocking,
    )
    .await
}

#[tauri::command]
async fn disable_auto_failover(state: tauri::State<'_, AppState>) -> Result<FailoverState, String> {
    logger::log_file("CMD disable_auto_failover");

    let mut restore_error: Option<String> = None;

    // Sérialise la restauration avec un apply du monitor en cours: sans ce
    // verrou, le monitor pouvait réappliquer une bascule après la restauration
    // et écraser les métriques d'origine.
    let _apply_guard = state.apply_lock.lock().await;

    // Lecture stricte AVANT de désactiver l'état: si le journal est
    // inutilisable, la commande échoue sans laisser `enabled=false` en mémoire
    // alors que settings.json dit encore true. La restauration elle-même est
    // faite après la publication de l'état, comme avant cette passe.
    let outcome = restore_after_prepare(
        || blocking(routing::prepare_restore),
        || async {
            let mut monitor = state.monitor_state.write().await;
            monitor.failover.config.enabled = false;
            (
                monitor.failover.config.primary_index,
                monitor.failover.config.secondary_index,
                monitor.failover.is_failed_over,
            )
        },
        |pending| blocking(move || Ok::<_, String>(pending.restore())),
        set_nominal_metrics,
    )
    .await?;

    match outcome {
        RestoreOutcome::Report(report) => {
            if !report.unavailable.is_empty() {
                logger::log_file(&format!(
                    "WARN disable_auto_failover: carte(s) absente(s): {}",
                    report.unavailable.join(", ")
                ));
            }

            if report.is_complete() {
                logger::log_file(&format!(
                    "CMD disable_auto_failover: {} métrique(s) d'origine restaurée(s)",
                    report.restored
                ));
            } else {
                // Désactivation TOUJOURS effective: l'échec est signalé dans
                // `last_switch`, la commande réussit pour que l'UI bascule.
                let mut details = report
                    .failed
                    .iter()
                    .map(|link| format!("{}: {}", link.name, link.error))
                    .collect::<Vec<_>>();
                if !report.unavailable.is_empty() {
                    details.push(format!(
                        "carte(s) absente(s): {}",
                        report.unavailable.join(", ")
                    ));
                }
                let details = details.join("; ");
                logger::log_file(&format!(
                    "ERROR disable_auto_failover: restauration incomplète: {details}"
                ));
                restore_error = Some(details);
            }
        }
        RestoreOutcome::Nominal(Ok(())) => {
            logger::log_file("CMD disable_auto_failover: restored primary metrics");
        }
        RestoreOutcome::Nominal(Err(e)) => {
            logger::log_file(&format!(
                "ERROR disable_auto_failover: restoration des metriques impossible: {e}"
            ));
            restore_error = Some(e);
        }
        RestoreOutcome::Nothing => {}
    }

    let failover = {
        let mut monitor = state.monitor_state.write().await;
        monitor.failover.is_failed_over = false;
        monitor.failover.routing_ready = true;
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
    store_failover(&mut settings, config.clone(), |s| s.save());
}

/// Métrique IPv4 lue pour une interface, si la carte existe.
fn metric_of(details: &[AdapterDetails], interface_index: u32) -> Option<u32> {
    details
        .iter()
        .find(|d| d.interface_index == interface_index)
        .and_then(|d| d.routing_metric)
}

/// Une reprise n'est fiable que si les deux métriques ont été lues.
fn metrics_known(metrics: (Option<u32>, Option<u32>)) -> bool {
    metrics.0.is_some() && metrics.1.is_some()
}

/// État failover restauré depuis `settings.json`, réaligné sur la table de
/// routage réelle.
///
/// La lecture des métriques demande une élévation: sans elle, l'état est
/// repris tel quel plutôt que d'être deviné.
/// Le booléen dit si les deux métriques ont réellement été lues: sans cette
/// information, le démarrage ne doit pas capturer des valeurs supposées.
fn restore_failover(config: &FailoverConfig) -> (FailoverState, bool) {
    let state = FailoverState {
        config: config.clone(),
        ..FailoverState::default()
    };

    if !config.enabled {
        return (state, true);
    }

    logger::log_file(&format!(
        "Reprise failover: {}({}) -> {}({})",
        config.primary_name, config.primary_index, config.secondary_name, config.secondary_index
    ));

    if !network::is_elevated() {
        logger::log_file("WARN reprise failover: sans elevation, metriques non relues");
        return (state, false);
    }

    let (metrics, known) = match network::get_all_adapter_details() {
        Ok(details) => {
            let metrics = (
                metric_of(&details, config.primary_index),
                metric_of(&details, config.secondary_index),
            );
            (metrics, metrics_known(metrics))
        }
        Err(e) => {
            logger::log_file(&format!(
                "ERROR reprise failover: lecture des metriques: {e:#}"
            ));
            ((None, None), false)
        }
    };

    let (restored, message) = monitor::reconcile_failover(state, metrics.0, metrics.1);
    if let Some(line) = message {
        logger::log_file(&line);
    }
    (restored, known)
}

/// Une capture de démarrage n'est sûre que si la table a été lue et que le
/// failover n'était pas déjà basculé.
fn can_capture_startup(metrics_known: bool, failed_over: bool) -> bool {
    metrics_known && !failed_over
}

/// Restaure les métriques d'origine à la sortie de l'app.
///
/// Le journal est prioritaire: il contient les valeurs d'avant l'application,
/// même si le failover n'était pas basculé (mode priorité). Sans journal, on
/// retombe sur l'ancien comportement nominal pour une configuration héritée.
async fn restore_routing_on_exit(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let _apply_guard = state.apply_lock.lock().await;
    let outcome = match restore_after_prepare(
        || blocking(routing::prepare_restore),
        || async {
            let monitor = state.monitor_state.read().await;
            (
                monitor.failover.config.primary_index,
                monitor.failover.config.secondary_index,
                monitor.failover.is_failed_over,
            )
        },
        |pending| blocking(move || Ok::<_, String>(pending.restore())),
        set_nominal_metrics,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(RestoreFailure::Prepare(e)) => {
            logger::log_file(&format!("ERROR CMD quit: lecture du journal routing: {e}"));
            return;
        }
        Err(RestoreFailure::Restore(e)) => {
            logger::log_file(&format!("ERROR CMD quit: restauration routing: {e}"));
            return;
        }
    };

    match outcome {
        RestoreOutcome::Report(report) => {
            if report.is_complete() {
                logger::log_file(&format!(
                    "CMD quit: {} métrique(s) d'origine restaurée(s)",
                    report.restored
                ));
            } else {
                logger::log_file(&format!(
                    "ERROR CMD quit: restauration incomplète ({} échec(s), {} absente(s)), journal conservé",
                    report.failed.len(),
                    report.unavailable.len()
                ));
            }
            // Journal restauré (complet) ou conservé (échecs): disable relira un
            // état cohérent sous le même verrou, sans repli nominal.
            let mut monitor = state.monitor_state.write().await;
            monitor.failover.is_failed_over = false;
            monitor.failover.routing_ready = true;
        }
        RestoreOutcome::Nominal(Ok(())) => {
            logger::log_file("CMD quit: métriques nominales restaurées");
            let mut monitor = state.monitor_state.write().await;
            monitor.failover.is_failed_over = false;
            monitor.failover.routing_ready = true;
        }
        RestoreOutcome::Nominal(Err(e)) => logger::log_file(&format!(
            "ERROR CMD quit: restauration des métriques impossible: {e}"
        )),
        RestoreOutcome::Nothing => {}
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
    let (restored_failover, startup_metrics_known) = restore_failover(&loaded_settings.failover);
    // Une bascule reprise sans journal ne doit pas être figée comme origine:
    // les métriques lues (souvent 10/100) sont celles de l'application. Il en
    // va de même si la reprise n'a pas pu lire la table.
    let startup_failed_over = restored_failover.is_failed_over;
    let monitor_state = Arc::new(RwLock::new(MonitorState {
        failover: restored_failover,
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

    let startup_failover = loaded_settings.failover.clone();
    let settings = Arc::new(RwLock::new(loaded_settings));
    let apply_lock = Arc::new(Mutex::new(()));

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
            apply_lock: apply_lock.clone(),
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
            // ── Restauration des métriques d'origine après un arrêt brutal ──
            // Exécutée dans `setup`, APRÈS le verrou d'instance unique: un
            // second lancement ne doit pas restaurer les métriques du premier.
            // Le journal est écrit avant chaque application: s'il existe alors
            // que le failover est désactivé, l'app n'a pas pu restaurer.
            let journal = routing::RoutingSnapshot::load();
            if let Some(snapshot) = &journal {
                if startup_failover.enabled {
                    let covered = snapshot.covers([
                        startup_failover.primary_index,
                        startup_failover.secondary_index,
                    ]);
                    if covered {
                        logger::log_file("Routing: journal conservé, failover actif");
                    } else {
                        logger::log_file(
                            "WARN Routing: journal ne correspond pas à la paire failover, conservé",
                        );
                    }
                } else if !network::is_elevated() {
                    logger::log_file(
                        "WARN Routing: métriques d'origine en attente de restauration (élévation requise)",
                    );
                } else {
                    // Une seule lecture: on restaure exactement le snapshot
                    // inspecté ci-dessus, sans relire le journal entre-temps.
                    let report = routing::restore(snapshot);
                    if report.is_complete() {
                        logger::log_file(&format!(
                            "Routing: {} métrique(s) d'origine restaurée(s) au démarrage",
                            report.restored
                        ));
                    } else {
                        logger::log_file(&format!(
                            "ERROR Routing: restauration au démarrage incomplète ({} échec(s), {} absente(s)), journal conservé",
                            report.failed.len(),
                            report.unavailable.len()
                        ));
                    }
                }
            }

            // Un failover déjà activé dans settings.json n'appelle pas
            // `enable_auto_failover`: sans journal, la première bascule de la
            // session écraserait les métriques d'origine sans les avoir lues.
            if startup_failover.enabled && network::is_elevated() {
                let indexes = [
                    startup_failover.primary_index,
                    startup_failover.secondary_index,
                ];
                // Le journal d'un crash précédent couvre déjà la paire: ne pas
                // payer une requête PowerShell pour le relire.
                let already = journal
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.covers(indexes));
                if !already
                    && !can_capture_startup(startup_metrics_known, startup_failed_over)
                {
                    // Reprise non fiable: les métriques en place ne sont pas
                    // forcément les originales. Ne pas les figer comme
                    // telles; le monitor bloquera toute nouvelle bascule.
                    logger::log_file(
                        "WARN Routing: failover actif sans journal et reprise non fiable; aucune capture, bascule bloquée",
                    );
                } else if !already {
                    match network::get_all_adapter_details() {
                        Ok(details) => {
                            if let Err(e) = routing::ensure_snapshot_from(&details, indexes) {
                                logger::log_file(&format!(
                                    "ERROR Routing: journal de démarrage non créé: {e}"
                                ));
                            }
                        }
                        Err(e) => logger::log_file(&format!(
                            "WARN Routing: détails indisponibles, journal de démarrage non créé: {e:#}"
                        )),
                    }
                }
            } else if startup_failover.enabled {
                logger::log_file(
                    "WARN Routing: failover actif sans journal et sans élévation; bascule bloquée",
                );
            }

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
                            restore_routing_on_exit(&app_handle).await;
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
            monitor::start_monitor(handle, monitor_state, settings, apply_lock);

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running DualLink");
}

#[cfg(test)]
mod tests {
    use super::{
        can_capture_startup, configure_load_balancing_adapter, enable_auto_failover_adapter,
        enable_details_for, failover_state_for, metrics_known, production_preflight_offload,
        restore_after_prepare, store_failover, take_core_called, AppState, ConfigurePorts,
        EnablePorts, EnablePreflight, RestoreOutcome,
    };
    use crate::monitor::{FailoverConfig, MonitorState, Settings};
    use crate::network::AdapterDetails;
    use crate::routing::{EnableDetails, RestoreReport};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;
    use tokio::sync::{Mutex, RwLock};

    fn primary(gateway: &str, ip: &str) -> AdapterDetails {
        AdapterDetails {
            name: "Wi-Fi".to_string(),
            interface_index: 7,
            status: "Up".to_string(),
            description: "desc".to_string(),
            mac_address: "N/A".to_string(),
            speed: "N/A".to_string(),
            ip_address: ip.to_string(),
            subnet_mask: Some("255.255.255.0".to_string()),
            default_gateway: gateway.to_string(),
            dns_servers: "N/A".to_string(),
            dhcp_enabled: Some(true),
            routing_metric: Some(25),
            automatic_metric: Some(false),
            details_known: true,
        }
    }

    #[test]
    fn validation_activation_refuse_une_carte_primaire_absente() {
        let details = vec![primary("192.168.1.1", "192.168.1.10")];

        let err = enable_details_for(&details, 12, "Ethernet").unwrap_err();

        assert!(err.contains("Carte primaire introuvable"), "{err}");
    }

    #[test]
    fn validation_activation_refuse_une_passerelle_manquante() {
        let details = vec![primary("N/A", "192.168.1.10")];

        let err = enable_details_for(&details, 7, "Wi-Fi").unwrap_err();

        assert!(err.contains("Passerelle introuvable"), "{err}");
    }

    #[test]
    fn validation_activation_refuse_une_ip_manquante() {
        let details = vec![primary("192.168.1.1", "N/A")];

        let err = enable_details_for(&details, 7, "Wi-Fi").unwrap_err();

        assert!(err.contains("Adresse IP introuvable"), "{err}");
    }

    #[test]
    fn validation_activation_retourne_passerelle_et_ip() {
        let details = vec![primary("192.168.1.1", "192.168.1.10")];

        let result = enable_details_for(&details, 7, "Wi-Fi").unwrap();

        assert_eq!(result.primary_gateway, "192.168.1.1");
        assert_eq!(result.primary_ip, "192.168.1.10");
    }

    #[test]
    fn publication_construit_probe_list_et_failover_state() {
        let state = failover_state_for(
            7,
            12,
            "Wi-Fi".to_string(),
            "Ethernet".to_string(),
            EnableDetails {
                probe_target: "1.1.1.1".to_string(),
                primary_gateway: "192.168.1.1".to_string(),
                primary_ip: "192.168.1.10".to_string(),
            },
        );

        assert!(state.config.enabled);
        assert_eq!(state.config.primary_index, 7);
        assert_eq!(state.config.secondary_index, 12);
        assert_eq!(state.config.primary_gateway.as_deref(), Some("192.168.1.1"));
        assert_eq!(state.config.primary_ip.as_deref(), Some("192.168.1.10"));
        assert!(state.config.probe_targets.iter().any(|t| t == "1.1.1.1"));
        assert!(!state.is_failed_over);
        assert!(state.routing_ready);
    }

    #[test]
    fn publication_sauvegarde_apres_avoir_ecrit_la_configuration() {
        let mut settings = Settings::default();
        let saved = Arc::new(AtomicBool::new(false));
        let saved_flag = saved.clone();
        let config = FailoverConfig {
            enabled: true,
            primary_index: 7,
            secondary_index: 12,
            ..FailoverConfig::default()
        };

        store_failover(&mut settings, config, move |snapshot| {
            assert!(snapshot.failover.enabled);
            saved_flag.store(true, Ordering::SeqCst);
            Ok(())
        });

        assert!(saved.load(Ordering::SeqCst));
        assert!(settings.failover.enabled);
        assert_eq!(settings.failover.primary_index, 7);
    }

    #[test]
    fn production_preflight_offload_execute() {
        let result = tauri::async_runtime::block_on(production_preflight_offload(Box::new(|| {
            Ok("203.0.113.1".to_string())
        })))
        .unwrap();

        assert_eq!(result, "203.0.113.1");
    }

    #[test]
    fn capture_de_demarrage_exige_une_reprise_fiable() {
        assert!(!can_capture_startup(false, false));
        assert!(!can_capture_startup(true, true));
        assert!(!can_capture_startup(false, true));
        assert!(can_capture_startup(true, false));
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    fn command_body<'a>(source: &'a str, name: &str) -> &'a str {
        let marker = format!("async fn {name}(");
        let start = source
            .find(&marker)
            .unwrap_or_else(|| panic!("commande {name} absente"));
        let tail = &source[start..];
        let end = tail.find("\n#[tauri::command]").unwrap_or(tail.len());
        &tail[..end]
    }

    /// Corps d'une fonction, accolades comprises exclues. Le body doit être
    /// une expression unique: toute instruction ajoutée après la délégation
    /// change la chaîne compacte et casse le test.
    fn command_expression(source: &str, name: &str) -> String {
        let command = command_body(source, name);
        let open = command.find('{').expect("corps de commande absent");
        let mut depth = 0usize;
        let mut end = None;
        for (offset, ch) in command[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(open + offset);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end.expect("accolade fermante absente");
        command[open + 1..end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    #[test]
    fn wrappers_deleguent_exactement_aux_adaptateurs() {
        let source = include_str!("lib.rs");

        assert_eq!(
            command_expression(source, "configure_load_balancing"),
            "configure_load_balancing_adapter(&state,primary_index,secondary_index,None,blocking).await",
            "le corps de configure_load_balancing doit être uniquement sa délégation"
        );
        assert_eq!(
            command_expression(source, "enable_auto_failover"),
            "enable_auto_failover_adapter(&state,primary_index,secondary_index,primary_name,secondary_name,None,blocking,).await",
            "le corps de enable_auto_failover doit être uniquement sa délégation"
        );
    }

    #[test]
    fn preflight_activation_utilise_l_offload_injecte() {
        let offloaded = Arc::new(AtomicBool::new(false));
        let flag = offloaded.clone();

        let result = tauri::async_runtime::block_on(
            EnablePreflight {
                target: "1.1.1.1".to_string(),
                elevate: || Ok(()),
                resolve: |_: &str| Ok("192.168.1.1".to_string()),
                offload: move |task: Box<dyn FnOnce() -> Result<String, String> + Send>| {
                    flag.store(true, Ordering::SeqCst);
                    async move { task() }
                },
            }
            .run(),
        );

        assert_eq!(result.unwrap(), "192.168.1.1");
        assert!(offloaded.load(Ordering::SeqCst));
    }

    #[test]
    fn erreur_de_lecture_bloque_publication_restauration_et_repli() {
        let mut published = false;
        let mut restored = false;
        let mut nominal = false;

        let result = runtime().block_on(restore_after_prepare(
            || async { Err::<Option<u32>, String>("journal corrompu".to_string()) },
            || async {
                published = true;
                (7, 12, true)
            },
            |_| async {
                restored = true;
                Ok::<_, String>(RestoreReport::default())
            },
            |_, _| async {
                nominal = true;
                Ok::<(), String>(())
            },
        ));

        assert!(result.is_err());
        assert!(!published);
        assert!(!restored);
        assert!(!nominal);
    }

    #[test]
    fn publication_precede_la_restauration() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let publish_events = Rc::clone(&events);
        let restore_events = Rc::clone(&events);

        let outcome = runtime()
            .block_on(restore_after_prepare(
                || async { Ok::<_, String>(Some(7)) },
                || async {
                    publish_events.borrow_mut().push("publish");
                    (7, 12, false)
                },
                |_| async {
                    restore_events.borrow_mut().push("restore");
                    Ok::<_, String>(RestoreReport::default())
                },
                |_, _| async { Ok::<(), String>(()) },
            ))
            .unwrap();

        assert!(matches!(outcome, RestoreOutcome::Report(_)));
        assert_eq!(*events.borrow(), ["publish", "restore"]);
    }

    #[test]
    fn repli_nominal_seulement_sans_journal_et_apres_bascule() {
        let mut restored = false;
        let nominal = Rc::new(Cell::new(false));
        let nominal_flag = Rc::clone(&nominal);

        let outcome = runtime()
            .block_on(restore_after_prepare(
                || async { Ok::<_, String>(None::<u32>) },
                || async { (7, 12, true) },
                |_| async {
                    restored = true;
                    Ok::<_, String>(RestoreReport::default())
                },
                move |primary, secondary| async move {
                    nominal_flag.set(true);
                    assert_eq!([primary, secondary], [7, 12]);
                    Ok::<(), String>(())
                },
            ))
            .unwrap();

        assert!(matches!(outcome, RestoreOutcome::Nominal(Ok(()))));
        assert!(!restored);
        assert!(nominal.get());
    }

    #[test]
    fn reprise_exige_les_deux_metriques() {
        assert!(!metrics_known((None, None)));
        assert!(!metrics_known((Some(10), None)));
        assert!(!metrics_known((None, Some(100))));
        assert!(metrics_known((Some(10), Some(100))));
        assert!(metrics_known((Some(0), Some(100))));
    }

    fn app_state() -> AppState {
        AppState {
            monitor_state: Arc::new(RwLock::new(MonitorState::default())),
            settings: Arc::new(RwLock::new(Settings::default())),
            apply_lock: Arc::new(Mutex::new(())),
        }
    }

    #[test]
    fn command_configure_adapter_journal_et_application_meme_thread() {
        let _ = take_core_called();
        let state = app_state();
        let journal_thread = Arc::new(OnceLock::new());
        let apply_thread = Arc::new(OnceLock::new());
        let journal_slot = journal_thread.clone();
        let apply_slot = apply_thread.clone();
        let journaled = Arc::new(AtomicBool::new(false));
        let journal_flag = journaled.clone();
        let apply_journal = journaled.clone();
        let read = Arc::new(AtomicBool::new(false));
        let read_flag = read.clone();
        let applied = Arc::new(AtomicBool::new(false));
        let applied_flag = applied.clone();

        let ports = ConfigurePorts {
            preflight: Box::new(|| Ok(())),
            details: Box::new(move || {
                read_flag.store(true, Ordering::SeqCst);
                Ok(Vec::new())
            }),
            journal: Some(Box::new(move |_: &[AdapterDetails]| {
                let _ = journal_slot.set(std::thread::current().id());
                journal_flag.store(true, Ordering::SeqCst);
                Ok(())
            })),
            apply: Box::new(move |_, _| {
                if !apply_journal.load(Ordering::SeqCst) {
                    return Err("application avant journal".to_string());
                }
                let _ = apply_slot.set(std::thread::current().id());
                applied_flag.store(true, Ordering::SeqCst);
                Ok(())
            }),
        };

        tauri::async_runtime::block_on(configure_load_balancing_adapter(
            &state,
            7,
            12,
            Some(ports),
            crate::blocking,
        ))
        .unwrap();

        assert!(take_core_called(), "le cœur doit être appelé");
        assert!(read.load(Ordering::SeqCst));
        assert!(journaled.load(Ordering::SeqCst));
        assert_eq!(journal_thread.get(), apply_thread.get());
        assert!(applied.load(Ordering::SeqCst));
        assert!(
            state.apply_lock.try_lock().is_ok(),
            "le guard doit être rendu"
        );
    }

    #[test]
    fn command_configure_adapter_echec_journal_bloque_application() {
        let state = app_state();
        let applied = Arc::new(AtomicBool::new(false));
        let applied_flag = applied.clone();
        let ports = ConfigurePorts {
            preflight: Box::new(|| Ok(())),
            details: Box::new(|| Ok(Vec::new())),
            journal: Some(Box::new(|_: &[AdapterDetails]| Err("journal".to_string()))),
            apply: Box::new(move |_, _| {
                applied_flag.store(true, Ordering::SeqCst);
                Ok(())
            }),
        };

        let result = tauri::async_runtime::block_on(configure_load_balancing_adapter(
            &state,
            7,
            12,
            Some(ports),
            crate::blocking,
        ));

        assert!(result.is_err());
        assert!(!applied.load(Ordering::SeqCst));
    }

    #[test]
    fn command_enable_adapter_offloade_ecriture_et_publie() {
        let _ = take_core_called();
        let state = app_state();
        let journaled = Arc::new(AtomicBool::new(false));
        let applied = Arc::new(AtomicBool::new(false));
        let persisted = Arc::new(AtomicBool::new(false));
        let journal_thread = Arc::new(OnceLock::new());
        let apply_thread = Arc::new(OnceLock::new());
        let journal_slot = journal_thread.clone();
        let apply_slot = apply_thread.clone();
        let journal_flag = journaled.clone();
        let apply_journal = journaled.clone();
        let applied_flag = applied.clone();
        let persist_flag = persisted.clone();
        let read = Arc::new(AtomicBool::new(false));
        let read_flag = read.clone();
        let lock_for_persist = state.apply_lock.clone();

        let ports = EnablePorts {
            elevate: Box::new(|| Ok(())),
            resolve: Box::new(|_: &str| Ok("203.0.113.1".to_string())),
            preflight_offload: production_preflight_offload,
            details: Box::new(move || {
                read_flag.store(true, Ordering::SeqCst);
                Ok(vec![primary("192.168.1.1", "192.168.1.10")])
            }),
            apply: Box::new(move |_, _| {
                let apply_journal = apply_journal.clone();
                let apply_slot = apply_slot.clone();
                let applied_flag = applied_flag.clone();
                Box::pin(async move {
                    if !apply_journal.load(Ordering::SeqCst) {
                        return Err("application avant journal".to_string());
                    }
                    let _ = apply_slot.set(std::thread::current().id());
                    applied_flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
            }),
            persist: Box::new(move |_settings, config| {
                let persist_flag = persist_flag.clone();
                let lock_for_persist = lock_for_persist.clone();
                Box::pin(async move {
                    assert!(config.enabled, "la configuration publiée doit être active");
                    assert!(
                        lock_for_persist.try_lock().is_err(),
                        "le guard doit rester tenu pendant la persistance"
                    );
                    persist_flag.store(true, Ordering::SeqCst);
                })
            }),
            journal: Some(Box::new(move |_: &[AdapterDetails]| {
                let _ = journal_slot.set(std::thread::current().id());
                journal_flag.store(true, Ordering::SeqCst);
                Ok(())
            })),
        };

        let failover = tauri::async_runtime::block_on(enable_auto_failover_adapter(
            &state,
            7,
            12,
            "Wi-Fi".to_string(),
            "Ethernet".to_string(),
            Some(ports),
            crate::blocking,
        ))
        .unwrap();

        assert!(take_core_called(), "le cœur doit être appelé");
        assert!(read.load(Ordering::SeqCst));
        assert!(journaled.load(Ordering::SeqCst));
        assert!(applied.load(Ordering::SeqCst));
        assert!(persisted.load(Ordering::SeqCst));
        assert_ne!(
            journal_thread.get().copied(),
            apply_thread.get().copied(),
            "l'écriture doit être offloadée hors de la tâche d'application"
        );
        assert!(failover.config.enabled);
        assert_eq!(failover.config.primary_index, 7);
        let monitor = tauri::async_runtime::block_on(state.monitor_state.read());
        assert!(monitor.failover.config.enabled);
        assert_eq!(
            monitor.failover.config.primary_gateway.as_deref(),
            Some("192.168.1.1")
        );
        assert!(
            state.apply_lock.try_lock().is_ok(),
            "le guard doit être rendu"
        );
    }

    #[test]
    fn command_enable_adapter_preflight_refuse_sans_verrou() {
        let state = app_state();
        let journaled = Arc::new(AtomicBool::new(false));
        let applied = Arc::new(AtomicBool::new(false));
        let persisted = Arc::new(AtomicBool::new(false));
        let journal_flag = journaled.clone();
        let apply_flag = applied.clone();
        let persist_flag = persisted.clone();
        let ports = EnablePorts {
            elevate: Box::new(|| Err("élévation".to_string())),
            resolve: Box::new(|_: &str| Ok("203.0.113.1".to_string())),
            preflight_offload: production_preflight_offload,
            details: Box::new(|| Ok(vec![primary("192.168.1.1", "192.168.1.10")])),
            apply: Box::new(move |_, _| {
                apply_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }),
            persist: Box::new(move |_settings, _config| {
                persist_flag.store(true, Ordering::SeqCst);
                Box::pin(async {})
            }),
            journal: Some(Box::new(move |_: &[AdapterDetails]| {
                journal_flag.store(true, Ordering::SeqCst);
                Ok(())
            })),
        };

        tauri::async_runtime::block_on(async {
            let _guard = state.apply_lock.lock().await;
            let result = tokio::time::timeout(
                Duration::from_millis(100),
                enable_auto_failover_adapter(
                    &state,
                    7,
                    12,
                    "Wi-Fi".to_string(),
                    "Ethernet".to_string(),
                    Some(ports),
                    crate::blocking,
                ),
            )
            .await;
            assert!(
                result.is_ok(),
                "le préflight ne doit pas attendre le verrou"
            );
            assert!(result.unwrap().is_err());
        });

        assert!(!journaled.load(Ordering::SeqCst));
        assert!(!applied.load(Ordering::SeqCst));
        assert!(!persisted.load(Ordering::SeqCst));
    }

    #[test]
    fn command_enable_adapter_refuse_details_invalides_avant_journal() {
        let state = app_state();
        let journaled = Arc::new(AtomicBool::new(false));
        let applied = Arc::new(AtomicBool::new(false));
        let persisted = Arc::new(AtomicBool::new(false));
        let journal_flag = journaled.clone();
        let apply_flag = applied.clone();
        let persist_flag = persisted.clone();
        let ports = EnablePorts {
            elevate: Box::new(|| Ok(())),
            resolve: Box::new(|_: &str| Ok("203.0.113.1".to_string())),
            preflight_offload: production_preflight_offload,
            details: Box::new(|| Ok(vec![primary("N/A", "192.168.1.10")])),
            apply: Box::new(move |_, _| {
                apply_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }),
            persist: Box::new(move |_settings, _config| {
                persist_flag.store(true, Ordering::SeqCst);
                Box::pin(async {})
            }),
            journal: Some(Box::new(move |_: &[AdapterDetails]| {
                journal_flag.store(true, Ordering::SeqCst);
                Ok(())
            })),
        };

        let result = tauri::async_runtime::block_on(enable_auto_failover_adapter(
            &state,
            7,
            12,
            "Wi-Fi".to_string(),
            "Ethernet".to_string(),
            Some(ports),
            crate::blocking,
        ));

        assert!(result.is_err());
        assert!(!journaled.load(Ordering::SeqCst));
        assert!(!applied.load(Ordering::SeqCst));
        assert!(!persisted.load(Ordering::SeqCst));
    }

    #[test]
    fn command_enable_adapter_echec_journal_bloque_application_et_publication() {
        let state = app_state();
        let applied = Arc::new(AtomicBool::new(false));
        let persisted = Arc::new(AtomicBool::new(false));
        let apply_flag = applied.clone();
        let persist_flag = persisted.clone();
        let ports = EnablePorts {
            elevate: Box::new(|| Ok(())),
            resolve: Box::new(|_: &str| Ok("203.0.113.1".to_string())),
            preflight_offload: production_preflight_offload,
            details: Box::new(|| Ok(vec![primary("192.168.1.1", "192.168.1.10")])),
            apply: Box::new(move |_, _| {
                apply_flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }),
            persist: Box::new(move |_settings, _config| {
                persist_flag.store(true, Ordering::SeqCst);
                Box::pin(async {})
            }),
            journal: Some(Box::new(|_: &[AdapterDetails]| Err("journal".to_string()))),
        };

        let result = tauri::async_runtime::block_on(enable_auto_failover_adapter(
            &state,
            7,
            12,
            "Wi-Fi".to_string(),
            "Ethernet".to_string(),
            Some(ports),
            crate::blocking,
        ));

        assert!(result.is_err());
        assert!(!applied.load(Ordering::SeqCst));
        assert!(!persisted.load(Ordering::SeqCst));
        let monitor = tauri::async_runtime::block_on(state.monitor_state.read());
        assert!(!monitor.failover.config.enabled);
    }
}
