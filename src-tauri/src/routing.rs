//! Sauvegarde des métriques d'origine avant toute écriture de DualLink.
//!
//! `set_routing_metric` impose une métrique manuelle (10/100) et désactive la
//! métrique automatique. Sans ce journal, un arrêt de l'app laisse ces valeurs
//! en place: l'utilisateur ne retrouve jamais son réglage d'origine. Le
//! fichier `routing.json` est écrit AVANT l'application, puis supprimé après
//! restauration complète; les interfaces non restaurées (échec ou carte
//! absente) restent dans le journal.

use crate::logger;
use crate::network::{self, AdapterDetails};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Once;

/// Version du format: un futur champ ne doit pas être relu comme un journal
/// valide par une version antérieure.
const SNAPSHOT_VERSION: u32 = 1;
const SNAPSHOT_FILE: &str = "routing.json";

/// Le monitor relit le journal À CHAQUE tick: un journal inutilisable ne doit
/// pas produire un WARN toutes les 5 s. La première erreur suffit à alerter.
static WARN_UNUSABLE: Once = Once::new();

fn warn_unusable(message: &str) {
    WARN_UNUSABLE.call_once(|| logger::log_file(message));
}

/// Remplace atomiquement le journal et force l'écriture sur disque.
///
/// `std::fs::rename` remplace bien la cible sous Windows, mais sans
/// `MOVEFILE_WRITE_THROUGH`: le renommage pouvait être confirmé alors que
/// l'entrée de répertoire n'était pas encore durable. Le journal est la
/// dernière copie des métriques d'origine; il doit survivre à une coupure.
#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let from: Vec<u16> = from
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let to: Vec<u16> = to
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: les deux chemins sont des chaînes UTF-16 terminées par NUL,
    // valides pendant l'appel; les drapeaux sont des constantes Win32.
    let ok = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Valeurs d'origine d'une interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LinkSnapshot {
    pub(crate) interface_index: u32,
    /// Nom conservé pour retrouver la carte si son index a changé.
    pub(crate) name: String,
    /// `InterfaceMetric` d'origine, absente si la lecture a échoué.
    #[serde(default)]
    pub(crate) metric: Option<u32>,
    /// `AutomaticMetric` d'origine, absente si la lecture a échoué.
    #[serde(default)]
    pub(crate) automatic: Option<bool>,
}

/// Journal des deux interfaces appliquées par DualLink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RoutingSnapshot {
    #[serde(default = "default_version")]
    pub(crate) version: u32,
    pub(crate) links: Vec<LinkSnapshot>,
}

fn default_version() -> u32 {
    SNAPSHOT_VERSION
}

impl RoutingSnapshot {
    /// Capture les valeurs d'origine de la paire, ou refuse avant toute
    /// écriture si une carte (ou sa métrique) est illisible.
    fn from_details(details: &[AdapterDetails], indexes: [u32; 2]) -> Result<Self, String> {
        validate_pair(indexes, "rien à sauvegarder")?;

        let mut links = Vec::with_capacity(2);
        for index in indexes {
            let detail = details
                .iter()
                .find(|d| d.interface_index == index)
                .ok_or_else(|| format!("Carte introuvable (if {index})"))?;

            // Sans AutomaticMetric connu, on ne sait pas s'il faut réactiver
            // l'automatique. S'il était désactivé, la métrique manuelle est
            // nécessaire pour la reposer. Refuser avant l'écriture évite de
            // croire l'origine sauvegardée.
            links.push(LinkSnapshot {
                interface_index: detail.interface_index,
                name: detail.name.clone(),
                metric: detail.routing_metric,
                automatic: detail.automatic_metric,
            });
        }

        Self::validate_links(&links)?;
        Ok(Self {
            version: SNAPSHOT_VERSION,
            links,
        })
    }

    /// Règle unique de validité, partagée par la capture et la lecture.
    fn validate_links(links: &[LinkSnapshot]) -> Result<(), String> {
        if links.is_empty() || links.len() > 2 {
            return Err("journal routing: nombre de liens invalide".to_string());
        }

        for (position, link) in links.iter().enumerate() {
            if link.name.trim().is_empty() {
                return Err(format!(
                    "Nom d'interface vide (if {}): journal invalide",
                    link.interface_index
                ));
            }
            match link.automatic {
                None => {
                    return Err(format!(
                        "AutomaticMetric illisible sur '{}' (if {}): impossible de sauvegarder l'origine",
                        link.name, link.interface_index
                    ));
                }
                Some(false) if link.metric.is_none() => {
                    return Err(format!(
                        "Métrique manuelle illisible sur '{}' (if {}): impossible de sauvegarder l'origine",
                        link.name, link.interface_index
                    ));
                }
                _ => {}
            }
            if links[position + 1..]
                .iter()
                .any(|other| other.interface_index == link.interface_index)
            {
                return Err(same_card(link.interface_index, "journal refusé"));
            }
        }

        Ok(())
    }

    /// Vrai si le journal décrit exactement la paire demandée.
    pub(crate) fn covers(&self, indexes: [u32; 2]) -> bool {
        indexes[0] != indexes[1]
            && indexes
                .iter()
                .all(|index| self.links.iter().any(|link| link.interface_index == *index))
    }

    fn path() -> PathBuf {
        let base = std::env::var("LOCALAPPDATA").unwrap_or_default();
        PathBuf::from(base).join("DualLink").join(SNAPSHOT_FILE)
    }

