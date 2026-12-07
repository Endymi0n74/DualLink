use crate::adb;
use crate::logger;
use crate::network;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use tauri::Emitter;
use tokio::sync::{Mutex, RwLock};

/// Nombre d'échecs consécutifs requis pour basculer sur le secondaire.
pub const FAILOVER_THRESHOLD: u32 = 2;
/// Nombre de succès consécutifs requis pour restaurer le primaire.
pub const RECOVERY_THRESHOLD: u32 = 3;
/// Nombre d'échecs consécutifs avant d'afficher « Hors ligne ».
///
/// Distinct de `FAILOVER_THRESHOLD`: la bascule concerne le primaire, cet
/// état concerne la connectivité affichée. Un ping perdu isolé (Wi-Fi,
/// changement de route pendant une bascule) ne doit pas faire clignoter
/// l'en-tête toutes les 5 s.
const OFFLINE_THRESHOLD: u32 = 2;

/// Bornes de validation des réglages.
const MIN_INTERVAL_SECS: u64 = 1;
const MAX_INTERVAL_SECS: u64 = 300;
const MIN_REFRESH_SECS: u64 = 5;
const MAX_REFRESH_SECS: u64 = 600;

/// Longueur maximale du chemin `adb.exe` enregistré.
const MAX_ADB_PATH_LEN: usize = 260;

/// Délai minimal entre deux tentatives de partage USB via ADB.
const USB_TETHER_CHECK_SECS: u64 = 10;

/// Nombre maximal de cibles de sonde: au-delà, la majorité ne gagne rien et
/// chaque cible coûte une route épinglée et deux mesures.
const MAX_PROBE_TARGETS: usize = 3;

/// Adresses de secours, ajoutées à la cible de l'utilisateur: deux résolveurs
/// publics qui répondent en ICMP et acceptent un handshake TCP 443.
const PROBE_FALLBACK_TARGETS: [&str; 2] = ["1.1.1.1", "8.8.8.8"];

// ─── Settings ────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub interval_secs: u64,
    pub ping_target: String,
    pub adapter_refresh_secs: u64,
    /// Partage USB du téléphone activé seul au branchement (via ADB).
    ///
    /// `#[serde(default)]` avec un défaut `true`: un `settings.json` écrit
    /// avant cette option doit conserver le comportement attendu.
    #[serde(default = "default_enabled")]
    pub usb_tether_auto: bool,
    /// Chemin de `adb.exe`. Vide: détection automatique (PATH, winget, SDK).
    #[serde(default)]
    pub adb_path: String,
    /// Configuration du failover automatique, conservée entre deux lancements.
    ///
    /// Sans elle, `run()` repartait d'un état vide: l'UI annonçait « aucun
    /// failover » après un redémarrage pendant une bascule, alors que le
    /// secondaire restait prioritaire dans la table de routage.
    #[serde(default)]
    pub failover: FailoverConfig,
}

/// Valeur par défaut d'un booléen activé (les anciens fichiers n'ont pas le champ).
fn default_enabled() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            interval_secs: 5,
            ping_target: network::DEFAULT_PING_TARGET.to_string(),
            adapter_refresh_secs: 30,
            usb_tether_auto: true,
            adb_path: String::new(),
            failover: FailoverConfig::default(),
        }
    }
}

impl Settings {
    fn path() -> std::path::PathBuf {
        let mut p = dirs().unwrap_or_default();
        p.push("settings.json");
        p
    }

    pub fn load() -> Self {
        let path = Self::path();
        let loaded = std::fs::read_to_string(&path)
            .ok()
            .and_then(|data| serde_json::from_str::<Settings>(&data).ok())
            .unwrap_or_default();

        // Un fichier `settings.json` écrit à la main ou par une version
        // antérieure peut contenir des valeurs hors bornes: on applique le
        // même clamp que `save_settings`, sinon le monitor bouclerait trop
        // vite (interval 0) ou attendrait une heure.
        let validated = loaded.clone().validated();

        if loaded.interval_secs != validated.interval_secs
            || loaded.adapter_refresh_secs != validated.adapter_refresh_secs
            || loaded.ping_target != validated.ping_target
        {
            logger::log_file(&format!(
                "Settings clamped au chargement: {:?} -> {:?}",
                loaded, validated
            ));
        }

        validated
    }

    /// Ramène les champs dans leurs bornes admissibles.
    pub fn validated(self) -> Self {
        let ping_target = self.ping_target.trim();
        let ping_target = if ping_target.is_empty() || !network::is_valid_ping_target(ping_target) {
            network::DEFAULT_PING_TARGET.to_string()
        } else {
            ping_target.to_string()
        };

        Self {
            interval_secs: self
                .interval_secs
                .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS),
            ping_target,
            adapter_refresh_secs: self
                .adapter_refresh_secs
                .clamp(MIN_REFRESH_SECS, MAX_REFRESH_SECS),
            usb_tether_auto: self.usb_tether_auto,
            adb_path: self
                .adb_path
                .trim()
                .chars()
                .take(MAX_ADB_PATH_LEN)
                .collect(),
            failover: self.failover,
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(&path, &json).map_err(|e| e.to_string())
    }
}

/// Écrit `data` dans `path` sans laisser de fichier à moitié écrit.
///
/// `std::fs::write` tronque puis écrit: un arrêt en cours d'écriture laisse
/// un JSON incomplet, et `Settings::load` retombe alors silencieusement sur
/// les défauts (réglages perdus). Écrire à côté puis renommer rend la
/// sauvegarde atomique: `MoveFileEx` remplace la cible sous Windows.
fn write_atomic(path: &std::path::Path, data: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

fn dirs() -> Option<std::path::PathBuf> {
    std::env::var("LOCALAPPDATA").ok().map(|base| {
        let mut p = std::path::PathBuf::from(base);
        p.push("DualLink");
        p
    })
}

fn default_status_known() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterStatus {
    pub name: String,
    pub reachable: bool,
    pub latency_ms: Option<u64>,
    /// Faux quand la sonde est dégradée (repli `ping -S`): on ne sait pas
    /// si l'adaptateur est réellement joignable. `#[serde(default)]` avec
    /// défaut `true` pour rester lisible par un frontend qui ignore le champ.
    #[serde(default = "default_status_known")]
    pub status_known: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FailoverConfig {
    pub enabled: bool,
    pub primary_index: u32,
    pub secondary_index: u32,
    pub primary_name: String,
    pub secondary_name: String,
    /// Passerelle du primaire: nécessaire pour l'épingler comme next hop de
    /// la route hôte de test. Absente => failover refusée à l'activation.
    #[serde(default)]
    pub primary_gateway: Option<String>,
    /// Adresse IPv4 du primaire, utilisée comme source des sondes.
    #[serde(default)]
    pub primary_ip: Option<String>,
    /// Cibles de sonde résolues en IPv4 à l'activation, 2 à 3.
    ///
    /// La route hôte de test exige des adresses numériques: un nom d'hôte
    /// échouerait à chaque tick. Vide dans une configuration héritée, auquel
    /// cas la cible du tick sert de point de départ.
    #[serde(default)]
    pub probe_targets: Vec<String>,
}

impl FailoverConfig {
    /// Cibles de sonde effectives, complétées par les adresses de secours.
    fn targets_for(&self, fallback: &str) -> Vec<String> {
        probe_list(&self.probe_targets, fallback)
    }
}

fn default_probe_measurable() -> bool {
    true
}

fn default_routing_ready() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailoverState {
    pub config: FailoverConfig,
    pub is_failed_over: bool,
    /// Faux quand la dernière sonde du primaire n'a rien pu mesurer
    /// (passerelle absente, route impossible): le failover est suspendu.
    #[serde(default = "default_probe_measurable")]
    pub probe_measurable: bool,
    /// Faux quand le journal d'origine ne couvre pas la paire active: le
    /// monitor refuse toute bascule, car les originales sont inconnues.
    #[serde(default = "default_routing_ready")]
    pub routing_ready: bool,
    pub failover_count: u32,
    pub last_switch: String,
}

impl Default for FailoverState {
    fn default() -> Self {
        Self {
            config: FailoverConfig::default(),
            is_failed_over: false,
            probe_measurable: true,
            routing_ready: true,
            failover_count: 0,
            last_switch: "Never".to_string(),
        }
    }
}

// ─── Reprise après redémarrage ───────────────────────────────────

/// Ce que la table de routage montre pour la paire configurée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingDrift {
    /// Primaire 10, secondaire 100: aucun failover en cours.
    Nominal,
    /// Primaire 100, secondaire 10: la bascule a survécu à l'arrêt de l'app.
    Switched,
    /// Autre chose: métrique modifiée à la main, carte absente, lecture KO.
    Unknown,
}

/// Compare les métriques lues dans Windows aux deux états connus.
///
/// Fonction pure: le démarrage ne doit rien décider d'autre que ce constat.
pub fn routing_drift(primary_metric: Option<u32>, secondary_metric: Option<u32>) -> RoutingDrift {
    match (primary_metric, secondary_metric) {
        (Some(p), Some(s)) if p == network::METRIC_PRIMARY && s == network::METRIC_SECONDARY => {
            RoutingDrift::Nominal
        }
        (Some(p), Some(s)) if p == network::METRIC_SECONDARY && s == network::METRIC_PRIMARY => {
            RoutingDrift::Switched
        }
        _ => RoutingDrift::Unknown,
    }
}

/// Aligne l'état failover restauré sur les métriques réellement en place.
///
/// Un arrêt brutal pendant une bascule laissait le secondaire à la métrique
/// 10; le monitor repartait pourtant de `is_failed_over = false` et croyait
/// n'avoir jamais quitté l'état nominal, donc ne restaurait jamais le
/// primaire. L'état est repris pour que la récupération soit réévaluée.
///
/// Retourne l'état corrigé et la ligne de journal: `None` quand la table de
/// routage confirme l'état restauré.
pub fn reconcile_failover(
    mut state: FailoverState,
    primary_metric: Option<u32>,
    secondary_metric: Option<u32>,
) -> (FailoverState, Option<String>) {
    if !state.config.enabled {
        return (state, None);
    }

    match routing_drift(primary_metric, secondary_metric) {
        RoutingDrift::Nominal => (state, None),
        RoutingDrift::Switched => {
            state.is_failed_over = true;
            state.last_switch = "Reprise après redémarrage".to_string();

            let message = format!(
                "STARTUP failover: bascule encore active dans la table de routage \
                 (if {} = {}, if {} = {}) -> failover repris",
                state.config.primary_index,
                primary_metric.unwrap_or(network::METRIC_SECONDARY),
                state.config.secondary_index,
                secondary_metric.unwrap_or(network::METRIC_PRIMARY),
            );
            (state, Some(message))
        }
        RoutingDrift::Unknown => {
            state.is_failed_over = false;
            let message = format!(
                "WARN STARTUP failover: metriques inattendues (primaire {:?}, \
                 secondaire {:?}), etat suppose nominal",
                primary_metric, secondary_metric
            );
            (state, Some(message))
        }
    }
}

// ─── Logique de décision (fonction pure) ─────────────────────────

/// Action à exécuter après une mesure de joignabilité du primaire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverAction {
    None,
    SwitchToSecondary,
    RestorePrimary,
}

/// Compteurs de mesures consécutives, remis à zéro à chaque changement d'état.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FailoverCounters {
    pub failures: u32,
    pub successes: u32,
}

impl FailoverCounters {
    pub fn reset(&mut self) {
        self.failures = 0;
        self.successes = 0;
    }
}

//     ping   failures  affiché
//     ok     0         en ligne
//     échec  1         en ligne   (échec isolé ignoré)
//     échec  2         hors ligne
//
/// État de connectivité affiché, avec hystérésis.
///
/// `known` reste faux tant qu'aucune mesure n'a permis de trancher: l'UI
/// affiche alors « Vérification… » au lieu d'un « Déconnecté » mensonger au
/// démarrage. Un succès efface les échecs accumulés; il faut
/// `OFFLINE_THRESHOLD` échecs consécutifs pour passer hors ligne.
#[derive(Debug, Default, Clone, Copy)]
pub struct Reachability {
    online: bool,
    known: bool,
    failures: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachabilityChange {
    None,
    Online,
    Offline,
}

impl Reachability {
    pub fn observe(&mut self, reachable: bool) -> ReachabilityChange {
        if reachable {
            // Inconnu -> en ligne compte aussi comme un changement, pour
            // journaliser une seule fois le premier état établi.
            let changed = !self.known || !self.online;
            self.online = true;
            self.known = true;
            self.failures = 0;
            return if changed {
                ReachabilityChange::Online
            } else {
                ReachabilityChange::None
            };
        }

        self.failures += 1;
        if self.failures < OFFLINE_THRESHOLD {
            return ReachabilityChange::None;
        }

        let changed = !self.known || self.online;
        self.online = false;
        self.known = true;
        if changed {
            ReachabilityChange::Offline
        } else {
            ReachabilityChange::None
        }
    }

    pub fn is_online(&self) -> bool {
        self.online
    }

    pub fn is_known(&self) -> bool {
        self.known
    }
}

//     Joignable ?  failures  successes  is_failed_over  Action
//     non          1         0           false           None
//     non          2         0           false           Switch
//     oui          0         1           true            None
//     oui          0         3           true            Restore
//
/// Décide de l'action de failover à partir de l'état et de la dernière mesure.
///
/// Fonction pure: aucun accès réseau, aucune horloge. Le hysteresis est
/// asymétrique — 2 échecs pour basculer, 3 succès pour restaurer — ce qui
/// interdit l'oscillation lorsque la joignabilité alterne échec/succès.
///
/// Les compteurs sont remis à zéro au moment où l'action est décidée: si
/// l'application des métriques échoue ensuite, l'appelant ne change pas
/// `is_failed_over` et la prochaine mesure repart de zéro.
///
pub fn decide(
    state: &FailoverState,
    counters: &mut FailoverCounters,
    reachable: bool,
) -> FailoverAction {
    if !state.config.enabled {
        counters.reset();
        return FailoverAction::None;
    }

    if reachable {
        counters.successes += 1;
        counters.failures = 0;

        if state.is_failed_over && counters.successes >= RECOVERY_THRESHOLD {
            counters.reset();
            return FailoverAction::RestorePrimary;
        }
    } else {
        counters.failures += 1;
        counters.successes = 0;

        if !state.is_failed_over && counters.failures >= FAILOVER_THRESHOLD {
            counters.reset();
            return FailoverAction::SwitchToSecondary;
        }
    }

    FailoverAction::None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorState {
    pub internet_reachable: bool,
    /// Faux tant qu'aucune mesure n'a permis de trancher: le frontend affiche
    /// « Vérification… » plutôt qu'un « Déconnecté » au démarrage.
    #[serde(default)]
    pub internet_known: bool,
    pub overall_latency_ms: Option<u64>,
    pub adapters: Vec<AdapterStatus>,
    /// Noms de toutes les cartes vues par le monitor, y compris celles qui ne
    /// sont pas connectées: le frontend compare cette liste à celle qu'il
    /// affiche et recharge les cartes quand le matériel change (téléphone
    /// branché, carte désactivée dans Windows, etc.).
    #[serde(default)]
    pub adapter_names: Vec<String>,
    pub last_check: String,
    pub failover: FailoverState,
}

impl Default for MonitorState {
    fn default() -> Self {
        Self {
            internet_reachable: false,
            internet_known: false,
            overall_latency_ms: None,
            adapters: Vec::new(),
            adapter_names: Vec::new(),
            last_check: "Never".to_string(),
            failover: FailoverState::default(),
        }
    }
}

// ─── Sonde du primaire ────────────────────────────────────────────

/// Évite de répéter le WARN « passerelle inconnue » à chaque tick: le log
/// partait en boucle (12 lignes/s) tant que la passerelle restait absente.
/// Le flag est réarmé dès que la passerelle redevient connue.
static WARN_GATEWAY_MISSING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Dernier verdict de la sonde primaire (0 inconnu, 1 joignable, 2 injoignable).
///
/// Sert à ne journaliser que les transitions: une panne longue écrivait une
/// ligne par tick, et le retour du primaire n'était signalé nulle part.
static LAST_PROBE_VERDICT: AtomicU8 = AtomicU8::new(0);

// ─── Verdicts de sonde (fonctions pures) ─────────────────────────

/// Résultat d'une sonde du primaire.
///
/// `Unmeasurable` est distinct de `Unreachable`: une route impossible ne dit
/// rien de la santé du primaire. Le confondre avec une panne faisait basculer
/// sur le secondaire pour un `route.exe` en échec, avec une passerelle périmée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    Reachable,
    Unreachable,
    Unmeasurable,
}

/// Le primaire laisse-t-il passer du trafic ?
///
/// Une seule cible joignable suffit: elle prouve que le primaire achemine,
/// donc il faut que TOUTES les cibles mesurées échouent pour conclure à la
/// panne. Un vote strictement majoritaire serait dangereux ici: avec une cible
/// interne à l'utilisateur qui répond et deux résolveurs publics bloqués par
/// un filtrage d'entreprise, la majorité condamnerait un primaire sain — la
/// fausse bascule que cette sonde doit précisément éviter.
///
/// Les cibles sans aucune mesure (route impossible, adresse non numérique)
/// sont ignorées. `Unmeasurable` quand aucune cible n'a pu être mesurée: la
/// décision reste suspendue plutôt que prise sur une absence de mesure.
fn link_reachable(probes: &[network::TargetProbe]) -> ProbeOutcome {
    let mut measured = false;

    for probe in probes {
        if probe.icmp == Some(true) || probe.tcp == Some(true) {
            return ProbeOutcome::Reachable;
        }

        if probe.measurable {
            measured = true;
        }
    }

    if measured {
        ProbeOutcome::Unreachable
    } else {
        ProbeOutcome::Unmeasurable
    }
}

/// Message à journaliser pour un changement de verdict de sonde.
///
/// `None` quand le verdict est stable. Le retour à la normale a son propre
/// message: il était silencieux, alors qu'il compte autant que la panne.
fn verdict_transition(previous: Option<bool>, current: bool) -> Option<&'static str> {
    match (previous, current) {
        (Some(false), true) => Some("Sonde primaire: de nouveau joignable"),
        (Some(true) | None, false) => Some("Sonde primaire: aucune cible joignable"),
        _ => None,
    }
}