    /// Écriture atomique: un arrêt en cours d'écriture ne doit pas laisser un
    /// JSON tronqué, sinon les métriques d'origine sont perdues.
    fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("création du dossier routing: {e}"))?;
        }

        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("sérialisation routing: {e}"))?;
        let tmp = path.with_extension("json.tmp");

        // Le temporaire est synchronisé avant le renommage: sans ce flush,
        // un arrêt brutal pouvait perdre le journal alors que les métriques
        // étaient déjà appliquées. Une erreur d'écriture laisse le journal
        // existant intact et empêche l'appelant d'appliquer.
        let write = (|| -> Result<(), String> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|e| format!("ouverture de {}: {e}", tmp.display()))?;
            file.write_all(json.as_bytes())
                .map_err(|e| format!("écriture de {}: {e}", tmp.display()))?;
            file.sync_all()
                .map_err(|e| format!("synchronisation de {}: {e}", tmp.display()))
        })();
        if let Err(e) = write {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("écriture routing: {e}"));
        }

        if let Err(e) = replace_file(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("renommage routing: {e}"));
        }
        Ok(())
    }

    /// Seule lecture publique, tolérante par conception: le monitor doit
    /// pouvoir publier `routing_ready=false` sans interrompre son tick. Les
    /// opérations qui restaurent utilisent la lecture stricte interne.
    pub(crate) fn load() -> Option<Self> {
        Self::load_tolerant_from(&Self::path())
    }

    fn load_tolerant_from(path: &Path) -> Option<Self> {
        match Self::load_checked_from(path) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                warn_unusable(&format!("WARN routing: {e}"));
                None
            }
        }
    }

    /// Lecture stricte: une erreur d'accès n'est pas un journal absent.
    ///
    /// `Ok(None)` ne couvre que l'absence. Un journal présent mais inutilisable
    /// est une erreur et reste en place: le remplacer perdrait les originales.
    fn load_checked_from(path: &Path) -> Result<Option<Self>, String> {
        let data = match std::fs::read_to_string(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!("lecture de {} impossible: {e}", path.display()));
            }
        };

        match serde_json::from_str::<Self>(&data) {
            Ok(snapshot) if snapshot.version == SNAPSHOT_VERSION && snapshot.is_valid() => {
                Ok(Some(snapshot))
            }
            Ok(snapshot) if snapshot.version != SNAPSHOT_VERSION => Err(format!(
                "version {} inconnue dans {}: journal conservé",
                snapshot.version,
                path.display()
            )),
            Ok(_) => Err(format!("{} invalide: journal conservé", path.display())),
            Err(e) => Err(format!(
                "{} corrompu ({e}): journal conservé",
                path.display()
            )),
        }
    }

    /// Vrai pour un journal capturé par `from_details` ou réduit aux échecs.
    ///
    /// Un JSON syntaxiquement valide peut encore être inutilisable: une
    /// automaticité absente ou une métrique manuelle manquante ne permet pas
    /// de restaurer l'originale. Le refuser évite de le faire passer pour un
    /// journal valide.
    fn is_valid(&self) -> bool {
        Self::validate_links(&self.links).is_ok()
    }

    /// Variante de test, limitée au chemin injecté.
    #[cfg(test)]
    pub fn load_from(path: &Path) -> Option<Self> {
        Self::load_tolerant_from(path)
    }

    /// Journal réduit aux interfaces non restaurées: échecs et cartes
    /// absentes. Une carte absente peut revenir (USB rebranché); sa valeur
    /// d'origine doit rester disponible pour une tentative ultérieure.
    fn retain_unrestored(&self, failed: &[u32], unavailable: &[u32]) -> Self {
        Self {
            version: self.version,
            links: self
                .links
                .iter()
                .filter(|link| {
                    failed.contains(&link.interface_index)
                        || unavailable.contains(&link.interface_index)
                })
                .cloned()
                .collect(),
        }
    }
}

fn same_card(index: u32, context: &str) -> String {
    format!("Même carte sélectionnée deux fois (if {index}): {context}")
}

/// Règle unique de la paire: deux index identiques ne désignent pas deux
/// cartes. Le suffixe conserve le contexte de l'appelant.
fn validate_pair(indexes: [u32; 2], context: &str) -> Result<(), String> {
    if indexes[0] != indexes[1] {
        return Ok(());
    }
    Err(same_card(indexes[0], context))
}

/// Crée le journal si nécessaire, sans jamais écraser des valeurs d'origine
/// déjà capturées. Un journal qui ne couvre pas la paire est refusé: appliquer
/// une autre paire perdrait les originales de la première.
pub(crate) fn ensure_snapshot_from(
    details: &[AdapterDetails],
    indexes: [u32; 2],
) -> Result<RoutingSnapshot, String> {
    ensure_snapshot_at(&RoutingSnapshot::path(), details, indexes)
}

/// Variante injectable du journal, testée sans toucher au fichier réel.
fn ensure_snapshot_at(
    path: &Path,
    details: &[AdapterDetails],
    indexes: [u32; 2],
) -> Result<RoutingSnapshot, String> {
    validate_pair(indexes, "journal refusé")?;

    let existing = RoutingSnapshot::load_checked_from(path)
        .map_err(|e| format!("journal existant inutilisable: {e}"))?;

    if let Some(existing) = existing {
        if existing.covers(indexes) {
            return Ok(existing);
        }

        // Écraser le journal perdrait les originales de la paire déjà
        // appliquée: l'utilisateur doit d'abord la désactiver.
        let names = existing
            .links
            .iter()
            .map(|link| link.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Une configuration est déjà appliquée ({names}). \
             Désactivez-la ou redémarrez avant d'en appliquer une autre."
        ));
    }

    let snapshot = RoutingSnapshot::from_details(details, indexes)?;
    snapshot.save_to(path)?;
    logger::log_file(&format!(
        "Routing: métriques d'origine sauvegardées ({} / {})",
        snapshot.links[0].name, snapshot.links[1].name
    ));
    Ok(snapshot)
}

/// Validation de la paire avant l'écriture du journal: elle est appelée par le
/// core configure, entre la lecture des détails et la sauvegarde. La validité
/// complète des métriques reste dans `ensure_snapshot_from`, après la relève
/// d'un journal existant, pour conserver le cas où ce journal couvre déjà la
/// paire même si une lecture temporaire est incomplète.
pub(crate) fn validate_pair_for_command(indexes: [u32; 2]) -> Result<(), String> {
    validate_pair(indexes, "journal refusé")
}

/// Core de configure: préflight, lecture des détails, validation, journal et
/// application réseau s'exécutent dans la même tâche offloadée. Aucun await
/// annulable ne sépare l'écriture de l'application, ce qui reproduit l'ancien
/// bloc unique et empêche une annulation de laisser un journal sans application.
pub(crate) async fn configure_load_balancing_core<P, D, V, W, A, O, OF>(
    preflight: P,
    read_details: D,
    validate: V,
    write: W,
    apply: A,
    offload: O,
) -> Result<(), String>
where
    P: FnOnce() -> Result<(), String> + Send + 'static,
    D: FnOnce() -> Result<Vec<AdapterDetails>, String> + Send + 'static,
    V: FnOnce(&[AdapterDetails]) -> Result<(), String> + Send + 'static,
    W: FnOnce(&[AdapterDetails]) -> Result<(), String> + Send + 'static,
    A: FnOnce() -> Result<(), String> + Send + 'static,
    O: FnOnce(Box<dyn FnOnce() -> Result<(), String> + Send>) -> OF,
    OF: Future<Output = Result<(), String>>,
{
    crate::mark_core_call();
    let task: Box<dyn FnOnce() -> Result<(), String> + Send> = Box::new(move || {
        preflight()?;
        let details = read_details()?;
        validate(&details)?;
        write(&details)?;
        apply()
    });
    offload(task).await
}

/// Résultat validé de l'activation, construit par le core avant d'écrire le
/// journal. Le wrapper s'en sert pour l'état du monitor et la persistance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnableDetails {
    pub(crate) probe_target: String,
    pub(crate) primary_gateway: String,
    pub(crate) primary_ip: String,
}