/// Résumé des mesures, cible par cible, pour le journal.
///
/// Une bascule doit pouvoir s'expliquer après coup: sans ce détail, on ne sait
/// pas quel protocole a échoué sur quelle cible.
fn probe_summary(probes: &[network::TargetProbe]) -> String {
    fn mark(value: Option<bool>) -> &'static str {
        match value {
            Some(true) => "ok",
            Some(false) => "ko",
            None => "-",
        }
    }

    probes
        .iter()
        .map(|p| format!("{}(icmp {}, tcp {})", p.target, mark(p.icmp), mark(p.tcp)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Cibles à sonder: celles fournies, complétées par les adresses de secours,
/// sans doublon, au plus `MAX_PROBE_TARGETS`.
///
/// Une cible unique qui filtrait l'ICMP faisait basculer un primaire pourtant
/// sain: la deuxième et la troisième cible servent de recours quand l'une
/// n'accepte qu'un des deux protocoles. Fonction pure, testée sans réseau.
pub fn probe_list(configured: &[String], fallback: &str) -> Vec<String> {
    let mut targets: Vec<String> = Vec::with_capacity(MAX_PROBE_TARGETS);

    for candidate in configured
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(fallback))
        .chain(PROBE_FALLBACK_TARGETS)
    {
        let candidate = candidate.trim();
        if candidate.is_empty() || targets.iter().any(|t| t == candidate) {
            continue;
        }

        targets.push(candidate.to_string());
        if targets.len() == MAX_PROBE_TARGETS {
            break;
        }
    }

    targets
}

/// Teste la joignabilité du PRIMAIRE via une route hôte épinglée.
///
/// Chaque cible (2 à 3) est mesurée en ICMP et, si l'ICMP se tait, par un
/// handshake TCP 443. Une seule cible joignable suffit à conclure que le
/// primaire fonctionne: une cible isolée qui filtre l'ICMP ne fait donc plus
/// basculer un primaire sain.
///
/// Coût borné: 2 s d'ICMP puis 0,8 s de TCP par cible muette, soit 8,4 s au
/// pire pour trois cibles. Une cible qui répond revient en quelques dizaines
/// de millisecondes, sans handshake TCP. Trois cibles coûtent aussi trois
/// routes épinglées, soit neuf processus par tick en régime sain (~100 ms).
///
/// Retourne `Unmeasurable` quand la sonde n'a pas lieu d'être: failover
/// désactivé, ou primaire sans passerelle connue (impossible d'épingler la
/// route). L'appelant ne prend alors aucune décision, plutôt que de décider
/// sur une mesure qui ne teste pas le primaire.
fn probe_primary(target: &str, config: &FailoverConfig) -> ProbeOutcome {
    if !config.enabled {
        return ProbeOutcome::Unmeasurable;
    }

    let gateway = config.primary_gateway.as_deref().unwrap_or("").trim();
    if gateway.is_empty() || gateway == "N/A" {
        LAST_PROBE_VERDICT.store(3, Ordering::Relaxed);
        if !WARN_GATEWAY_MISSING.swap(true, Ordering::Relaxed) {
            logger::log_file("WARN sonde primaire: passerelle inconnue, décision suspendue");
        }
        return ProbeOutcome::Unmeasurable;
    }
    WARN_GATEWAY_MISSING.store(false, Ordering::Relaxed);

    let route = network::RouteTarget {
        interface_index: config.primary_index,
        source_ip: config.primary_ip.clone(),
        gateway: Some(gateway.to_string()),
    };

    let targets = config.targets_for(target);
    let probes = network::probe_targets_via(&route, &targets);

    let outcome = link_reachable(&probes);
    if outcome == ProbeOutcome::Unmeasurable {
        // Une absence de mesure n'est pas une panne: basculer sur cette base
        // ferait perdre le primaire pour un `route.exe` cassé. L'état est
        // publié (`probe_measurable`) pour que l'utilisateur voie la suspension.
        if LAST_PROBE_VERDICT.swap(3, Ordering::Relaxed) != 3 {
            logger::log_file(&format!(
                "WARN sonde primaire (if {}): aucune cible mesurable parmi {targets:?}, décision suspendue",
                config.primary_index
            ));
        }
        return outcome;
    }

    let reachable = outcome == ProbeOutcome::Reachable;
    let previous_code = LAST_PROBE_VERDICT.load(Ordering::Relaxed);
    let previous = match previous_code {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    };
    // Le retour d'une sonde suspendue n'est pas une transition booléenne:
    // sans ce cas, il resterait silencieux après une passerelle retrouvée.
    let message = if previous_code == 3 && reachable {
        Some("Sonde primaire: de nouveau mesurable et joignable")
    } else {
        verdict_transition(previous, reachable)
    };

    if let Some(message) = message {
        logger::log_file(&format!(
            "{message} (if {}, [{}])",
            config.primary_index,
            probe_summary(&probes)
        ));
    }

    LAST_PROBE_VERDICT.store(if reachable { 1 } else { 2 }, Ordering::Relaxed);
    outcome
}

/// Recalcule les paramètres de sonde depuis la carte primaire.
///
/// La passerelle et l'adresse IP peuvent changer (DHCP, VPN, rebranchement);
/// la cible DNS peut changer de résolution. Sans ce refresh, la sonde reste
/// épinglée sur une ancienne passerelle et condamne un primaire sain.
///
/// Fonction pure: la résolution DNS est faite par l'appelant, dans le thread
/// bloquant. `None` pour la cible signifie « résolution échouée », on garde
/// alors les cibles précédentes.
fn refresh_failover_config(
    config: &FailoverConfig,
    details: &[network::AdapterDetails],
    resolved_target: Option<&str>,
) -> (FailoverConfig, Option<String>) {
    if !config.enabled {
        return (config.clone(), None);
    }

    let Some(primary) = details
        .iter()
        .find(|detail| detail.interface_index == config.primary_index)
    else {
        return (config.clone(), None);
    };

    // Une deuxième passe partielle laisse les champs inconnus: ne pas écraser
    // une passerelle/IP valide par une absence non prouvée.
    let gateway = if primary.details_known {
        let value = primary.default_gateway.trim();
        network::validate_gateway(value).then(|| value.to_string())
    } else {
        config.primary_gateway.clone()
    };
    let ip = if primary.details_known {
        let value = primary.ip_address.trim();
        network::validate_gateway(value).then(|| value.to_string())
    } else {
        config.primary_ip.clone()
    };
    let targets = match resolved_target {
        Some(target) => {
            let target = target.to_string();
            probe_list(std::slice::from_ref(&target), "")
        }
        None => config.probe_targets.clone(),
    };

    let changed = config.primary_gateway != gateway
        || config.primary_ip != ip
        || config.probe_targets != targets;
    if !changed {
        return (config.clone(), None);
    }

    let mut updated = config.clone();
    updated.primary_gateway = gateway;
    updated.primary_ip = ip;
    updated.probe_targets = targets;

    let message = format!(
        "FAILOVER: paramètres de sonde actualisés (passerelle {:?} -> {:?}, IP {:?} -> {:?})",
        config.primary_gateway, updated.primary_gateway, config.primary_ip, updated.primary_ip
    );
    (updated, Some(message))
}

// ─── Boucle de monitoring ─────────────────────────────────────────

pub fn start_monitor(
    app_handle: tauri::AppHandle,
    state: Arc<RwLock<MonitorState>>,
    settings: Arc<RwLock<Settings>>,
    apply_lock: Arc<Mutex<()>>,
) {
    logger::log_file("Monitor started");
    tauri::async_runtime::spawn(async move {
        use tokio::time::Duration;

        let mut tick_count: u64 = 0;
        let mut cached_adapters: Vec<network::NetworkAdapter> = Vec::new();
        let mut cached_statuses: Vec<AdapterStatus> = Vec::new();
        let mut counters = FailoverCounters::default();
        let mut reachability = Reachability::default();
        let mut last_failover_enabled = false;
        let mut last_adapter_signature: Option<String> = None;
        let mut last_rndis: Option<String> = None;
        let mut force_adapter_refresh = false;
        let mut last_usb_check = std::time::Instant::now();

        // Partage USB (ADB): le travail se fait hors du cycle de monitoring et
        // rend son résultat par un drapeau lu au tick suivant.
        let adb_busy = Arc::new(AtomicBool::new(false));
        let usb_armed = Arc::new(AtomicBool::new(false));
        let usb_serial: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let usb_warning: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));

        loop {
            tick_count += 1;

            // Résultat du partage USB obtenu au tick précédent: la carte RNDIS
            // arrive, on le signale et on relit la liste des interfaces.
            if usb_armed.swap(false, Ordering::Relaxed) {
                let serial = usb_serial
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .unwrap_or_default();
                logger::log_file(&format!("USB: partage activé sur '{serial}'"));
                let _ = app_handle.emit("usb-tethering-armed", &serial);
                force_adapter_refresh = true;
            }

            // `failover` n'est pas lu ici: le monitor travaille sur l'état
            // failover publié, que les commandes Tauri mettent à jour.
            let Settings {
                interval_secs,
                ping_target,
                adapter_refresh_secs,
                usb_tether_auto,
                adb_path,
                ..
            } = settings.read().await.clone().validated();

            let refresh_interval = (adapter_refresh_secs / interval_secs).max(1);

            // ── Failover: état lu AVANT les mesures ──
            // La sonde du primaire a besoin de sa passerelle pour épingler la
            // route: on lit donc la configuration avant de lancer les I/O.
            let failover_cfg = state.read().await.failover.config.clone();

            // ── Mesures réseau (bloquantes: PowerShell + ping.exe) ──
            // Exécutées dans un thread dédié pour ne pas bloquer le runtime
            // async de Tauri (commandes et événements partagent ce runtime).
            let adapters_fresh = force_adapter_refresh
                || tick_count % refresh_interval == 1
                || cached_adapters.is_empty();
            force_adapter_refresh = false;
            let network_tick = tokio::task::spawn_blocking({
                let target = ping_target.clone();
                move || {
                    let adapters = if adapters_fresh {
                        match network::list_adapters() {
                            Ok(list) => Some(list),
                            Err(e) => {
                                logger::log_file(&format!("Monitor list_adapters ERROR: {e:#}"));
                                None
                            }
                        }
                    } else {
                        None
                    };

                    // Une seule lecture des détails par refresh: elle sert au
                    // statut des cartes ET à rafraîchir la passerelle/IP de la
                    // sonde. La liste déjà lue est réutilisée: pas de second
                    // Get-NetAdapter.
                    let details = if adapters_fresh && network::is_elevated() {
                        match adapters.as_ref() {
                            Some(list) => match network::get_all_adapter_details_from(list) {
                                Ok(details) => Some(details),
                                Err(e) => {
                                    logger::log_file(&format!(
                                        "ERROR get_all_adapter_details_from (monitor): {e:#}"
                                    ));
                                    None
                                }
                            },
                            None => None,
                        }
                    } else {
                        None
                    };

                    // La cible DNS peut changer de résolution: on la relit au
                    // même rythme que les cartes, jamais à chaque tick.
                    let resolved_target = if failover_cfg.enabled && adapters_fresh {
                        network::resolve_ipv4(&target).ok()
                    } else {
                        None
                    };

                    let (effective_cfg, refreshed) = match &details {
                        Some(details) => {
                            let (cfg, message) = refresh_failover_config(
                                &failover_cfg,
                                details,
                                resolved_target.as_deref(),
                            );
                            (cfg, message)
                        }
                        None => (failover_cfg.clone(), None),
                    };

                    // Statut affiché: ce que voit l'utilisateur, donc la route
                    // par défaut. Pendant un failover c'est le secondaire qui
                    // répond, et c'est bien l'information pertinente.
                    let global = match network::test_connectivity_to(&target) {
                        Ok(res) => res,
                        Err(e) => {
                            logger::log_file(&format!("Monitor ping ERROR ({target}): {e:#}"));
                            network::ConnectivityResult::unknown()
                        }
                    };

                    // Décision de failover: on teste le PRIMAIRE, pas la route
                    // par défaut. Un ping global reviendrait à interroger le
                    // secondaire (métrique 100 → 10 pendant un failover), qui
                    // répondrait 3 fois et ferait restaurer un primaire toujours
                    // coupé: c'est l'oscillation que la route épinglée supprime.
                    let primary = probe_primary(&target, &effective_cfg);

                    // Statut par adaptateur: uniquement au rythme de
                    // rafraîchissement. Sonder chaque adaptateur coûte 3
                    // processus (route + ping + retrait), soit ~16 processus
                    // pour 4 adaptateurs: à chaque tick cela effondre le budget
                    // de processus et allonge le tick d'environ 2 s. Un statut
                    // par adaptateur rafraîchi toutes les 30 s est suffisant:
                    // il sert à l'affichage, pas à la décision de failover.
                    // Sans élévation, la route épinglée est impossible et le
                    // repli `ping -S` ne garantit pas l'interface: mieux vaut
                    // un état « inconnu » qu'une mesure dégradée et un WARN
                    // toutes les 30 s.
                    let statuses = match (&adapters, &details) {
                        (Some(list), Some(details)) if network::is_elevated() => {
                            probe_adapter_statuses_with(&target, list, details)
                        }
                        _ => Vec::new(),
                    };

                    let refreshed = refreshed.map(|message| (effective_cfg, message));
                    (adapters, global, primary, statuses, refreshed)
                }
            })
            .await;

            // Un JoinError signifie que le thread de travail a paniqué: le tick
            // est abandonné, l'état affiché reste celui du tick précédent.
            let (maybe_adapters, global_connectivity, primary_outcome, statuses, refreshed) =
                match network_tick {
                    Ok(tick) => tick,
                    Err(e) => {
                        logger::log_file(&format!("ERROR monitor tick join: {e}"));
                        (
                            None,
                            network::ConnectivityResult::unknown(),
                            ProbeOutcome::Unmeasurable,
                            Vec::new(),
                            None,
                        )
                    }
                };

            if let Some(adapters) = maybe_adapters {
                // Ne journalise que lorsque la liste change réellement: une
                // ligne « 3 found » toutes les 30 s pour rien noyait le
                // journal et faisait croire à une activité permanente.
                let signature = adapter_signature(&adapters);
                if last_adapter_signature.as_deref() != Some(&signature) {
                    logger::log_file(&format!(
                        "Monitor adapters refreshed: {} found",
                        adapters.len()
                    ));
                    last_adapter_signature = Some(signature);
                }

                // La carte RNDIS du téléphone: son apparition ou sa
                // disparition est journalisée une seule fois.
                let rndis = adapters
                    .iter()
                    .find(|adapter| adb::is_rndis(&adapter.description))
                    .map(|adapter| adapter.name.clone());
                if rndis != last_rndis {
                    if let Some(name) = &rndis {
                        logger::log_file(&format!("USB: carte '{name}' détectée"));
                    }
                    last_rndis = rndis;
                }

                cached_adapters = adapters;
            }

            // ── Fraîcheur des paramètres de sonde ──
            // La configuration est mise à jour avant la décision: sinon la
            // sonde utiliserait l'ancienne passerelle jusqu'au tick suivant.
            if let Some((updated, message)) = refreshed {
                let applied = {
                    let mut guard = state.write().await;
                    let current = &guard.failover.config;
                    // La paire a pu changer pendant les I/O (disable puis
                    // enable): appliquer l'ancienne config écraserait la
                    // nouvelle. Le refresh ne concerne que la paire lue.
                    let same_pair = current.enabled
                        && current.primary_index == updated.primary_index
                        && current.secondary_index == updated.secondary_index;
                    if same_pair {
                        guard.failover.config = updated.clone();
                    }
                    same_pair
                };
                if applied {
                    logger::log_file(&message);
                    // En mémoire seulement: `persist_failover` écrira la
                    // configuration au prochain disable. Un crash la relit au
                    // démarrage et le refresh la corrige au premier tick.
                    let mut settings_guard = settings.write().await;
                    settings_guard.failover = updated;
                } else {
                    logger::log_file(
                        "WARN failover: paramètres rafraîchis ignorés, configuration changée ou désactivée pendant le tick",
                    );
                }
            }

            // ── Partage USB du téléphone (ADB) ──
            // Android ne garde pas la fonction `rndis` après un débranchement:
            // la commande est rejouée ici, tant qu'aucune carte RNDIS n'est
            // active sur le poste.
            //
            // Le travail part dans un thread détaché: une commande ADB lente
            // ne doit pas retarder le cycle de monitoring.
            if usb_tether_auto
                && !adb_busy.load(Ordering::Relaxed)
                && last_usb_check.elapsed() >= Duration::from_secs(USB_TETHER_CHECK_SECS)
            {
                last_usb_check = std::time::Instant::now();
                let adb_path = adb_path.clone();
                let armed_flag = usb_armed.clone();
                let serial_store = usb_serial.clone();
                let busy = adb_busy.clone();
                let warning_store = usb_warning.clone();

                adb_busy.store(true, Ordering::Relaxed);
                tokio::task::spawn_blocking(move || {
                    let outcome = match adb::Adb::open(&adb_path) {
                        Ok(mut client) => client.check(),
                        Err(reason) => adb::Outcome::Failed(reason),
                    };

                    match outcome {
                        adb::Outcome::Armed(serial) => {
                            *serial_store.lock().unwrap_or_else(|e| e.into_inner()) = Some(serial);
                            armed_flag.store(true, Ordering::Relaxed);
                        }
                        adb::Outcome::Failed(reason) => {
                            // Un même avertissement n'est pas rejoué: le
                            // journal se remplissait d'une ligne par tick.
                            let mut last = warning_store.lock().unwrap_or_else(|e| e.into_inner());
                            if last.as_deref() != Some(reason.as_str()) {
                                logger::log_file(&format!("WARN partage USB: {reason}"));
                                *last = Some(reason);
                            }
                        }
                        _ => {}
                    }
                    busy.store(false, Ordering::Relaxed);
                });
            }

            // Connectivité affichée: hystérésis pour ne pas clignoter sur un
            // ping perdu isolé. Le changement est journalisé une seule fois.
            match reachability.observe(global_connectivity.reachable) {
                ReachabilityChange::Online => logger::log_file("Monitor: connectivité rétablie"),
                ReachabilityChange::Offline => logger::log_file("Monitor: perte de connectivité"),
                ReachabilityChange::None => {}
            }

            // Le dernier statut connu est conservé entre deux rafraîchissements.
            if !statuses.is_empty() {
                cached_statuses = statuses;
            }

            // ── Failover: décision sous verrou, application hors verrou ──
            let mut failover_action = String::new();
            let mut metrics_to_set: Vec<(u32, u32)> = Vec::new();
            let mut failed_over_update: Option<bool> = None;
            let measurable = primary_outcome != ProbeOutcome::Unmeasurable;

            {
                let state_guard = state.read().await;
                let fo = &state_guard.failover;

                // Le compteur repart de zéro quand le failover vient d'être
                // activé ou désactivé par l'utilisateur.
                if fo.config.enabled != last_failover_enabled {
                    counters.reset();
                    last_failover_enabled = fo.config.enabled;
                }

                // `Unmeasurable` = route impossible ou passerelle absente:
                // aucune décision n'est prise sur ce tick et les compteurs
                // repartent de zéro. L'état est publié dans `probe_measurable`.
                if !measurable {
                    counters.reset();
                }

                let action = match primary_outcome {
                    ProbeOutcome::Reachable => decide(fo, &mut counters, true),
                    ProbeOutcome::Unreachable => decide(fo, &mut counters, false),
                    ProbeOutcome::Unmeasurable => FailoverAction::None,
                };

                match action {
                    FailoverAction::None => {}
                    FailoverAction::SwitchToSecondary => {
                        metrics_to_set.push((fo.config.secondary_index, network::METRIC_PRIMARY));
                        metrics_to_set.push((fo.config.primary_index, network::METRIC_SECONDARY));
                        failed_over_update = Some(true);
                        failover_action = format!("🔄 Failover → {}", fo.config.secondary_name);
                    }
                    FailoverAction::RestorePrimary => {
                        metrics_to_set.push((fo.config.primary_index, network::METRIC_PRIMARY));
                        metrics_to_set.push((fo.config.secondary_index, network::METRIC_SECONDARY));
                        failed_over_update = Some(false);
                        failover_action = format!("✅ Restauré → {}", fo.config.primary_name);
                    }
                }
            }

            // Le verrou d'application est tenu de la décision jusqu'à la
            // publication et au rétablissement nominal. disable/quit prennent
            // le même verrou avant de restaurer le journal: ils ne peuvent
            // donc pas être écrasés par un apply déjà décidé.
            let apply_guard = if metrics_to_set.is_empty() {
                None
            } else {
                Some(apply_lock.lock().await)
            };

            if apply_guard.is_some() {
                // Re-vérifier sous le verrou: disable a pu passer enabled=false
                // pendant les mesures, et le journal a pu être restauré/supprimé.
                let (enabled, pair) = {
                    let guard = state.read().await;
                    (
                        guard.failover.config.enabled,
                        [
                            guard.failover.config.primary_index,
                            guard.failover.config.secondary_index,
                        ],
                    )
                };
                let snapshot = crate::routing::RoutingSnapshot::load();
                let covered = routing_ready(true, pair, snapshot.as_ref());
                if !enabled || !covered {
                    logger::log_file(
                        "ERROR failover: métriques non appliquées, journal d'origine absent ou failover désactivé",
                    );
                    metrics_to_set.clear();
                    failed_over_update = None;
                    failover_action.clear();
                }
            }

            // Application des métriques hors verrou d'état.
            // L'état n'est mis à jour que si TOUTES les métriques ont été
            // appliquées: sinon `is_failed_over` resterait cohérent avec la
            // table de routage, et la bascule est retentée au tick suivant.
            let metrics_applied = apply_metrics(&metrics_to_set).await;

            // Métriques nominales à rétablir si le failover a été désactivé
            // pendant l'application (elle dure plusieurs secondes, hors verrou).
            let mut revert_nominal: Option<(u32, u32)> = None;
            if let Some(failed_over) = failed_over_update {
                let mut state_guard = state.write().await;
                let fo = &mut state_guard.failover;

                // Vérifié SOUS verrou d'écriture, en même temps que la publication:
                // `disable_auto_failover` a pu passer `enabled` à false sans voir
                // la bascule en cours. On ne publie alors rien et on remet les
                // métriques nominales, sinon le secondaire resterait prioritaire
                // sans que plus rien ne le restaure.
                if !fo.config.enabled {
                    revert_nominal = Some((fo.config.primary_index, fo.config.secondary_index));
                } else if metrics_applied {
                    if fo.is_failed_over != failed_over {
                        fo.last_switch = now_label();

                        if failed_over {
                            fo.failover_count += 1;
                            logger::log_file(&format!(
                                "FAILOVER: bascule sur '{}' ({})",
                                fo.config.secondary_name, fo.config.secondary_index
                            ));
                        } else {
                            logger::log_file(&format!(
                                "FAILOVER RECOVERY: retour sur '{}' ({})",
                                fo.config.primary_name, fo.config.primary_index
                            ));
                        }
                    }

                    fo.is_failed_over = failed_over;
                } else {
                    logger::log_file(&format!(
                        "ERROR {} ignoré: application des métriques échouée",
                        if failed_over {
                            "failover"
                        } else {
                            "retour primaire"
                        }
                    ));

                    // `decide()` a remis les compteurs à zéro en décidant
                    // l'action. On les réarme pour que la bascule soit
                    // retentie au tick suivant plutôt que dans deux ticks.
                    if failed_over {
                        counters.failures = FAILOVER_THRESHOLD;
                        counters.successes = 0;
                    } else {
                        counters.successes = RECOVERY_THRESHOLD;
                        counters.failures = 0;
                    }
                }
            }

            if let Some((primary, secondary)) = revert_nominal {
                logger::log_file(
                    "FAILOVER: désactivé pendant la bascule, métriques nominales rétablies",
                );
                if !apply_metrics(&[
                    (primary, network::METRIC_PRIMARY),
                    (secondary, network::METRIC_SECONDARY),
                ])
                .await
                {
                    logger::log_file("ERROR rétablissement des métriques nominales incomplet");
                }
            }

            // La restauration de disable/quit attend ce point: elle réapplique
            // ensuite les originales et supprime le journal.
            drop(apply_guard);

            let now = now_label();

            // ── Publication de l'état ──
            let event_payload = {
                let mut state_guard = state.write().await;
                state_guard.internet_reachable = reachability.is_online();
                state_guard.internet_known = reachability.is_known();
                state_guard.overall_latency_ms = if reachability.is_online() {
                    global_connectivity.latency_ms
                } else {
                    None
                };
                state_guard.adapters = cached_statuses.clone();
                state_guard.adapter_names =
                    cached_adapters.iter().map(|a| a.name.clone()).collect();
                state_guard.last_check = now.clone();
                state_guard.failover.probe_measurable = measurable;
                // Le journal est la condition d'une bascule sûre. Publié à
                // chaque tick pour qu'un échec de création au démarrage soit
                // visible, même si aucune bascule n'est tentée.
                let pair = [
                    state_guard.failover.config.primary_index,
                    state_guard.failover.config.secondary_index,
                ];
                let snapshot = crate::routing::RoutingSnapshot::load();
                let enabled = state_guard.failover.config.enabled;
                state_guard.failover.routing_ready =
                    routing_ready(enabled, pair, snapshot.as_ref());

                let mut payload = MonitorState {
                    internet_reachable: state_guard.internet_reachable,
                    internet_known: state_guard.internet_known,
                    overall_latency_ms: state_guard.overall_latency_ms,
                    adapters: state_guard.adapters.clone(),
                    adapter_names: state_guard.adapter_names.clone(),
                    last_check: state_guard.last_check.clone(),
                    failover: state_guard.failover.clone(),
                };
                if !failover_action.is_empty() {
                    payload.last_check = format!("{now} | {failover_action}");
                }
                payload
            };

            if let Err(e) = app_handle.emit("monitoring-update", &event_payload) {
                logger::log_file(&format!("ERROR emit monitoring-update: {e}"));
            }

            tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        }
    });
}

/// Vrai si le journal couvre la paire active; un failover désactivé n'a
/// besoin d'aucun journal.
fn routing_ready(
    enabled: bool,
    pair: [u32; 2],
    snapshot: Option<&crate::routing::RoutingSnapshot>,
) -> bool {
    !enabled || snapshot.is_some_and(|snapshot| snapshot.covers(pair))
}

/// Empreinte de la liste d'adaptateurs pour ne journaliser que les
/// changements réels (nom, index, statut).
fn adapter_signature(adapters: &[network::NetworkAdapter]) -> String {
    adapters
        .iter()
        .map(|a| format!("{}|{}|{}", a.interface_index, a.name, a.status))
        .collect::<Vec<_>>()
        .join(";")
}

/// Décide si une carte doit être sondée.
///
/// Une carte connectée, avec une adresse IPv4 et une passerelle valides, est
/// sondable. Le drapeau `is_virtual` n'écarte pas une carte routable: un VPN
/// virtuel avec passerelle (pleine tunnel) était sondé avant l'unification et
/// le reste. Une carte sans passerelle n'a rien à tester, son état reste
/// inconnu.
fn probe_target(
    adapter: &network::NetworkAdapter,
    details: &network::AdapterDetails,
) -> Option<network::RouteTarget> {
    if !adapter.is_connected {
        return None;
    }

    if !network::validate_gateway(details.default_gateway.trim()) {
        return None;
    }

    if details.ip_address.trim().is_empty() || details.ip_address == "N/A" {
        return None;
    }

    Some(network::RouteTarget {
        interface_index: details.interface_index,
        source_ip: Some(details.ip_address.clone()),
        gateway: Some(details.default_gateway.clone()),
    })
}