/// Core d'activation: préflight (élévation et résolution de la cible) avant le
/// verrou, puis lecture des détails, validation et journal dans une tâche
/// bloquante, enfin application. Le verrou est rendu à l'appelant pour couvrir
/// aussi la publication de l'état. Une erreur de préflight n'attend pas le
/// verrou; une erreur de journal sort avant `apply`.
pub(crate) async fn enable_auto_failover_core<P, PF, L, LG, G, D, V, W, A, Fut, O, OF>(
    preflight: P,
    lock: L,
    read_details: D,
    validate: V,
    write: W,
    apply: A,
    offload: O,
) -> Result<(EnableDetails, G), String>
where
    P: FnOnce() -> PF,
    PF: Future<Output = Result<String, String>>,
    L: FnOnce() -> LG,
    LG: Future<Output = G>,
    D: FnOnce() -> Result<Vec<AdapterDetails>, String> + Send + 'static,
    V: FnOnce(&[AdapterDetails]) -> Result<EnableDetails, String> + Send + 'static,
    W: FnOnce(&[AdapterDetails]) -> Result<(), String> + Send + 'static,
    A: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), String>>,
    O: FnOnce(Box<dyn FnOnce() -> Result<EnableDetails, String> + Send>) -> OF,
    OF: Future<Output = Result<EnableDetails, String>>,
{
    let probe_target = preflight().await?;
    crate::mark_core_call();
    let guard = lock().await;
    let task: Box<dyn FnOnce() -> Result<EnableDetails, String> + Send> = Box::new(move || {
        let details = read_details()?;
        let mut outcome = validate(&details)?;
        write(&details)?;
        outcome.probe_target = probe_target;
        Ok(outcome)
    });
    let outcome = offload(task).await?;
    apply().await?;
    Ok((outcome, guard))
}

/// Détail d'une interface dont la restauration a échoué.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailedLink {
    pub(crate) interface_index: u32,
    pub(crate) name: String,
    pub(crate) error: String,
}

/// Bilan d'une restauration, journalisé par l'appelant.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RestoreReport {
    pub(crate) restored: usize,
    /// Cartes absentes: entrée conservée pour retenter au retour de la carte.
    pub(crate) unavailable: Vec<String>,
    /// Index des cartes absentes, nécessaire pour réduire le journal.
    unavailable_indexes: Vec<u32>,
    /// Cartes présentes mais écriture refusée: entrée conservée pour retenter.
    pub(crate) failed: Vec<FailedLink>,
}

impl RestoreReport {
    /// Le journal ne peut être supprimé que si aucune entrée ne reste à
    /// restaurer, y compris une carte momentanément absente.
    pub(crate) fn is_complete(&self) -> bool {
        self.failed.is_empty() && self.unavailable.is_empty()
    }
}

/// Journal lu strictement et prêt à restaurer. Séparer la lecture de la
/// restauration permet à disable de publier `enabled=false` avant l'I/O réseau,
/// tout en gardant l'échec de lecture avant toute mutation d'état.
#[derive(Debug)]
pub(crate) struct PreparedRestore {
    snapshot: RoutingSnapshot,
}

impl PreparedRestore {
    pub(crate) fn restore(self) -> RestoreReport {
        restore(&self.snapshot)
    }
}

/// Unique lecture stricte utilisée par disable/quit. Un journal inutilisable
/// renvoie une erreur, jamais `None`: il ne peut pas déclencher le repli
/// nominal.
pub(crate) fn prepare_restore() -> Result<Option<PreparedRestore>, String> {
    prepare_restore_at(&RoutingSnapshot::path())
}

fn prepare_restore_at(path: &Path) -> Result<Option<PreparedRestore>, String> {
    Ok(RoutingSnapshot::load_checked_from(path)?.map(|snapshot| PreparedRestore { snapshot }))
}

/// Restaure les valeurs du journal, puis ne conserve que les entrées non
/// restaurées: échecs et cartes absentes, qui pourront être retentées.
pub(crate) fn restore(snapshot: &RoutingSnapshot) -> RestoreReport {
    restore_with_at(&RoutingSnapshot::path(), snapshot, |link| {
        network::restore_interface_metric(
            link.interface_index,
            &link.name,
            link.metric,
            link.automatic,
        )
    })
}