/// Interfaces réellement sondables: une seule règle, `probe_target`.
fn probe_candidates(
    adapters: &[network::NetworkAdapter],
    details: &[network::AdapterDetails],
) -> Vec<network::RouteTarget> {
    adapters
        .iter()
        .filter_map(|adapter| {
            let details = details
                .iter()
                .find(|d| d.interface_index == adapter.interface_index)?;

            probe_target(adapter, details)
        })
        .collect()
}

/// Traduit une sonde en statut affichable.
///
/// Absente ou dégradée => `status_known: false`: l'UI affiche « État inconnu »
/// au lieu de prétendre que l'adaptateur est déconnecté.
fn status_for(
    adapter: &network::NetworkAdapter,
    probe: Option<&network::ConnectivityResult>,
) -> AdapterStatus {
    let usable = probe.filter(|r| !r.degraded);

    AdapterStatus {
        name: adapter.name.clone(),
        reachable: usable.is_some_and(|r| r.reachable),
        latency_ms: usable.and_then(|r| r.latency_ms),
        status_known: usable.is_some(),
    }
}

//     8.8.8.8 ─┬─ route épinglée (ifA) ─> ping A ─> cible
//              └─ route épinglée (ifB) ─> ping B ─> cible
//
/// Teste chaque adaptateur connecté via une route hôte épinglée sur lui-même.
///
/// Un ping global mesure surtout la route par défaut: il ne dit rien de la
/// santé d'un adaptateur donné. Les sondes sont séquentielles, une seule route
/// `/32` servant à la fois.
fn probe_adapter_statuses_with(
    target: &str,
    adapters: &[network::NetworkAdapter],
    details: &[network::AdapterDetails],
) -> Vec<AdapterStatus> {
    let connected: Vec<&network::NetworkAdapter> =
        adapters.iter().filter(|a| a.is_connected).collect();

    if connected.is_empty() {
        return Vec::new();
    }

    // Les détails sont déjà lus par le tick: une seule requête pour tous les
    // adaptateurs, puis un ping chacun.
    let routes = probe_candidates(adapters, details);
    let probes = network::probe_routes(target, &routes);

    connected
        .iter()
        .map(|adapter| {
            let probe = probes
                .iter()
                .find(|(index, _)| *index == adapter.interface_index)
                .map(|(_, result)| result);

            status_for(adapter, probe)
        })
        .collect()
}