/// Variante injectable: le chemin et l'écriture par interface sont testés
/// sans toucher à la vraie table de routage.
fn restore_with_at<F>(path: &Path, snapshot: &RoutingSnapshot, mut restore_link: F) -> RestoreReport
where
    F: FnMut(&LinkSnapshot) -> Result<(), network::RestoreMetricError>,
{
    let mut report = RestoreReport::default();

    for link in &snapshot.links {
        match restore_link(link) {
            Ok(()) => report.restored += 1,
            Err(network::RestoreMetricError::Missing) => {
                report.unavailable.push(link.name.clone());
                report.unavailable_indexes.push(link.interface_index);
            }
            Err(network::RestoreMetricError::Failed(error)) => {
                report.failed.push(FailedLink {
                    interface_index: link.interface_index,
                    name: link.name.clone(),
                    error,
                });
            }
        }
    }

    if report.is_complete() {
        if let Err(e) = std::fs::remove_file(path) {
            logger::log_file(&format!(
                "WARN routing: journal restauré non supprimé ({}): {e}",
                path.display()
            ));
        }
    } else {
        // Ne garder que les entrées non restaurées (échecs et cartes
        // absentes): une carte peut revenir, et une entrée restaurée ne doit
        // pas être rejouée.
        let failed: Vec<u32> = report
            .failed
            .iter()
            .map(|link| link.interface_index)
            .collect();
        let remaining = snapshot.retain_unrestored(&failed, &report.unavailable_indexes);
        if let Err(e) = remaining.save_to(path) {
            logger::log_file(&format!(
                "ERROR routing: journal des entrées non restaurées non sauvegardé: {e}"
            ));
        }
    }

    logger::log_file(&format!(
        "Routing: restauration {} OK, {} carte(s) absente(s), {} échec(s)",
        report.restored,
        report.unavailable.len(),
        report.failed.len()
    ));

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn detail(
        name: &str,
        index: u32,
        metric: Option<u32>,
        automatic: Option<bool>,
    ) -> AdapterDetails {
        AdapterDetails {
            name: name.to_string(),
            interface_index: index,
            status: "Up".to_string(),
            description: "desc".to_string(),
            mac_address: "N/A".to_string(),
            speed: "N/A".to_string(),
            ip_address: "192.168.1.10".to_string(),
            subnet_mask: Some("255.255.255.0".to_string()),
            default_gateway: "192.168.1.1".to_string(),
            dns_servers: "N/A".to_string(),
            dhcp_enabled: Some(true),
            routing_metric: metric,
            automatic_metric: automatic,
            details_known: true,
        }
    }

    fn pair_details() -> Vec<AdapterDetails> {
        vec![
            detail("Wi-Fi", 7, Some(25), Some(false)),
            detail("Ethernet", 12, Some(35), Some(true)),
        ]
    }

    fn write_journal(
        path: PathBuf,
        details: Vec<AdapterDetails>,
        indexes: [u32; 2],
    ) -> Result<(), String> {
        ensure_snapshot_at(&path, &details, indexes).map(|_| ())
    }

    fn journal_writer(
        path: PathBuf,
        details: Vec<AdapterDetails>,
        indexes: [u32; 2],
    ) -> impl FnOnce(&[AdapterDetails]) -> Result<(), String> + Send + 'static {
        move |_| write_journal(path, details, indexes)
    }

    fn configure_core<W, A>(details: Vec<AdapterDetails>, write: W, apply: A) -> Result<(), String>
    where
        W: FnOnce(&[AdapterDetails]) -> Result<(), String> + Send + 'static,
        A: FnOnce() -> Result<(), String> + Send + 'static,
    {
        tauri::async_runtime::block_on(configure_load_balancing_core(
            || Ok(()),
            move || Ok(details),
            |_| Ok(()),
            write,
            apply,
            crate::blocking,
        ))
    }

    async fn run_enable_core<W, A, Fut>(write: W, apply: A) -> Result<(), String>
    where
        W: FnOnce(&[AdapterDetails]) -> Result<(), String> + Send + 'static,
        A: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        enable_auto_failover_core(
            || async { Ok("1.1.1.1".to_string()) },
            || async {},
            || Ok(pair_details()),
            |_| {
                Ok(EnableDetails {
                    probe_target: String::new(),
                    primary_gateway: "192.168.1.1".to_string(),
                    primary_ip: "192.168.1.10".to_string(),
                })
            },
            write,
            apply,
            crate::blocking,
        )
        .await
        .map(|(outcome, ())| outcome.probe_target)
        .map(|_| ())
    }

    fn pair() -> RoutingSnapshot {
        RoutingSnapshot {
            version: SNAPSHOT_VERSION,
            links: vec![
                LinkSnapshot {
                    interface_index: 7,
                    name: "Wi-Fi".to_string(),
                    metric: Some(25),
                    automatic: Some(false),
                },
                LinkSnapshot {
                    interface_index: 12,
                    name: "Ethernet".to_string(),
                    metric: Some(35),
                    automatic: Some(true),
                },
            ],
        }
    }

    #[test]
    fn snapshot_capture_les_deux_metriques() {
        let details = pair_details();

        let snapshot = RoutingSnapshot::from_details(&details, [7, 12]).unwrap();

        assert_eq!(snapshot.version, SNAPSHOT_VERSION);
        assert_eq!(snapshot.links, pair().links);
    }

    #[test]
    fn snapshot_refuse_une_carte_absente() {
        let details = vec![detail("Wi-Fi", 7, Some(25), Some(false))];

        let err = RoutingSnapshot::from_details(&details, [7, 12]).unwrap_err();

        assert!(
            err.contains("12"),
            "la carte manquante doit être nommée: {err}"
        );
    }

    #[test]
    fn snapshot_refuse_la_meme_carte_deux_fois() {
        let details = vec![detail("Wi-Fi", 7, Some(25), Some(false))];

        let err = RoutingSnapshot::from_details(&details, [7, 7]).unwrap_err();

        assert!(err.contains("Même carte"), "{err}");
    }

    #[test]
    fn metriques_illisibles_refusees() {
        let details = vec![
            detail("Wi-Fi", 7, None, None),
            detail("Ethernet", 12, Some(35), Some(true)),
        ];

        let err = RoutingSnapshot::from_details(&details, [7, 12]).unwrap_err();

        assert!(
            err.contains("Wi-Fi"),
            "la carte illisible doit être nommée: {err}"
        );
    }

    #[test]
    fn automatique_inconnu_refuse_avant_le_journal() {
        let details = vec![
            detail("Wi-Fi", 7, Some(25), None),
            detail("Ethernet", 12, Some(35), Some(true)),
        ];

        let err = RoutingSnapshot::from_details(&details, [7, 12]).unwrap_err();

        assert!(err.contains("AutomaticMetric"), "{err}");
    }

    #[test]
    fn metrique_manuelle_inconnue_refusee() {
        let details = vec![
            detail("Wi-Fi", 7, None, Some(false)),
            detail("Ethernet", 12, Some(35), Some(true)),
        ];

        let err = RoutingSnapshot::from_details(&details, [7, 12]).unwrap_err();

        assert!(err.contains("Métrique manuelle"), "{err}");
    }

    #[test]
    fn automatique_actif_sans_metrique_reste_restaurable() {
        let details = vec![
            detail("Wi-Fi", 7, None, Some(true)),
            detail("Ethernet", 12, Some(35), Some(false)),
        ];

        let snapshot = RoutingSnapshot::from_details(&details, [7, 12]).unwrap();

        assert_eq!(snapshot.links[0].metric, None);
        assert_eq!(snapshot.links[0].automatic, Some(true));
    }

    #[test]
    fn snapshot_couvre_la_paire_appliquee() {
        let snapshot = pair();

        assert!(snapshot.covers([7, 12]));
        assert!(snapshot.covers([12, 7]));
        assert!(!snapshot.covers([7, 13]));
        assert!(!snapshot.covers([8, 12]));
        assert!(!snapshot.covers([7, 7]));
    }

    #[test]
    fn seules_les_cartes_non_restaurees_restent_dans_le_journal() {
        let failed = pair().retain_unrestored(&[12], &[]);
        assert_eq!(failed.links.len(), 1);
        assert_eq!(failed.links[0].interface_index, 12);
        assert_eq!(failed.version, SNAPSHOT_VERSION);

        let missing = pair().retain_unrestored(&[], &[7]);
        assert_eq!(missing.links.len(), 1);
        assert_eq!(missing.links[0].interface_index, 7);
    }

    fn cleanup_dir(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn cleanup(path: &Path) {
        cleanup_dir(path.parent().unwrap());
    }

    fn temp_pair_path(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dualink-routing-{tag}-{}", std::process::id()));
        cleanup_dir(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("routing.json")
    }

    #[test]
    fn snapshot_existant_couvrant_n_est_pas_ecrase() {
        let path = temp_pair_path("keep");
        let existing = pair();
        existing.save_to(&path).unwrap();
        let details = vec![
            detail("Wi-Fi", 7, Some(10), Some(true)),
            detail("Ethernet", 12, Some(100), Some(true)),
        ];

        let kept = ensure_snapshot_at(&path, &details, [7, 12]).unwrap();

        assert_eq!(kept, existing);
        assert_eq!(RoutingSnapshot::load_from(&path).unwrap(), existing);
        cleanup(&path);
    }

    #[test]
    fn snapshot_existant_autre_paire_est_refuse() {
        let path = temp_pair_path("refuse");
        let existing = pair();
        existing.save_to(&path).unwrap();
        let details = vec![
            detail("Wi-Fi", 7, Some(10), Some(true)),
            detail("Ethernet", 12, Some(100), Some(true)),
            detail("USB", 13, Some(50), Some(true)),
        ];

        let err = ensure_snapshot_at(&path, &details, [7, 13]).unwrap_err();

        assert!(err.contains("déjà appliquée"), "{err}");
        assert_eq!(RoutingSnapshot::load_from(&path).unwrap(), existing);
        cleanup(&path);
    }

    #[test]
    fn snapshot_absent_est_cree_puis_relu() {
        let path = temp_pair_path("create");
        let details = pair_details();

        let created = ensure_snapshot_at(&path, &details, [7, 12]).unwrap();

        assert!(path.exists());
        assert_eq!(RoutingSnapshot::load_from(&path).unwrap(), created);
        assert_eq!(created.links.len(), 2);
        cleanup(&path);
    }

    #[test]
    fn restauration_conserve_une_carte_absente_pour_retenter() {
        let path = temp_pair_path("restore-missing");
        pair().save_to(&path).unwrap();

        let report = restore_with_at(&path, &pair(), |link| {
            if link.interface_index == 12 {
                Err(network::RestoreMetricError::Missing)
            } else {
                Ok(())
            }
        });

        assert_eq!(report.restored, 1);
        assert_eq!(report.unavailable, vec!["Ethernet".to_string()]);
        assert!(!report.is_complete());
        assert!(path.exists());

        let remaining = RoutingSnapshot::load_from(&path).unwrap();
        assert_eq!(remaining.links.len(), 1);
        assert_eq!(remaining.links[0].interface_index, 12);
        cleanup(&path);
    }

    #[test]
    fn carte_reapparue_est_restauree_au_lancement_suivant() {
        let path = temp_pair_path("restore-reappeared");
        pair().save_to(&path).unwrap();

        let first = restore_with_at(&path, &pair(), |link| {
            if link.interface_index == 12 {
                Err(network::RestoreMetricError::Missing)
            } else {
                Ok(())
            }
        });
        assert!(!first.is_complete());

        let remaining = RoutingSnapshot::load_from(&path).unwrap();
        let second = restore_with_at(&path, &remaining, |_| Ok(()));

        assert_eq!(second.restored, 1);
        assert!(second.is_complete());
        assert!(!path.exists());
        cleanup(&path);
    }

    #[test]
    fn restauration_conserve_les_echecs_et_le_journal() {
        let path = temp_pair_path("restore-failed");
        pair().save_to(&path).unwrap();

        let report = restore_with_at(&path, &pair(), |link| {
            if link.interface_index == 12 {
                Err(network::RestoreMetricError::Failed(
                    "accès refusé".to_string(),
                ))
            } else {
                Ok(())
            }
        });

        assert_eq!(report.restored, 1);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].interface_index, 12);
        assert!(!report.is_complete());

        let remaining = RoutingSnapshot::load_from(&path).unwrap();
        assert_eq!(remaining.links.len(), 1);
        assert_eq!(remaining.links[0].interface_index, 12);
        cleanup(&path);
    }

    #[test]
    fn restauration_complete_supprime_le_journal() {
        let path = temp_pair_path("restore-ok");
        pair().save_to(&path).unwrap();

        let report = restore_with_at(&path, &pair(), |_| Ok(()));

        assert_eq!(report.restored, 2);
        assert!(report.is_complete());
        assert!(!path.exists());
        cleanup(&path);
    }

    #[test]
    fn serialisation_relit_les_originaux() {
        let snapshot = pair();

        let json = serde_json::to_string(&snapshot).unwrap();
        let relu: RoutingSnapshot = serde_json::from_str(&json).unwrap();

        assert_eq!(relu, snapshot);
    }

    #[test]
    fn fichier_absent_retourne_none() {
        let dir =
            std::env::temp_dir().join(format!("dualink-routing-absent-{}", std::process::id()));
        cleanup_dir(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(RoutingSnapshot::load_from(&dir.join("routing.json")).is_none());

        cleanup_dir(&dir);
    }

    #[test]
    fn sauvegarde_atomique_et_relit() {
        let dir = std::env::temp_dir().join(format!("dualink-routing-save-{}", std::process::id()));
        cleanup_dir(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("routing.json");

        pair().save_to(&path).unwrap();

        assert_eq!(RoutingSnapshot::load_from(&path), Some(pair()));
        assert!(!dir.join("routing.json.tmp").exists());

        cleanup_dir(&dir);
    }

    #[test]
    fn fichier_corrompu_est_conserve_et_refuse() {
        let path = temp_pair_path("corrupt");
        std::fs::write(&path, "{pas du json").unwrap();
        let details = pair_details();
        let applied = Arc::new(AtomicBool::new(false));

        assert!(RoutingSnapshot::load_from(&path).is_none());
        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 12]),
            {
                let applied = Arc::clone(&applied);
                move || async move {
                    applied.store(true, Ordering::SeqCst);
                    Ok::<(), String>(())
                }
            },
        ));

        assert!(result.unwrap_err().contains("inutilisable"));
        assert!(!applied.load(Ordering::SeqCst));
        assert!(path.exists());

        cleanup(&path);
    }

    #[test]
    fn journal_invalide_est_conserve_et_bloque_l_application() {
        let path = temp_pair_path("invalid");
        std::fs::write(
            &path,
            r#"{"version":1,"links":[{"interface_index":7,"name":"Wi-Fi","automatic":null}]}"#,
        )
        .unwrap();
        let details = pair_details();
        let applied = Arc::new(AtomicBool::new(false));

        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 12]),
            {
                let applied = Arc::clone(&applied);
                move || async move {
                    applied.store(true, Ordering::SeqCst);
                    Ok::<(), String>(())
                }
            },
        ));

        assert!(result.unwrap_err().contains("inutilisable"));
        assert!(!applied.load(Ordering::SeqCst));
        assert!(path.exists());

        cleanup(&path);
    }

    #[test]
    fn configure_ecrit_le_journal_avant_l_application() {
        let path = temp_pair_path("write-ahead");
        let check_path = path.clone();

        let result = configure_core(
            pair_details(),
            journal_writer(path.clone(), pair_details(), [7, 12]),
            move || {
                let written = RoutingSnapshot::load_from(&check_path)
                    .expect("le journal doit exister avant l'application");
                assert!(written.covers([7, 12]));
                Ok::<(), String>(())
            },
        );

        assert_eq!(result, Ok(()));
        assert!(path.exists());
        cleanup(&path);
    }

    #[test]
    fn configure_erreur_journal_bloque_l_application() {
        let applied = Arc::new(AtomicBool::new(false));
        let check_applied = Arc::clone(&applied);

        let result = configure_core(
            pair_details(),
            |_| Err("journal refusé".to_string()),
            move || {
                check_applied.store(true, Ordering::SeqCst);
                Ok::<(), String>(())
            },
        );

        assert_eq!(result.unwrap_err(), "journal refusé");
        assert!(!applied.load(Ordering::SeqCst));
    }

    #[test]
    fn configure_preflight_refuse_sans_lire_les_details() {
        let read = Arc::new(AtomicBool::new(false));
        let check_read = Arc::clone(&read);

        let result = tauri::async_runtime::block_on(configure_load_balancing_core(
            || Err("élévation refusée".to_string()),
            move || {
                check_read.store(true, Ordering::SeqCst);
                Ok(pair_details())
            },
            |_| Ok(()),
            |_| Ok(()),
            || Ok(()),
            crate::blocking,
        ));

        assert_eq!(result.unwrap_err(), "élévation refusée");
        assert!(!read.load(Ordering::SeqCst));
    }

    #[test]
    fn configure_lecture_refusee_bloque_journal_et_application() {
        let write = Arc::new(AtomicBool::new(false));
        let apply = Arc::new(AtomicBool::new(false));
        let check_write = Arc::clone(&write);
        let check_apply = Arc::clone(&apply);

        let result = tauri::async_runtime::block_on(configure_load_balancing_core(
            || Ok(()),
            || Err("lecture refusée".to_string()),
            |_| Ok(()),
            move |_| {
                check_write.store(true, Ordering::SeqCst);
                Ok(())
            },
            move || {
                check_apply.store(true, Ordering::SeqCst);
                Ok(())
            },
            crate::blocking,
        ));

        assert_eq!(result.unwrap_err(), "lecture refusée");
        assert!(!write.load(Ordering::SeqCst));
        assert!(!apply.load(Ordering::SeqCst));
    }

    #[test]
    fn configure_validation_refusee_bloque_journal_et_application() {
        let write = Arc::new(AtomicBool::new(false));
        let apply = Arc::new(AtomicBool::new(false));
        let check_write = Arc::clone(&write);
        let check_apply = Arc::clone(&apply);

        let result = tauri::async_runtime::block_on(configure_load_balancing_core(
            || Ok(()),
            || Ok(pair_details()),
            |_| Err("validation refusée".to_string()),
            move |_| {
                check_write.store(true, Ordering::SeqCst);
                Ok(())
            },
            move || {
                check_apply.store(true, Ordering::SeqCst);
                Ok(())
            },
            crate::blocking,
        ));

        assert_eq!(result.unwrap_err(), "validation refusée");
        assert!(!write.load(Ordering::SeqCst));
        assert!(!apply.load(Ordering::SeqCst));
    }

    #[test]
    fn configure_reutilise_un_journal_existant_meme_details_incomplets() {
        let path = temp_pair_path("configure-existing-journal");
        pair().save_to(&path).unwrap();
        let details = vec![
            detail("Wi-Fi", 7, None, None),
            detail("Ethernet", 12, None, None),
        ];

        let result = tauri::async_runtime::block_on(configure_load_balancing_core(
            || Ok(()),
            move || Ok(details),
            |_| validate_pair_for_command([7, 12]),
            {
                let path = path.clone();
                move |details| ensure_snapshot_at(&path, details, [7, 12]).map(|_| ())
            },
            || Ok(()),
            crate::blocking,
        ));

        assert_eq!(result, Ok(()));
        assert_eq!(RoutingSnapshot::load_from(&path), Some(pair()));
        cleanup(&path);
    }

    #[test]
    fn configure_applique_dans_la_meme_tache_offloadee() {
        let path = temp_pair_path("configure-same-task-blocking");
        let details = pair_details();
        let writer = Arc::new(Mutex::new(None));
        let ready = Arc::new(AtomicBool::new(false));

        let write_path = path.clone();
        let write_writer = Arc::clone(&writer);
        let write_ready = Arc::clone(&ready);
        let check_writer = Arc::clone(&writer);
        let check_ready = Arc::clone(&ready);

        let result = tauri::async_runtime::block_on(configure_load_balancing_core(
            || Ok(()),
            move || Ok(details),
            |_| Ok(()),
            move |details| {
                *write_writer.lock().unwrap() = Some(std::thread::current().id());
                let result = ensure_snapshot_at(&write_path, details, [7, 12]).map(|_| ());
                write_ready.store(true, Ordering::SeqCst);
                result
            },
            move || {
                assert!(
                    check_ready.load(Ordering::SeqCst),
                    "le journal doit être écrit avant l'application"
                );
                let writer = check_writer.lock().unwrap().expect("thread écrivain");
                assert_eq!(
                    writer,
                    std::thread::current().id(),
                    "l'application doit rester dans la tâche bloquante du journal"
                );
                Ok::<(), String>(())
            },
            crate::blocking,
        ));

        assert_eq!(result, Ok(()));
        cleanup(&path);
    }

    #[test]
    fn configure_core_possede_lecture_et_validation() {
        let read = Arc::new(AtomicBool::new(false));
        let validated = Arc::new(AtomicBool::new(false));
        let applied = Arc::new(AtomicBool::new(false));
        let check_read = Arc::clone(&read);
        let write_read = Arc::clone(&read);
        let write_validated_set = Arc::clone(&validated);
        let write_validated_check = Arc::clone(&validated);
        let apply_validated = Arc::clone(&validated);
        let apply_flag = Arc::clone(&applied);

        let result = tauri::async_runtime::block_on(configure_load_balancing_core(
            || Ok(()),
            move || {
                check_read.store(true, Ordering::SeqCst);
                Ok(pair_details())
            },
            move |details| {
                assert!(
                    write_read.load(Ordering::SeqCst),
                    "le cœur doit lire les détails avant de valider"
                );
                assert_eq!(details.len(), 2);
                write_validated_set.store(true, Ordering::SeqCst);
                Ok(())
            },
            move |details| {
                assert!(
                    write_validated_check.load(Ordering::SeqCst),
                    "le cœur doit valider avant d'écrire le journal"
                );
                assert_eq!(details.len(), 2);
                Ok(())
            },
            move || {
                assert!(
                    apply_validated.load(Ordering::SeqCst),
                    "le cœur doit valider avant d'appliquer"
                );
                apply_flag.store(true, Ordering::SeqCst);
                Ok(())
            },
            crate::blocking,
        ));

        assert_eq!(result, Ok(()));
        assert!(read.load(Ordering::SeqCst));
        assert!(validated.load(Ordering::SeqCst));
        assert!(applied.load(Ordering::SeqCst));
    }

    #[test]
    fn configure_application_echouee_conserve_le_journal() {
        let path = temp_pair_path("configure-apply-fail");

        let result = configure_core(
            pair_details(),
            journal_writer(path.clone(), pair_details(), [7, 12]),
            || Err("application refusée".to_string()),
        );

        assert_eq!(result.unwrap_err(), "application refusée");
        let written = RoutingSnapshot::load_from(&path).expect("journal conservé après échec");
        assert_eq!(written.links, pair().links);
        cleanup(&path);
    }

    #[test]
    fn activation_core_possede_preflight_lecture_et_validation() {
        let preflight = Arc::new(AtomicBool::new(false));
        let read = Arc::new(AtomicBool::new(false));
        let validated = Arc::new(AtomicBool::new(false));
        let applied = Arc::new(AtomicBool::new(false));
        let check_preflight = Arc::clone(&preflight);
        let lock_preflight = Arc::clone(&preflight);
        let check_read = Arc::clone(&read);
        let validate_preflight = Arc::clone(&preflight);
        let validate_read = Arc::clone(&read);
        let validate_flag = Arc::clone(&validated);
        let write_validated = Arc::clone(&validated);
        let apply_validated = Arc::clone(&validated);
        let apply_flag = Arc::clone(&applied);

        let (outcome, ()) = tauri::async_runtime::block_on(enable_auto_failover_core(
            move || async move {
                check_preflight.store(true, Ordering::SeqCst);
                Ok("1.1.1.1".to_string())
            },
            move || async move {
                assert!(
                    lock_preflight.load(Ordering::SeqCst),
                    "le préflight doit précéder la prise du verrou"
                );
            },
            move || {
                check_read.store(true, Ordering::SeqCst);
                Ok(pair_details())
            },
            move |details| {
                assert!(
                    validate_preflight.load(Ordering::SeqCst),
                    "le cœur doit faire le préflight avant de valider"
                );
                assert!(
                    validate_read.load(Ordering::SeqCst),
                    "le cœur doit lire les détails avant de valider"
                );
                assert_eq!(details.len(), 2);
                validate_flag.store(true, Ordering::SeqCst);
                Ok(EnableDetails {
                    probe_target: String::new(),
                    primary_gateway: "192.168.1.1".to_string(),
                    primary_ip: "192.168.1.10".to_string(),
                })
            },
            move |details| {
                assert!(
                    write_validated.load(Ordering::SeqCst),
                    "le cœur doit valider avant d'écrire le journal"
                );
                assert_eq!(details.len(), 2);
                Ok(())
            },
            move || async move {
                assert!(
                    apply_validated.load(Ordering::SeqCst),
                    "le cœur doit valider avant d'appliquer"
                );
                apply_flag.store(true, Ordering::SeqCst);
                Ok(())
            },
            crate::blocking,
        ))
        .expect("activation");

        assert_eq!(outcome.probe_target, "1.1.1.1");
        assert!(preflight.load(Ordering::SeqCst));
        assert!(read.load(Ordering::SeqCst));
        assert!(validated.load(Ordering::SeqCst));
        assert!(applied.load(Ordering::SeqCst));
    }

    #[test]
    fn activation_preflight_refuse_sans_lire_ni_verrouiller() {
        let read = Arc::new(AtomicBool::new(false));
        let locked = Arc::new(AtomicBool::new(false));
        let write = Arc::new(AtomicBool::new(false));
        let apply = Arc::new(AtomicBool::new(false));
        let check_read = Arc::clone(&read);
        let check_locked = Arc::clone(&locked);
        let check_write = Arc::clone(&write);
        let check_apply = Arc::clone(&apply);

        let result = tauri::async_runtime::block_on(enable_auto_failover_core(
            || async { Err("préflight refusé".to_string()) },
            move || async move {
                check_locked.store(true, Ordering::SeqCst);
            },
            move || {
                check_read.store(true, Ordering::SeqCst);
                Ok(pair_details())
            },
            |_| {
                Ok(EnableDetails {
                    probe_target: String::new(),
                    primary_gateway: "192.168.1.1".to_string(),
                    primary_ip: "192.168.1.10".to_string(),
                })
            },
            move |_| {
                check_write.store(true, Ordering::SeqCst);
                Ok(())
            },
            move || async move {
                check_apply.store(true, Ordering::SeqCst);
                Ok(())
            },
            crate::blocking,
        ));

        assert_eq!(result.unwrap_err(), "préflight refusé");
        assert!(!read.load(Ordering::SeqCst));
        assert!(!locked.load(Ordering::SeqCst));
        assert!(!write.load(Ordering::SeqCst));
        assert!(!apply.load(Ordering::SeqCst));
    }

    #[test]
    fn activation_lecture_refusee_bloque_journal_et_application() {
        let locked = Arc::new(AtomicBool::new(false));
        let write = Arc::new(AtomicBool::new(false));
        let apply = Arc::new(AtomicBool::new(false));
        let check_locked = Arc::clone(&locked);
        let check_write = Arc::clone(&write);
        let check_apply = Arc::clone(&apply);

        let result = tauri::async_runtime::block_on(enable_auto_failover_core(
            || async { Ok("1.1.1.1".to_string()) },
            move || async move {
                check_locked.store(true, Ordering::SeqCst);
            },
            || Err("lecture refusée".to_string()),
            |_| {
                Ok(EnableDetails {
                    probe_target: String::new(),
                    primary_gateway: "192.168.1.1".to_string(),
                    primary_ip: "192.168.1.10".to_string(),
                })
            },
            move |_| {
                check_write.store(true, Ordering::SeqCst);
                Ok(())
            },
            move || async move {
                check_apply.store(true, Ordering::SeqCst);
                Ok(())
            },
            crate::blocking,
        ));

        assert_eq!(result.unwrap_err(), "lecture refusée");
        assert!(locked.load(Ordering::SeqCst));
        assert!(!write.load(Ordering::SeqCst));
        assert!(!apply.load(Ordering::SeqCst));
    }

    #[test]
    fn activation_validation_refusee_bloque_journal_et_application() {
        let write = Arc::new(AtomicBool::new(false));
        let apply = Arc::new(AtomicBool::new(false));
        let check_write = Arc::clone(&write);
        let check_apply = Arc::clone(&apply);

        let result = tauri::async_runtime::block_on(enable_auto_failover_core(
            || async { Ok("1.1.1.1".to_string()) },
            || async {},
            || Ok(pair_details()),
            |_| Err("passerelle absente".to_string()),
            move |_| {
                check_write.store(true, Ordering::SeqCst);
                Ok(())
            },
            move || async move {
                check_apply.store(true, Ordering::SeqCst);
                Ok(())
            },
            crate::blocking,
        ));

        assert_eq!(result.unwrap_err(), "passerelle absente");
        assert!(!write.load(Ordering::SeqCst));
        assert!(!apply.load(Ordering::SeqCst));
    }

    #[test]
    fn activation_offloade_avec_le_blocking_de_la_commande() {
        let path = temp_pair_path("enable-real-blocking");
        let details = pair_details();
        let main = std::thread::current().id();
        let writer = Arc::new(Mutex::new(None));
        let ready = Arc::new(AtomicBool::new(false));

        let write_path = path.clone();
        let write_writer = Arc::clone(&writer);
        let write_ready = Arc::clone(&ready);
        let check_writer = Arc::clone(&writer);
        let check_ready = Arc::clone(&ready);

        let read_details = details.clone();
        let (result, ()) = tauri::async_runtime::block_on(enable_auto_failover_core(
            || async { Ok("1.1.1.1".to_string()) },
            || async {},
            move || Ok(read_details),
            |_| {
                Ok(EnableDetails {
                    probe_target: String::new(),
                    primary_gateway: "192.168.1.1".to_string(),
                    primary_ip: "192.168.1.10".to_string(),
                })
            },
            move |details| {
                *write_writer.lock().unwrap() = Some(std::thread::current().id());
                let result = ensure_snapshot_at(&write_path, details, [7, 12]).map(|_| ());
                write_ready.store(true, Ordering::SeqCst);
                result
            },
            move || async move {
                assert!(
                    check_ready.load(Ordering::SeqCst),
                    "le journal doit être écrit avant l'application"
                );
                let writer = check_writer.lock().unwrap().expect("thread écrivain");
                assert_ne!(
                    writer,
                    std::thread::current().id(),
                    "l'écriture doit être offloadée hors du worker Tokio"
                );
                Ok::<(), String>(())
            },
            crate::blocking,
        ))
        .expect("activation");

        assert_eq!(result.probe_target, "1.1.1.1");
        let writer = writer.lock().unwrap().expect("thread écrivain");
        assert_ne!(writer, main);
        cleanup(&path);
    }

    #[test]
    fn enable_ecrit_le_journal_avant_les_metriques() {
        let path = temp_pair_path("enable-write-ahead");
        let details = pair_details();
        let check_path = path.clone();

        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 12]),
            move || async move {
                let written = RoutingSnapshot::load_from(&check_path)
                    .expect("le journal doit exister avant les métriques");
                assert!(written.covers([7, 12]));
                Ok::<(), String>(())
            },
        ));

        assert_eq!(result, Ok(()));
        assert!(path.exists());
        cleanup(&path);
    }

    #[test]
    fn enable_echoue_et_conserve_le_journal() {
        let path = temp_pair_path("enable-write-ahead-fail");
        let details = pair_details();

        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 12]),
            || async { Err::<(), _>("métriques refusées".to_string()) },
        ));

        assert_eq!(result.unwrap_err(), "métriques refusées");
        assert!(RoutingSnapshot::load_from(&path).is_some());
        cleanup(&path);
    }

    #[test]
    fn application_echouee_conserve_le_journal() {
        let path = temp_pair_path("write-ahead-fail");
        let details = pair_details();

        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 12]),
            || async { Err::<(), _>("application refusée".to_string()) },
        ));

        assert_eq!(result.unwrap_err(), "application refusée");
        let written = RoutingSnapshot::load_from(&path).expect("journal conservé après échec");
        assert_eq!(written.links, pair().links);
        cleanup(&path);
    }

    #[test]
    fn journal_autre_paire_bloque_l_application() {
        let path = temp_pair_path("write-ahead-other-pair");
        pair().save_to(&path).unwrap();
        let details = vec![
            detail("Wi-Fi", 7, Some(25), Some(false)),
            detail("USB", 13, Some(50), Some(true)),
        ];
        let applied = Arc::new(AtomicBool::new(false));

        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 13]),
            {
                let applied = Arc::clone(&applied);
                move || async move {
                    applied.store(true, Ordering::SeqCst);
                    Ok::<(), String>(())
                }
            },
        ));

        assert!(result.unwrap_err().contains("déjà appliquée"));
        assert!(!applied.load(Ordering::SeqCst));
        assert_eq!(RoutingSnapshot::load_from(&path), Some(pair()));
        cleanup(&path);
    }

    #[test]
    fn disable_quit_refusent_un_journal_inutilisable_sans_repli() {
        let path = temp_pair_path("restore-invalid");
        std::fs::write(&path, "{pas du json").unwrap();

        // Préparer échoue avant de créer un PreparedRestore: aucun appelant
        // ne peut restaurer ni déclencher le repli nominal.
        let result = prepare_restore_at(&path);

        assert!(result.unwrap_err().contains("corrompu"));
        assert!(path.exists());
        cleanup(&path);
    }

    #[test]
    fn restauration_stricte_ignore_un_journal_absent() {
        let path = temp_pair_path("restore-absent");

        assert!(prepare_restore_at(&path).unwrap().is_none());
        cleanup(&path);
    }

    #[test]
    fn journal_illisible_bloque_l_application() {
        let path = temp_pair_path("write-ahead-unreadable");
        std::fs::create_dir(&path).unwrap();
        let details = pair_details();
        let applied = Arc::new(AtomicBool::new(false));

        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 12]),
            {
                let applied = Arc::clone(&applied);
                move || async move {
                    applied.store(true, Ordering::SeqCst);
                    Ok::<(), String>(())
                }
            },
        ));

        assert!(result.unwrap_err().contains("inutilisable"));
        assert!(!applied.load(Ordering::SeqCst));
        assert!(path.is_dir());
        cleanup(&path);
    }

    #[test]
    fn journal_existant_refuse_la_meme_carte_deux_fois() {
        let path = temp_pair_path("same-index");
        pair().save_to(&path).unwrap();
        let details = vec![detail("Wi-Fi", 7, Some(25), Some(false))];
        let applied = Arc::new(AtomicBool::new(false));

        let result = tauri::async_runtime::block_on(run_enable_core(
            journal_writer(path.clone(), details, [7, 7]),
            {
                let applied = Arc::clone(&applied);
                move || async move {
                    applied.store(true, Ordering::SeqCst);
                    Ok::<(), String>(())
                }
            },
        ));

        assert!(result.unwrap_err().contains("Même carte"));
        assert!(!applied.load(Ordering::SeqCst));
        assert_eq!(RoutingSnapshot::load_from(&path), Some(pair()));
        cleanup(&path);
    }

    #[test]
    fn sauvegarde_invalide_ne_touche_pas_au_journal() {
        let path = temp_pair_path("save-fail");
        let existing = pair();
        existing.save_to(&path).unwrap();
        let tmp = path.with_extension("json.tmp");
        std::fs::create_dir(&tmp).unwrap();

        let err = pair().save_to(&path).unwrap_err();

        assert!(err.contains("écriture routing"), "{err}");
        assert_eq!(RoutingSnapshot::load_from(&path), Some(existing));
        cleanup(&path);
    }
}