/// Applique une liste de métriques. Retourne `true` seulement si toutes ont
/// réussi: un échec partiel laisse la table de routage incohérente, il est
/// donc remonté tel quel au lieu d'être masqué.
async fn apply_metrics(metrics: &[(u32, u32)]) -> bool {
    if metrics.is_empty() {
        return true;
    }

    let targets = metrics.to_vec();
    let result = tokio::task::spawn_blocking(move || {
        let mut all_ok = true;

        for (index, metric) in targets {
            if let Err(e) = network::set_routing_metric(index, metric) {
                logger::log_file(&format!(
                    "ERROR set_routing_metric({index}, {metric}): {e:#}"
                ));
                all_ok = false;
            }
        }

        all_ok
    })
    .await;

    match result {
        Ok(ok) => ok,
        Err(e) => {
            logger::log_file(&format!("ERROR apply_metrics join: {e}"));
            false
        }
    }
}

fn now_label() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(enabled: bool, is_failed_over: bool) -> FailoverState {
        FailoverState {
            config: FailoverConfig {
                enabled,
                ..Default::default()
            },
            is_failed_over,
            ..Default::default()
        }
    }

    fn snapshot_de_paire() -> crate::routing::RoutingSnapshot {
        crate::routing::RoutingSnapshot {
            version: 1,
            links: [7, 12]
                .into_iter()
                .map(|interface_index| crate::routing::LinkSnapshot {
                    interface_index,
                    name: format!("if{interface_index}"),
                    metric: Some(10),
                    automatic: Some(false),
                })
                .collect(),
        }
    }

    #[test]
    fn routing_ready_exige_un_journal_pour_la_paire() {
        let snapshot = snapshot_de_paire();

        assert!(routing_ready(false, [7, 12], None));
        assert!(!routing_ready(true, [7, 12], None));
        assert!(routing_ready(true, [7, 12], Some(&snapshot)));
        assert!(!routing_ready(true, [7, 9], Some(&snapshot)));
    }

    #[test]
    fn pas_de_bascule_apres_un_seul_echec() {
        let mut c = FailoverCounters::default();
        assert_eq!(
            decide(&state(true, false), &mut c, false),
            FailoverAction::None
        );
        assert_eq!(c.failures, 1);
    }

    #[test]
    fn bascule_apres_deux_echecs_consecutifs() {
        let mut c = FailoverCounters::default();
        let s = state(true, false);

        assert_eq!(decide(&s, &mut c, false), FailoverAction::None);
        assert_eq!(decide(&s, &mut c, false), FailoverAction::SwitchToSecondary);
    }

    #[test]
    fn un_succes_isole_ne_restaure_pas() {
        let mut c = FailoverCounters::default();
        let s = state(true, true);

        assert_eq!(decide(&s, &mut c, true), FailoverAction::None);
        assert_eq!(c.successes, 1);
        assert_eq!(decide(&s, &mut c, false), FailoverAction::None);
        assert_eq!(decide(&s, &mut c, true), FailoverAction::None);
        assert_eq!(decide(&s, &mut c, true), FailoverAction::None);
        assert_eq!(decide(&s, &mut c, true), FailoverAction::RestorePrimary);
    }

    #[test]
    fn restauration_apres_trois_succes_consecutifs() {
        let mut c = FailoverCounters::default();
        let s = state(true, true);

        assert_eq!(decide(&s, &mut c, true), FailoverAction::None);
        assert_eq!(decide(&s, &mut c, true), FailoverAction::None);
        assert_eq!(decide(&s, &mut c, true), FailoverAction::RestorePrimary);
    }

    #[test]
    fn pas_de_flapping_alternance_echec_succes() {
        let mut c = FailoverCounters::default();
        let s = state(true, false);

        for _ in 0..20 {
            assert_eq!(decide(&s, &mut c, false), FailoverAction::None);
            assert_eq!(decide(&s, &mut c, true), FailoverAction::None);
        }
    }

    #[test]
    fn pas_de_flapping_pendant_un_failover_actif() {
        let mut c = FailoverCounters::default();
        let s = state(true, true);

        // Pendant un failover actif, le primaire reste coupé: une mesure
        // réussie isolée ne doit pas le restaurer.
        for _ in 0..5 {
            assert_eq!(decide(&s, &mut c, false), FailoverAction::None);
            assert_eq!(decide(&s, &mut c, true), FailoverAction::None);
        }
    }

    #[test]
    fn compteurs_remis_a_zero_au_changement_d_etat() {
        let mut c = FailoverCounters::default();
        let s = state(true, false);

        decide(&s, &mut c, false);
        assert_eq!(decide(&s, &mut c, false), FailoverAction::SwitchToSecondary);
        assert_eq!(c, FailoverCounters::default());

        let failed_over = state(true, true);
        decide(&failed_over, &mut c, true);
        decide(&failed_over, &mut c, true);
        assert_eq!(
            decide(&failed_over, &mut c, true),
            FailoverAction::RestorePrimary
        );
        assert_eq!(c, FailoverCounters::default());
    }

    #[test]
    fn compteurs_reinitialises_quand_failover_desactive() {
        let mut c = FailoverCounters::default();
        let s = state(true, false);

        decide(&s, &mut c, false);
        assert_eq!(c.failures, 1);

        let disabled = state(false, false);
        assert_eq!(decide(&disabled, &mut c, false), FailoverAction::None);
        assert_eq!(c, FailoverCounters::default());
    }

    #[test]
    fn seuils_sont_ceux_attendus() {
        assert_eq!(FAILOVER_THRESHOLD, 2);
        assert_eq!(RECOVERY_THRESHOLD, 3);
    }

    #[test]
    fn adapter_status_deserialise_sans_status_known() {
        // Compatibilité: un état sérialisé par une version antérieure (ou un
        // frontend qui ignore le champ) doit rester lisible, avec l'état
        // « connu » par défaut.
        let legacy = r#"{"name": "Wi-Fi", "reachable": true, "latency_ms": 12}"#;
        let parsed: AdapterStatus = serde_json::from_str(legacy).unwrap();
        assert!(parsed.status_known);

        let unknown =
            r#"{"name": "Wi-Fi", "reachable": false, "latency_ms": null, "status_known": false}"#;
        let parsed: AdapterStatus = serde_json::from_str(unknown).unwrap();
        assert!(!parsed.status_known);
    }

    #[test]
    fn sauvegarde_atomique_sans_residu() {
        let dir = std::env::temp_dir().join(format!("dualink-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        // Deux écritures: la seconde remplace la première, sans résidu .tmp.
        write_atomic(&path, "{\"interval_secs\":5}").unwrap();
        write_atomic(&path, "{\"interval_secs\":30}").unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"interval_secs\":30}"
        );
        assert!(!dir.join("settings.json.tmp").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_validees_au_chargement() {
        let too_fast = Settings {
            interval_secs: 0,
            ping_target: String::new(),
            adapter_refresh_secs: 1,
            ..Settings::default()
        }
        .validated();
        assert_eq!(too_fast.interval_secs, MIN_INTERVAL_SECS);
        assert_eq!(too_fast.adapter_refresh_secs, MIN_REFRESH_SECS);
        assert_eq!(too_fast.ping_target, network::DEFAULT_PING_TARGET);

        let too_slow = Settings {
            interval_secs: 10_000,
            ping_target: "  1.1.1.1  ".to_string(),
            adapter_refresh_secs: 10_000,
            ..Settings::default()
        }
        .validated();
        assert_eq!(too_slow.interval_secs, MAX_INTERVAL_SECS);
        assert_eq!(too_slow.adapter_refresh_secs, MAX_REFRESH_SECS);
        assert_eq!(too_slow.ping_target, "1.1.1.1");

        let injectable = Settings {
            interval_secs: 5,
            ping_target: "8.8.8.8 & calc.exe".to_string(),
            adapter_refresh_secs: 30,
            ..Settings::default()
        }
        .validated();
        assert_eq!(injectable.ping_target, network::DEFAULT_PING_TARGET);
    }

    #[test]
    fn reglages_adb_par_defaut_et_bornes() {
        let defaults = Settings::default();
        assert!(defaults.usb_tether_auto);
        assert_eq!(defaults.adb_path, "");

        // Un fichier écrit avant l'option ADB doit rester lisible.
        let legacy: Settings = serde_json::from_str(
            r#"{"interval_secs":5,"ping_target":"1.1.1.1","adapter_refresh_secs":30}"#,
        )
        .unwrap();
        assert!(legacy.usb_tether_auto);

        let path = Settings {
            adb_path: "  C:\\Program Files\\adb.exe  ".to_string(),
            ..Settings::default()
        }
        .validated();
        assert_eq!(path.adb_path, "C:\\Program Files\\adb.exe");
    }

    fn adapter(name: &str, description: &str, status: &str) -> network::NetworkAdapter {
        network::NetworkAdapter {
            name: name.to_string(),
            interface_index: 0,
            status: status.to_string(),
            mac_address: "N/A".to_string(),
            speed: "N/A".to_string(),
            description: description.to_string(),
            is_connected: status == "Up",
            is_virtual: false,
        }
    }

    #[test]
    fn un_ping_perdu_ne_fait_pas_clignoter_l_etat() {
        let mut r = Reachability::default();

        assert_eq!(r.observe(true), ReachabilityChange::Online);
        assert!(r.is_online());

        // Un échec isolé (Wi-Fi, changement de route pendant une bascule)
        // laisse l'en-tête « Connecté ».
        assert_eq!(r.observe(false), ReachabilityChange::None);
        assert!(r.is_online());

        assert_eq!(r.observe(false), ReachabilityChange::Offline);
        assert!(!r.is_online());

        assert_eq!(r.observe(true), ReachabilityChange::Online);
        assert!(r.is_online());
    }

    #[test]
    fn etat_inconnu_avant_la_premiere_mesure() {
        let mut r = Reachability::default();
        assert!(!r.is_known());

        assert_eq!(r.observe(false), ReachabilityChange::None);
        assert!(!r.is_known());
        assert!(!r.is_online());

        assert_eq!(r.observe(false), ReachabilityChange::Offline);
        assert!(r.is_known());
        assert!(!r.is_online());
    }

    #[test]
    fn un_succes_efface_les_echecs_accumules() {
        let mut r = Reachability::default();
        assert_eq!(r.observe(true), ReachabilityChange::Online);

        assert_eq!(r.observe(false), ReachabilityChange::None);
        assert_eq!(r.observe(true), ReachabilityChange::None);
        assert_eq!(r.observe(false), ReachabilityChange::None);
        assert!(r.is_online());

        assert_eq!(r.observe(false), ReachabilityChange::Offline);
    }

    fn probe(target: &str, icmp: Option<bool>, tcp: Option<bool>) -> network::TargetProbe {
        network::TargetProbe {
            target: target.to_string(),
            icmp,
            tcp,
            measurable: icmp.is_some() || tcp.is_some(),
        }
    }

    #[test]
    fn cible_qui_filtre_l_icmp_reste_joignable() {
        // Cas qui provoquait les fausses bascules: la cible répond en TCP 443
        // mais ignore l'ICMP.
        let probes = vec![probe("1.1.1.1", Some(false), Some(true))];

        assert_eq!(link_reachable(&probes), ProbeOutcome::Reachable);
    }

    #[test]
    fn une_seule_mesure_suffit_a_conclure() {
        // ICMP répondu: le TCP n'est même pas lancé.
        let probes = vec![probe("1.1.1.1", Some(true), None)];

        assert_eq!(link_reachable(&probes), ProbeOutcome::Reachable);
    }

    #[test]
    fn cible_joignable_minoritaire_ne_bascule_pas() {
        // Cible interne de l'utilisateur joignable, deux résolveurs publics
        // bloqués par un filtrage d'entreprise: un vote majoritaire simple
        // condamnerait ce primaire sain.
        let probes = vec![
            probe("10.0.0.9", Some(true), None),
            probe("1.1.1.1", Some(false), Some(false)),
            probe("8.8.8.8", Some(false), Some(false)),
        ];

        assert_eq!(link_reachable(&probes), ProbeOutcome::Reachable);
    }

    #[test]
    fn toutes_les_cibles_muettes_basculent() {
        let probes = vec![
            probe("1.1.1.1", Some(false), Some(false)),
            probe("8.8.8.8", Some(false), Some(false)),
        ];

        assert_eq!(link_reachable(&probes), ProbeOutcome::Unreachable);
    }

    #[test]
    fn aucune_mesure_laisse_la_decision_en_suspens() {
        // Route impossible à épingler: aucune mesure, donc pas de décision.
        let probes = vec![probe("1.1.1.1", None, None)];

        assert_eq!(link_reachable(&probes), ProbeOutcome::Unmeasurable);
        assert_eq!(link_reachable(&[]), ProbeOutcome::Unmeasurable);
    }

    #[test]
    fn journal_une_ligne_par_transition_de_sonde() {
        assert_eq!(
            verdict_transition(None, false),
            Some("Sonde primaire: aucune cible joignable")
        );
        assert_eq!(
            verdict_transition(Some(true), false),
            Some("Sonde primaire: aucune cible joignable")
        );
        assert_eq!(verdict_transition(Some(false), false), None);
        assert_eq!(
            verdict_transition(Some(false), true),
            Some("Sonde primaire: de nouveau joignable")
        );
        assert_eq!(verdict_transition(Some(true), true), None);
        assert_eq!(verdict_transition(None, true), None);
    }

    #[test]
    fn sonde_suspendue_sans_passerelle_ou_desactivee() {
        // Câblage de bout en bout, sans réseau: les deux sorties anticipées de
        // probe_primary ne doivent rien mesurer du tout.
        let mut config = failover_config();
        config.primary_gateway = None;
        assert_eq!(
            probe_primary("1.1.1.1", &config),
            ProbeOutcome::Unmeasurable
        );

        config.primary_gateway = Some("192.168.1.1".to_string());
        config.enabled = false;
        assert_eq!(
            probe_primary("1.1.1.1", &config),
            ProbeOutcome::Unmeasurable
        );
    }

    #[test]
    fn resume_des_mesures_par_cible() {
        // Une bascule doit être explicable dans le journal.
        let probes = vec![
            probe("1.1.1.1", Some(true), None),
            probe("8.8.8.8", Some(false), Some(false)),
        ];

        assert_eq!(
            probe_summary(&probes),
            "1.1.1.1(icmp ok, tcp -), 8.8.8.8(icmp ko, tcp ko)"
        );
    }

    #[test]
    fn liste_de_cibles_completee_et_sans_doublon() {
        assert_eq!(probe_list(&[], "1.1.1.1"), vec!["1.1.1.1", "8.8.8.8"]);

        // La cible de l'utilisateur passe en premier, les secours complètent.
        assert_eq!(
            probe_list(&["9.9.9.9".to_string()], ""),
            vec!["9.9.9.9", "1.1.1.1", "8.8.8.8"]
        );

        // Une cible déjà présente n'est pas doublée.
        assert_eq!(
            probe_list(&["8.8.8.8".to_string()], "1.1.1.1"),
            vec!["8.8.8.8", "1.1.1.1"]
        );

        // Jamais plus de trois cibles.
        assert_eq!(
            probe_list(&["9.9.9.9".to_string(), "1.0.0.1".to_string()], ""),
            vec!["9.9.9.9", "1.0.0.1", "1.1.1.1"]
        );
    }

    #[test]
    fn cibles_completees_depuis_la_cible_du_tick() {
        // Configuration sans cibles persistées (écrite avant ce champ): la
        // cible du tick sert de départ, les secours complètent.
        let config = FailoverConfig {
            enabled: true,
            ..Default::default()
        };

        assert_eq!(
            config.targets_for("10.0.0.9"),
            vec!["10.0.0.9", "1.1.1.1", "8.8.8.8"]
        );
    }

    #[test]
    fn liste_persistee_prime_sur_le_repli() {
        let config = FailoverConfig {
            enabled: true,
            probe_targets: vec!["9.9.9.9".to_string()],
            ..Default::default()
        };

        assert_eq!(
            config.targets_for("10.0.0.9").first().map(String::as_str),
            Some("9.9.9.9")
        );
    }

    #[test]
    fn signature_adaptateurs_stable_et_sensible_au_statut() {
        let a = vec![adapter("Wi-Fi", "Realtek", "Up")];
        let b = vec![adapter("Wi-Fi", "Realtek", "Up")];
        assert_eq!(adapter_signature(&a), adapter_signature(&b));

        let c = vec![adapter("Wi-Fi", "Realtek", "Disabled")];
        assert_ne!(adapter_signature(&a), adapter_signature(&c));
    }

    fn details(name: &str, index: u32, ip: &str, gateway: &str) -> network::AdapterDetails {
        network::AdapterDetails {
            name: name.to_string(),
            interface_index: index,
            status: "Up".to_string(),
            description: "desc".to_string(),
            mac_address: "N/A".to_string(),
            speed: "N/A".to_string(),
            ip_address: ip.to_string(),
            subnet_mask: Some("255.255.255.0".to_string()),
            default_gateway: gateway.to_string(),
            dns_servers: "N/A".to_string(),
            dhcp_enabled: Some(true),
            routing_metric: None,
            automatic_metric: Some(true),
            details_known: true,
        }
    }

    #[test]
    fn rafraichit_gateway_et_ip_depuis_la_carte() {
        let config = failover_config();
        let details = vec![details("Wi-Fi", 7, "192.168.1.99", "192.168.1.254")];

        let (updated, message) = refresh_failover_config(&config, &details, Some("9.9.9.9"));

        assert_eq!(updated.primary_gateway.as_deref(), Some("192.168.1.254"));
        assert_eq!(updated.primary_ip.as_deref(), Some("192.168.1.99"));
        assert_eq!(
            updated.probe_targets.first().map(String::as_str),
            Some("9.9.9.9")
        );
        assert!(message.unwrap().contains("192.168.1.254"));
    }

    #[test]
    fn refresh_sans_changement_reste_silencieux() {
        let config = failover_config();
        let details = vec![details("Wi-Fi", 7, "192.168.1.20", "192.168.1.1")];

        let (updated, message) = refresh_failover_config(&config, &details, Some("1.1.1.1"));

        assert_eq!(updated, config);
        assert!(message.is_none());
    }

    #[test]
    fn refresh_inconnu_garde_les_valeurs_valides() {
        let config = failover_config();
        let mut primary = details("Wi-Fi", 7, "N/A", "N/A");
        primary.details_known = false;

        let (updated, message) = refresh_failover_config(&config, &[primary], None);

        assert_eq!(updated.primary_gateway, config.primary_gateway);
        assert_eq!(updated.primary_ip, config.primary_ip);
        assert_eq!(updated.probe_targets, config.probe_targets);
        assert!(message.is_none());
    }

    #[test]
    fn refresh_ignore_une_carte_primaire_absente() {
        let config = failover_config();
        let details = vec![details("Ethernet", 12, "192.168.1.30", "192.168.1.254")];

        let (updated, message) = refresh_failover_config(&config, &details, Some("9.9.9.9"));

        assert_eq!(updated, config);
        assert!(message.is_none());
    }

    #[test]
    fn passerelle_invalide_suspend_la_sonde() {
        let config = failover_config();
        let details = vec![details("Wi-Fi", 7, "192.168.1.20", "")];

        let (updated, message) = refresh_failover_config(&config, &details, Some("9.9.9.9"));

        assert_eq!(updated.primary_gateway, None);
        assert!(message.is_some());
    }

    #[test]
    fn refresh_desactive_reste_silencieux() {
        let mut config = failover_config();
        config.enabled = false;
        let details = vec![details("Wi-Fi", 7, "192.168.1.99", "192.168.1.254")];

        let (updated, message) = refresh_failover_config(&config, &details, Some("9.9.9.9"));

        assert_eq!(updated, config);
        assert!(message.is_none());
    }

    fn up_adapter(name: &str, index: u32) -> network::NetworkAdapter {
        network::NetworkAdapter {
            name: name.to_string(),
            interface_index: index,
            status: "Up".to_string(),
            mac_address: "N/A".to_string(),
            speed: "N/A".to_string(),
            description: "desc".to_string(),
            is_connected: true,
            is_virtual: false,
        }
    }

    #[test]
    fn ne_sonde_pas_un_adaptateur_sans_passerelle() {
        let adapters = vec![up_adapter("Wi-Fi", 1), up_adapter("vEthernet", 2)];
        let details = vec![
            details("Wi-Fi", 1, "192.168.1.10", "192.168.1.1"),
            details("vEthernet", 2, "172.28.32.1", ""),
        ];

        let routes = probe_candidates(&adapters, &details);

        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].interface_index, 1);
    }

    #[test]
    fn carte_virtuelle_routable_reste_sondee() {
        // Un VPN pleine tunnel est `Virtual` mais expose une passerelle:
        // la sélection historique le sondait, l'unification le conserve.
        let mut vpn = up_adapter("VPN", 4);
        vpn.is_virtual = true;
        let details = vec![details("VPN", 4, "10.8.0.2", "10.8.0.1")];

        let routes = probe_candidates(&[vpn], &details);

        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].interface_index, 4);
    }

    #[test]
    fn carte_virtuelle_sans_passerelle_n_est_pas_sondee() {
        let mut switch = up_adapter("vEthernet", 2);
        switch.is_virtual = true;
        let details = vec![details("vEthernet", 2, "172.28.32.1", "")];

        assert!(probe_candidates(&[switch], &details).is_empty());
    }

    #[test]
    fn statut_inconnu_quand_la_sonde_manque() {
        let a = up_adapter("vEthernet", 2);
        let s = status_for(&a, None);

        assert!(!s.reachable);
        assert!(!s.status_known);
        assert_eq!(s.latency_ms, None);
    }

    #[test]
    fn statut_degrade_reste_inconnu() {
        let a = up_adapter("Wi-Fi", 1);
        let probe = network::ConnectivityResult {
            reachable: true,
            latency_ms: Some(12),
            degraded: true,
        };

        let s = status_for(&a, Some(&probe));

        assert!(!s.reachable);
        assert!(!s.status_known);
        assert_eq!(s.latency_ms, None);
    }

    #[test]
    fn statut_connu_quand_la_sonde_est_fiable() {
        let a = up_adapter("Wi-Fi", 1);
        let probe = network::ConnectivityResult {
            reachable: true,
            latency_ms: Some(12),
            degraded: false,
        };

        let s = status_for(&a, Some(&probe));

        assert!(s.reachable);
        assert!(s.status_known);
        assert_eq!(s.latency_ms, Some(12));
    }

    fn failover_config() -> FailoverConfig {
        FailoverConfig {
            enabled: true,
            primary_index: 7,
            secondary_index: 12,
            primary_name: "Wi-Fi".to_string(),
            secondary_name: "Ethernet".to_string(),
            primary_gateway: Some("192.168.1.1".to_string()),
            primary_ip: Some("192.168.1.20".to_string()),
            probe_targets: vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()],
        }
    }

    #[test]
    fn redemarrage_en_pleine_bascule_reprend_la_bascule() {
        // L'app est tuée pendant une bascule: la table de routage garde
        // secondaire=10 et primaire=100. `run()` repartait pourtant d'un
        // MonitorState::default(), donc `is_failed_over = false` et l'UI
        // affichait « aucun failover » alors que le routage restait basculé.
        let redemarrage = FailoverState {
            config: failover_config(),
            ..Default::default()
        };
        assert!(!redemarrage.is_failed_over, "etat par defaut au demarrage");

        let (restored, message) = reconcile_failover(
            redemarrage,
            Some(network::METRIC_SECONDARY),
            Some(network::METRIC_PRIMARY),
        );

        assert!(
            restored.is_failed_over,
            "la bascule doit survivre au redemarrage"
        );
        assert_eq!(restored.config.secondary_name, "Ethernet");

        let message = message.expect("l'ecart doit etre journalise");
        assert!(
            message.contains("12"),
            "le journal doit nommer le secondaire: {message}"
        );
    }

    #[test]
    fn redemarrage_sur_metriques_nominales_ne_reaffiche_pas_de_bascule() {
        let redemarrage = FailoverState {
            config: failover_config(),
            ..Default::default()
        };

        let (state, message) = reconcile_failover(
            redemarrage,
            Some(network::METRIC_PRIMARY),
            Some(network::METRIC_SECONDARY),
        );

        assert!(!state.is_failed_over);
        assert!(message.is_none(), "rien a signaler: {message:?}");
    }

    #[test]
    fn metriques_inattendues_signalees_sans_deviner_l_etat() {
        let redemarrage = FailoverState {
            config: failover_config(),
            ..Default::default()
        };

        let (state, message) = reconcile_failover(redemarrage, Some(5), None);

        assert!(!state.is_failed_over);
        assert!(
            message.is_some(),
            "des metriques inconnues doivent etre signalees"
        );
    }

    #[test]
    fn failover_desactive_ignore_la_table_de_routage() {
        let mut config = failover_config();
        config.enabled = false;
        let redemarrage = FailoverState {
            config,
            ..Default::default()
        };

        let (state, message) = reconcile_failover(
            redemarrage,
            Some(network::METRIC_SECONDARY),
            Some(network::METRIC_PRIMARY),
        );

        assert!(!state.is_failed_over);
        assert!(message.is_none());
    }

    #[test]
    fn settings_conserve_la_configuration_failover() {
        let settings = Settings {
            failover: failover_config(),
            ..Settings::default()
        };

        let relu: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();

        assert!(relu.failover.enabled);
        assert_eq!(relu.failover.secondary_index, 12);
        assert_eq!(relu.failover.probe_targets, vec!["1.1.1.1", "8.8.8.8"]);
    }

    #[test]
    fn settings_sans_failover_restent_lisibles() {
        // Fichier ecrit avant la persistance du failover.
        let legacy = r#"{"interval_secs":5,"ping_target":"1.1.1.1","adapter_refresh_secs":30}"#;
        let relu: Settings = serde_json::from_str(legacy).unwrap();

        assert!(!relu.failover.enabled);
    }

    #[test]
    fn etat_failover_sans_probe_measurable_reste_lisible() {
        let legacy = r#"{"config":{"enabled":false,"primary_index":0,"secondary_index":0,"primary_name":"","secondary_name":""},"is_failed_over":false,"failover_count":0,"last_switch":"Never"}"#;
        let parsed: FailoverState = serde_json::from_str(legacy).unwrap();

        assert!(parsed.probe_measurable);
        assert!(parsed.routing_ready);
    }
}
