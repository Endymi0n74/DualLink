use crate::logger;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

/// Timeout des tests de connectivité (argument `-w` de ping.exe).
const PING_TIMEOUT_MS: u32 = 2000;

/// Cible de test par défaut, également utilisée par les commandes ponctuelles.
///
/// 8.8.8.8 répondait par intermittence sur certaines lignes (perte mesurée
/// 50-100 % alors que 1.1.1.1 restait à 0 %): le badge « Connecté » clignotait
/// pour une panne qui n'existait pas. Cloudflare est la cible par défaut.
pub const DEFAULT_PING_TARGET: &str = "1.1.1.1";

/// Métrique appliquée au primaire en fonctionnement nominal.
pub const METRIC_PRIMARY: u32 = 10;
/// Métrique appliquée au secondaire en fonctionnement nominal.
pub const METRIC_SECONDARY: u32 = 100;

/// Délai maximal d'une commande PowerShell.
const POWERSHELL_TIMEOUT_SECS: u64 = 20;

/// Délai maximal d'un `ping.exe` ou d'un `route.exe`.
const NET_TOOL_TIMEOUT_SECS: u64 = 10;

/// Run a command that never shows a console window on Windows
///
/// `Command::output()` attend indéfiniment: un `ping.exe` vers une interface
/// disparue, ou `Get-NetAdapter` pendant une ré-enumération USB, bloque le
/// monitor jusqu'à la fin des temps. Le processus est tué au-delà du délai,
/// implémenté une seule fois dans `crate::proc`.
fn run_hidden_command(cmd: &str, args: &[&str], timeout_secs: u64) -> Result<std::process::Output> {
    use crate::proc::{self, RunError};

    let timeout = std::time::Duration::from_secs(timeout_secs);

    proc::run_hidden(cmd, args, timeout).map_err(|e| match e {
        RunError::Timeout => anyhow!("{}: délai dépassé ({}s)", cmd, timeout_secs),
        other => anyhow!("Failed to execute {}: {}", cmd, other),
    })
}

/// Échappe une valeur destinée à une chaîne PowerShell entre apostrophes.
fn escape_ps(value: &str) -> String {
    value.replace('\'', "''")
}

/// Réduit une sortie d'erreur PowerShell à sa première ligne utile.
///
/// PowerShell ajoute la position, le jeton fautif et `CategoryInfo` sur une
/// dizaine de lignes. Dans le journal, cela noie le message et transforme une
/// erreur d'une ligne en pavé illisible; la première ligne contient le motif.
fn first_error_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Représente un adaptateur réseau du système
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkAdapter {
    pub name: String,
    pub interface_index: u32,
    pub status: String,
    pub mac_address: String,
    pub speed: String,
    pub description: String,
    pub is_connected: bool,
    /// Vrai quand Windows ne voit pas de carte physique derrière: VPN,
    /// commutateur Hyper-V, loopback. La carte reste listée, mais elle ne
    /// peut pas porter le mode appliqué. `#[serde(default)]` pour rester
    /// lisible par un payload antérieur au champ.
    #[serde(default)]
    pub is_virtual: bool,
}

/// Result of a connectivity test
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectivityResult {
    pub reachable: bool,
    pub latency_ms: Option<u64>,
    /// Vrai quand la mesure vient du repli `ping -S` (route épinglée
    /// impossible): le paquet peut repartir par la route par défaut, la
    /// mesure ne teste donc pas l'interface annoncée. `#[serde(default)]`
    /// pour rester lisible par un frontend qui ignore le champ.
    #[serde(default)]
    pub degraded: bool,
}

impl ConnectivityResult {
    /// Sonde non aboutie: rien de mesuré, rien de dégradé.
    ///
    /// Utilisé quand la sonde elle-même échoue (route impossible, processus
    /// en erreur): l'appelant doit voir « injoignable », pas une mesure.
    pub fn unknown() -> Self {
        Self {
            reachable: false,
            latency_ms: None,
            degraded: false,
        }
    }
}

/// Run a PowerShell command and return stdout (no window)
fn run_powershell(script: &str) -> Result<String> {
    let output = run_hidden_command(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", script],
        POWERSHELL_TIMEOUT_SECS,
    )?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("PowerShell error: {}", first_error_line(&stderr));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

// ── Élévation ────────────────────────────────────────────────────

#[cfg(windows)]
mod winapi_elev {
    use std::os::raw::c_void;

    pub type Handle = *mut c_void;

    #[link(name = "advapi32")]
    extern "system" {
        pub fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        pub fn GetTokenInformation(
            token: Handle,
            info_class: i32,
            info: *mut c_void,
            length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetCurrentProcess() -> Handle;
        // CloseHandle est exporté par kernel32, pas par advapi32.
        pub fn CloseHandle(object: Handle) -> i32;
    }
}

/// Vrai si le processus courant tourne avec un jeton élevé (droits admin).
///
/// Sans élévation, `Disable-NetAdapter` et les autres cmdlets Net* échouent en
/// « Accès refusé » (Windows System Error 5, bug #29). Le contrôle est fait
/// avant d'appeler PowerShell pour renvoyer un message actionnable plutôt
/// qu'une sortie PowerShell tronquée et mojibakée.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION: i32 = 20;

    // SAFETY: handles natifs bornés et fermés dans tous les cas;
    // `elevation` est un u32 aligné, taille attendue par TokenElevation.
    unsafe {
        let mut token: winapi_elev::Handle = std::ptr::null_mut();
        let current = winapi_elev::GetCurrentProcess();
        if winapi_elev::OpenProcessToken(current, TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation: u32 = 0;
        let mut returned: u32 = 0;
        let ok = winapi_elev::GetTokenInformation(
            token,
            TOKEN_ELEVATION,
            &mut elevation as *mut u32 as *mut std::os::raw::c_void,
            std::mem::size_of::<u32>() as u32,
            &mut returned,
        );
        winapi_elev::CloseHandle(token);
        ok != 0 && elevation != 0
    }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    true
}

/// Refuse l'action si le processus n'est pas élevé.
///
/// Toutes les cmdlets Net* et `route.exe` (pose de route, métriques,
/// activation/désactivation) nécessitent les droits administrateur. Mieux
/// vaut un message clair qu'une sortie PowerShell tronquée (« Accès refusé »,
/// mojibakée en plus).
pub fn ensure_elevated() -> Result<()> {
    if is_elevated() {
        Ok(())
    } else {
        Err(anyhow!(
            "Droits administrateur manquants: DualLink s'exécute sans élévation, \
             la commande serait refusée (Accès refusé). Relancez l'application \
             en tant qu'administrateur (clic droit sur duallink.exe → \
             Exécuter en tant qu'administrateur)."
        ))
    }
}

// ── Tests de connectivité ─────────────────────────────────────────

/// Extrait la latence d'une sortie `ping.exe`, en français ou en anglais.
///
/// Formates gérés: `time=12ms`, `time<1ms`, `temps=12 ms`, `temps<1 ms`,
/// `durée=14 ms`, `durée<1 ms`.
///
/// Les caractères non-ASCII sont retirés avant analyse: la sortie de `ping.exe`
/// suit la page de code de la console (cp437/cp850 sur un Windows français), et
/// le décodage UTF-8 transforme alors les accents en caractères de remplacement.
pub fn parse_latency(ping_output: &str) -> Option<u64> {
    for line in ping_output.lines() {
        let ascii: String = line.chars().filter(char::is_ascii).collect();
        let lower = ascii.to_lowercase();

        for keyword in ["temps", "time", "dure"] {
            let Some(pos) = lower.find(keyword) else {
                continue;
            };
            let tail = &lower[pos + keyword.len()..];

            // Cherche le "=" ou le "<" qui suit le mot-clé, puis les chiffres.
            let Some(sep) = tail.find(['=', '<']) else {
                continue;
            };
            let digits: String = tail[sep + 1..]
                .trim_start()
                .trim_start_matches(['<', '='])
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();

            if let Ok(ms) = digits.parse::<u64>() {
                return Some(ms);
            }
        }
    }
    None
}

/// Interprète une sortie `ping.exe` et son code de sortie.
///
/// `reachable` repose **uniquementement** sur le code de sortie: sur un Windows
/// dont la langue n'est pas gérée ici (allemand `Zeit=`, espagnol `tiempo=`…),
/// une latence parsée serait impossible alors que le ping réussit. Exiger une
/// latence ferait basculer le failover en boucle sur un primaire joignable.
/// `latency_ms` reste `None` quand le format de sortie n'est pas reconnu.
pub fn parse_ping_result(ping_output: &str, exit_success: bool) -> ConnectivityResult {
    ConnectivityResult {
        reachable: exit_success,
        latency_ms: parse_latency(ping_output),
        // Par défaut: une mesure via route épinglée n'est pas dégradée.
        degraded: false,
    }
}

/// Vérifie qu'une chaîne est bien une adresse IPv4: 4 octets (0-255) séparés
/// par des points. Refuse `""`, `N/A`, `1.2.3`, `1.2.3.4.5`, `256.1.1.1` ou
/// tout suffixe injection (`1.2.3.4 & calc`).
pub fn validate_gateway(gateway: &str) -> bool {
    let octets: Vec<&str> = gateway.split('.').collect();
    if octets.len() != 4 {
        return false;
    }
    octets.iter().all(|o| {
        !o.is_empty()
            && o.len() <= 3
            && o.chars().all(|c| c.is_ascii_digit())
            && o.parse::<u16>().is_ok_and(|n| n <= 255)
    })
}

/// Vérifie qu'une cible de ping est sûre à passer en argument de processus.
///
/// N'accepte que des adresses IPv4 et des noms d'hôtes DNS: cela exclut les
/// métacaractères du shell (`&`, `|`, `;`, `"`…) qui seraient interprétés par
/// `ping.exe` ou par PowerShell.
pub fn is_valid_ping_target(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= 255
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

/// Résout une cible de sonde en adresse IPv4 numérique.
///
/// `route.exe ADD` n'accepte qu'une adresse numérique: épingler une route
/// `/32` vers un nom d'hôte échoue, et une adresse IPv6 ne peut pas passer
/// par une route IPv4. Une cible en nom d'hôte (réglage documenté) ferait
/// donc échouer chaque sonde, et le failover basculerait sur le secondaire
/// alors que le primaire répond.
///
/// La résolution a lieu à l'activation, pas à chaque tick: l'adresse obtenue
/// est stable, alors qu'un nom DNS peut changer d'un tick à l'autre.
pub fn resolve_ipv4(host: &str) -> Result<String> {
    use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};

    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Cible de sonde vide"));
    }
    if let Ok(addr) = trimmed.parse::<Ipv4Addr>() {
        return Ok(addr.to_string());
    }

    let addrs = (trimmed, 0u16)
        .to_socket_addrs()
        .with_context(|| format!("Résolution DNS impossible pour '{trimmed}'"))?;

    addrs
        .filter_map(|addr| match addr.ip() {
            IpAddr::V4(v4) => Some(v4.to_string()),
            IpAddr::V6(_) => None,
        })
        .next()
        .ok_or_else(|| anyhow!("'{trimmed}' n'a pas d'adresse IPv4"))
}

/// Ping a host using native ping.exe (no PowerShell, no window)
///
/// `source_ip` force l'adresse source, mais ne suffit pas à sélectionner
/// l'interface: Windows peut router le paquet par la route par défaut.
fn ping_host(host: &str, timeout_ms: u32, source_ip: Option<&str>) -> Result<ConnectivityResult> {
    if !is_valid_ping_target(host) {
        return Err(anyhow!("Invalid ping target '{host}'"));
    }

    let timeout_str = timeout_ms.to_string();
    let mut args: Vec<&str> = vec!["-n", "1", "-w", &timeout_str];
    if let Some(src) = source_ip.filter(|s| !s.is_empty() && *s != "N/A") {
        args.push("-S");
        args.push(src);
    }
    args.push(host);

    let output = run_hidden_command("ping.exe", &args, NET_TOOL_TIMEOUT_SECS)?;
    Ok(parse_ping_result(
        &String::from_utf8_lossy(&output.stdout),
        output.status.success(),
    ))
}

/// Test connectivity to a host (native ping, no PowerShell, no window)
pub fn test_connectivity_to(host: &str) -> Result<ConnectivityResult> {
    ping_host(host, PING_TIMEOUT_MS, None)
}

// ── Routage forcé (route hôte épinglée) ───────────────────────────

//     Cible ──> table de routage Windows ──┬── route par défaut  (metrique 10/100)
//                                          │      → primaire ou secondaire
//                                          └── route hôte /32   (RouteMetric 1)
//                                                 → interface de ce RouteTarget
//
/// Interface à emprunter pour atteindre une cible, avec sa passerelle.
///
/// La route hôte est plus spécifique que la route par défaut: le trafic est
/// donc envoyé par cette interface même lorsque la métrique d'interface du
/// secondaire est plus basse. C'est ce qui permet de tester le primaire
/// réellement pendant un failover, au lieu de tester le secondaire par erreur.
#[derive(Debug, Clone)]
pub struct RouteTarget {
    pub interface_index: u32,
    pub source_ip: Option<String>,
    pub gateway: Option<String>,
}

/// Uniquement sur le code de sortie: la sortie de `route.exe` est localisée.
fn run_route(args: &[String], context: &str) -> Result<()> {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_hidden_command("route.exe", &borrowed, NET_TOOL_TIMEOUT_SECS)?;
    if !output.status.success() {
        anyhow::bail!(
            "{context}: route.exe a échoué (code {})",
            output.status.code().unwrap_or(-1)
        );
    }
    Ok(())
}

/// Arguments purs de `route ADD`: pose une route hôte /32, métrique 1.
///
/// Factorisé et pur pour être testable sans exécuter de processus. Aucun
/// interpréteur de commande n'entre en jeu: les arguments passent
/// directement à `Command`, donc pas de `cmd /C` ni de concaténation.
fn build_route_add_args(target: &str, gateway: &str, interface_index: u32) -> Vec<String> {
    vec![
        "ADD".to_string(),
        target.to_string(),
        "MASK".to_string(),
        "255.255.255.255".to_string(),
        gateway.to_string(),
        "IF".to_string(),
        interface_index.to_string(),
        "METRIC".to_string(),
        "1".to_string(),
    ]
}

/// Arguments purs de `route DELETE`: retrait de la route hôte /32.
fn build_route_delete_args(target: &str, gateway: &str, interface_index: u32) -> Vec<String> {
    vec![
        "DELETE".to_string(),
        target.to_string(),
        "MASK".to_string(),
        "255.255.255.255".to_string(),
        gateway.to_string(),
        "IF".to_string(),
        interface_index.to_string(),
    ]
}

/// Crée une route hôte `target/32` sur l'interface donnée, métrique 1,
/// via `route.exe` natif (~10 ms contre 300-800 ms pour PowerShell).
///
/// `route ADD` remplace une route existante vers la même destination, pas
/// besoin de retirer avant. Seul le code de sortie compte: la sortie de
/// `route.exe` est localisée, on ne la parse pas.
pub fn pin_route_via(target: &str, interface_index: u32, gateway: &str) -> Result<()> {
    ensure_elevated()?;
    if !is_valid_ping_target(target) {
        return Err(anyhow!("Invalid ping target '{target}'"));
    }
    if !validate_gateway(gateway) {
        return Err(anyhow!("Invalid gateway '{gateway}'"));
    }

    let args = build_route_add_args(target, gateway, interface_index);
    run_route(
        &args,
        &format!("pin route {target} via if {interface_index}"),
    )
    .with_context(|| format!("Failed to pin route to {target} via interface {interface_index}"))
}

/// Supprime la route hôte créée par `pin_route_via`.
///
/// Sans effet si la route n'existe pas (`route DELETE` renvoie 0 dans ce
/// cas): le retrait est toujours tenté, y compris quand le ping a échoué ou
/// que l'interface est tombée.
pub fn unpin_route(target: &str, interface_index: u32, gateway: &str) -> Result<()> {
    ensure_elevated()?;
    if !is_valid_ping_target(target) || !validate_gateway(gateway) {
        return Err(anyhow!(
            "Invalid route parameters for unpin ({target}, {gateway})"
        ));
    }

    let args = build_route_delete_args(target, gateway, interface_index);
    run_route(
        &args,
        &format!("unpin route {target} via if {interface_index}"),
    )
    .with_context(|| format!("Failed to unpin route to {target} via interface {interface_index}"))
}

/// Retire TOUTES les routes `target/32` laissées en place sur TOUTES les
/// interfaces (crash ou arrêt entre la pose et le retrait d'une sonde).
///
/// PowerShell est conservé ici, et uniquement ici: `route DELETE` exige le
/// couple passerelle+interface, inconnues pour une route orpheline héritée
/// d'une session précédente. `Remove-NetRoute -DestinationPrefix` sans
/// `-InterfaceIndex` frappe toutes les interfaces, ce que `route.exe` ne
/// sait pas faire. Retourne le nombre de routes retirées.
pub fn cleanup_stale_test_routes(target: &str) -> Result<u64> {
    ensure_elevated()?;
    if !is_valid_ping_target(target) {
        return Err(anyhow!("Invalid ping target '{target}'"));
    }

    let prefix = format!("{target}/32");
    let script = format!(
        "$r = @(Get-NetRoute -DestinationPrefix '{prefix}' -ErrorAction SilentlyContinue); \
         if ($r.Count -gt 0) {{ $r | Remove-NetRoute -Confirm:$false -ErrorAction SilentlyContinue }}; \
         Write-Output $r.Count",
        prefix = escape_ps(&prefix)
    );
    let output = run_powershell(&script).context("Failed to cleanup stale test routes")?;
    let count = output.trim().parse::<u64>().unwrap_or(0);
    Ok(count)
}

/// Pose la route hôte, exécute `measure` sous cette route, puis la retire.
///
/// `Ok(None)` quand les paramètres ne permettent aucune mesure (passerelle
/// absente ou invalide): l'appelant décide si c'est une erreur ou un état
/// inconnu. `Err` seulement quand la route est impossible à poser, ce qui
/// distingue un problème de droits d'un échec réseau.
fn with_pinned_route<T>(
    route: &RouteTarget,
    target: &str,
    measure: impl FnOnce(Option<&str>) -> T,
) -> Result<Option<T>> {
    let gateway = route.gateway.as_deref().unwrap_or("").trim();
    if gateway.is_empty() || gateway == "N/A" || !validate_gateway(gateway) {
        return Ok(None);
    }

    let source_ip = route
        .source_ip
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "N/A");

    pin_route_via(target, route.interface_index, gateway)?;
    let value = measure(source_ip);

    // Le retrait est toujours tenté: une route laissée en place fausserait
    // toutes les mesures suivantes, y compris le ping global du monitor.
    if let Err(e) = unpin_route(target, route.interface_index, gateway) {
        logger::log_file(&format!(
            "WARN unpin route '{}' interface {}: {:#}",
            target, route.interface_index, e
        ));
    }

    Ok(Some(value))
}

/// Ping `target` en forçant le passage par `route`.
///
/// La route est épinglée avant le ping et retirée après, quelle que soit
/// l'issue. Si l'épinglage échoue, on se replie sur `ping -S` (voir
/// `ping_via_interface_lenient`).
pub fn ping_via_interface(target: &str, route: &RouteTarget) -> Result<ConnectivityResult> {
    if !is_valid_ping_target(target) {
        return Err(anyhow!("Invalid ping target '{target}'"));
    }

    with_pinned_route(route, target, |source_ip| {
        ping_host(target, PING_TIMEOUT_MS, source_ip)
    })?
    .ok_or_else(|| {
        anyhow!(
            "No usable default gateway on interface {}",
            route.interface_index
        )
    })?
}

/// Sonde `target` via `route`, avec repli sur `ping -S` si l'épinglage échoue.
///
/// `ping -S` fixe l'adresse source mais laisse Windows choisir l'interface de
/// sortie: la mesure reste moins fiable que la route épinglée (elle peut
/// repartir par la route par défaut). Ce repli ne sert que quand la route est
/// impossible — typiquement droits administrateur manquants, où aucune mesure
/// ne remontait du tout et tous les adaptateurs semblaient hors ligne.
///
/// Le repli est signalé dans le résultat pour que l'appelant puisse distinguer
/// une mesure fiable d'une mesure dégradée.
pub fn ping_via_interface_lenient(target: &str, route: &RouteTarget) -> ConnectivityResult {
    match ping_via_interface(target, route) {
        Ok(res) => res,
        Err(e) => {
            let source_ip = route
                .source_ip
                .as_deref()
                .filter(|s| !s.is_empty() && *s != "N/A");

            match source_ip {
                Some(src) => {
                    logger::log_file(&format!(
                        "WARN route epinglee impossible sur if {} ({}), repli ping -S {src}",
                        route.interface_index, e
                    ));
                    let mut res =
                        ping_host(target, PING_TIMEOUT_MS, Some(src)).unwrap_or_else(|ping_err| {
                            logger::log_file(&format!(
                                "WARN probe interface {} error: {ping_err:#}",
                                route.interface_index
                            ));
                            ConnectivityResult::unknown()
                        });
                    // Le repli `ping -S` ne garantit pas l'interface de sortie:
                    // la mesure est signalée dégradée pour que l'appelant ne
                    // la présente pas comme une mesure fiable.
                    res.degraded = true;
                    res
                }
                None => {
                    logger::log_file(&format!(
                        "WARN probe interface {} error: {:#}",
                        route.interface_index, e
                    ));
                    ConnectivityResult::unknown()
                }
            }
        }
    }
}

/// Teste plusieurs interfaces, chacune par sa propre route épinglée.
///
/// Repli sur `ping -S` quand la route est impossible (droits manquants):
/// sans cela, une app non élevée afficherait tous les adaptateurs hors
/// ligne alors que la connectivité, elle, fonctionne.
pub fn probe_routes(target: &str, routes: &[RouteTarget]) -> Vec<(u32, ConnectivityResult)> {
    routes
        .iter()
        .map(|r| (r.interface_index, ping_via_interface_lenient(target, r)))
        .collect()
}

// ── Sondes multi-cibles (ICMP + TCP 443) ─────────────────────────

/// Port du handshake de sonde: accepté par les résolveurs publics.
const PROBE_TCP_PORT: u16 = 443;

/// Évite une ligne de WARN par cible et par tick quand la route épinglée est
/// impossible: le journal devient illisible et masque la vraie panne.
static WARN_ROUTE_FAILED: AtomicBool = AtomicBool::new(false);

/// Délai du handshake TCP: au-delà, la cible est jugée muette. Généreux à
/// dessein: une liaison 4G saturée dépasse 500 ms sans être en panne.
const PROBE_TCP_TIMEOUT_MS: u64 = 800;

/// Mesures brutes d'une cible.
///
/// `None` signifie « mesure impossible » (route non posable, cible invalide),
/// pas « en échec »: la majorité doit pouvoir ignorer un trou de mesure sans
/// le compter comme une panne.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetProbe {
    pub target: String,
    pub icmp: Option<bool>,
    pub tcp: Option<bool>,
    /// Vrai si la route a pu être épinglée: `false` signifie « aucune
    /// mesure », pas « cible injoignable ».
    pub measurable: bool,
}

/// Sonde chaque cible via l'interface de `route`: ICMP, puis TCP 443 si
/// l'ICMP n'a pas répondu.
///
/// Le second protocole couvre les réseaux qui filtrent l'ICMP: une cible qui
/// ignore le ping mais accepte le handshake reste joignable, donc ne provoque
/// pas de bascule. Chaque cible garde sa propre route hôte `/32`: sans elle,
/// la mesure suivrait la route par défaut, donc l'autre interface.
pub fn probe_targets_via(route: &RouteTarget, targets: &[String]) -> Vec<TargetProbe> {
    targets
        .iter()
        .map(|target| probe_target_via(route, target))
        .collect()
}

/// Mesure une cible sous une route épinglée.
fn probe_target_via(route: &RouteTarget, target: &str) -> TargetProbe {
    let mut probe = TargetProbe {
        target: target.to_string(),
        icmp: None,
        tcp: None,
        measurable: false,
    };

    // Une route hôte `/32` exige une adresse numérique: un nom d'hôte
    // échouerait à `route.exe` à chaque tick, sans rien mesurer.
    if target.parse::<std::net::Ipv4Addr>().is_err() || !is_valid_ping_target(target) {
        return probe;
    }

    match with_pinned_route(route, target, |source_ip| {
        let icmp = ping_host(target, PING_TIMEOUT_MS, source_ip)
            .ok()
            .map(|res| res.reachable);

        // Le TCP ne sert que quand l'ICMP s'est tu: l'inverse (ping réussi,
        // handshake en plus) coûtait une connexion par cible et par tick sans
        // changer le verdict.
        let tcp = match icmp {
            Some(true) => None,
            _ => Some(tcp_probe(target, PROBE_TCP_PORT)),
        };

        (icmp, tcp)
    }) {
        Ok(Some((icmp, tcp))) => {
            probe.icmp = icmp;
            probe.tcp = tcp;
            probe.measurable = true;
            WARN_ROUTE_FAILED.store(false, Ordering::Relaxed);
        }
        Ok(None) => {}
        Err(e) => {
            if !WARN_ROUTE_FAILED.swap(true, Ordering::Relaxed) {
                logger::log_file(&format!(
                    "WARN sonde '{target}': route epinglee impossible sur if {} ({e:#})",
                    route.interface_index
                ));
            }
        }
    }

    probe
}

/// Handshake TCP vers `target:port`, exécuté sous la route épinglée.
fn tcp_probe(target: &str, port: u16) -> bool {
    let socket = match format!("{target}:{port}").parse::<std::net::SocketAddr>() {
        Ok(socket) => socket,
        Err(_) => return false,
    };

    tcp_outcome(std::net::TcpStream::connect_timeout(
        &socket,
        std::time::Duration::from_millis(PROBE_TCP_TIMEOUT_MS),
    ))
}

/// Un refus (RST) prouve que l'hôte a répondu: le chemin fonctionne.
///
/// Seul compte le fait d'avoir atteint la cible, pas le service: une cible
/// qui refuse le 443 reste joignable par le primaire.
fn tcp_outcome<T>(result: std::io::Result<T>) -> bool {
    match result {
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionRefused,
    }
}

// ── Gestion des adaptateurs ──────────────────────────────────────

/// Décide si un adaptateur est virtuel d'après `Get-NetAdapter`.
///
/// `Virtual` marque les VPN et commutateurs; `HardwareInterface` couvre les
/// pilotes qui ne se déclarent pas virtuels. Un champ absent ne prouve rien:
/// une carte physique doit rester éligible.
fn is_virtual_adapter(declared_virtual: Option<bool>, hardware: Option<bool>) -> bool {
    declared_virtual == Some(true) || hardware == Some(false)
}

/// Traduit un objet `Get-NetAdapter` en `NetworkAdapter`.
///
/// Le nom n'entre pas dans la décision: un VPN peut s'appeler « Ethernet 2 »
/// et une carte physique porter « Virtual ». Seuls les champs Windows font foi.
fn parse_adapter(v: &serde_json::Value) -> NetworkAdapter {
    let status = v["Status"].as_str().unwrap_or("Unknown").to_string();
    let is_connected = status == "Up";
    let is_virtual = is_virtual_adapter(v["Virtual"].as_bool(), v["HardwareInterface"].as_bool());

    NetworkAdapter {
        name: v["Name"].as_str().unwrap_or("Unknown").to_string(),
        interface_index: v["ifIndex"].as_u64().unwrap_or(0) as u32,
        status,
        mac_address: v["MacAddress"].as_str().unwrap_or("N/A").to_string(),
        speed: v["LinkSpeed"].as_str().unwrap_or("N/A").to_string(),
        description: v["InterfaceDescription"]
            .as_str()
            .unwrap_or("Unknown")
            .to_string(),
        is_connected,
        is_virtual,
    }
}

/// List all network adapters
pub fn list_adapters() -> Result<Vec<NetworkAdapter>> {
    let ps_script = r#"
        Get-NetAdapter | Select-Object Name, ifIndex, Status, MacAddress, LinkSpeed, InterfaceDescription, Virtual, HardwareInterface |
        ConvertTo-Json -Compress
    "#;

    let output = run_powershell(ps_script)?;
    let raw = parse_json_array(&output)?;
    let adapters = raw.iter().map(parse_adapter).collect();

    Ok(adapters)
}

/// Enable a network adapter by name
pub fn enable_adapter(name: &str) -> Result<()> {
    set_adapter_enabled(name, true)
}

/// Disable a network adapter by name
pub fn disable_adapter(name: &str) -> Result<()> {
    set_adapter_enabled(name, false)
}

/// Active ou désactive un adaptateur.
///
/// Le nom est résolu par `Get-NetAdapter -Name`, puis l'objet retourné est
/// passé aux cmdlets via `-InputObject`. Pas de `-InterfaceIndex` ici:
/// `Enable-NetAdapter`/`Disable-NetAdapter` refusent ce paramètre sur ce
/// système (« Impossible de trouver un paramètre correspondant », bug #26).
/// Le nom peut être localisé, d'où l'échappement PowerShell.
fn set_adapter_enabled(name: &str, enabled: bool) -> Result<()> {
    ensure_elevated()?;

    let verb = if enabled { "Enable" } else { "Disable" };
    let action = if enabled { "enable" } else { "disable" };
    let script = format!(
        "$if = Get-NetAdapter -Name '{}' -ErrorAction Stop | Select-Object -First 1; \
         if (-not $if) {{ throw 'Adapter not found' }}; \
         {}-NetAdapter -InputObject $if -Confirm:$false -ErrorAction Stop",
        escape_ps(name),
        verb
    );
    run_powershell(&script).with_context(|| format!("Failed to {action} adapter '{name}'"))?;
    Ok(())
}

/// Set the routing metric for a network interface
///
/// `-AutomaticMetric Disabled` est indispensable: sans lui, Windows continue
/// d'appliquer la métrique automatique et ignore `-InterfaceMetric`.
pub fn set_routing_metric(interface_index: u32, metric: u32) -> Result<()> {
    ensure_elevated()?;
    let script = format!(
        "Set-NetIPInterface -InterfaceIndex {interface_index} -AddressFamily IPv4 \
         -AutomaticMetric Disabled -InterfaceMetric {metric} -ErrorAction Stop"
    );
    run_powershell(&script).context(format!(
        "Failed to set metric {metric} on interface {interface_index}"
    ))?;
    Ok(())
}

/// Applique une répartition de priorité entre deux adaptateurs.
///
/// Ce n'est **pas** du load balancing: une destination donnée ne suit qu'une
/// seule interface, celle de plus faible métrique. On obtient donc une
/// répartition de priorité (le primaire garde la route par défaut, le
/// secondaire ne sert qu'en secours), pas une répartition de charge.
///
/// Le forwarding global n'est volontairement pas activé: il transformerait la
/// machine en routeur sur toutes ses interfaces, ce qui n'est pas l'effet
/// recherché ici.
pub fn configure_load_balancing(primary_index: u32, secondary_index: u32) -> Result<()> {
    set_routing_metric(primary_index, METRIC_PRIMARY)?;
    set_routing_metric(secondary_index, METRIC_SECONDARY)?;
    Ok(())
}

/// Résultat d'une restauration d'interface.
#[derive(Debug)]
pub enum RestoreMetricError {
    /// La carte n'existe plus: son entrée est abandonnée.
    Missing,
    /// La carte existe mais l'écriture a échoué: l'entrée est conservée.
    Failed(String),
}

/// Restaure la métrique d'origine d'une interface.
///
pub fn restore_interface_metric(
    interface_index: u32,
    name: &str,
    metric: Option<u32>,
    automatic: Option<bool>,
) -> std::result::Result<(), RestoreMetricError> {
    if let Err(e) = ensure_elevated() {
        return Err(RestoreMetricError::Failed(e.to_string()));
    }

    match run_powershell(&restore_script(interface_index, name, metric, automatic)) {
        Ok(output) if output.trim() == "MISSING" => Err(RestoreMetricError::Missing),
        Ok(output) if output.trim() == "UNKNOWN" => Err(RestoreMetricError::Failed(
            "métrique d'origine inconnue".to_string(),
        )),
        Ok(_) => Ok(()),
        Err(e) => Err(RestoreMetricError::Failed(format!("{e:#}"))),
    }
}

/// Script de restauration, construit à part pour être testé sans réseau.
/// L'index peut changer après un rebranchement: le nom sert de repli.
fn restore_script(
    interface_index: u32,
    name: &str,
    metric: Option<u32>,
    automatic: Option<bool>,
) -> String {
    let alias = escape_ps(name);
    let apply = match (automatic, metric) {
        (Some(true), _) => {
            "$if | Set-NetIPInterface -AutomaticMetric Enabled -ErrorAction Stop".to_string()
        }
        (Some(false), Some(metric)) => format!(
            "$if | Set-NetIPInterface -AutomaticMetric Disabled -InterfaceMetric {metric} -ErrorAction Stop"
        ),
        // Ancien journal partiel: automaticité ou métrique manuelle inconnue.
        // Ne pas deviner; l'entrée reste en échec et le journal est conservé.
        (Some(false), None) | (None, _) => "Write-Output 'UNKNOWN'; exit 0".to_string(),
    };

    format!(
        "$if = Get-NetIPInterface -InterfaceIndex {interface_index} -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.InterfaceAlias -eq '{alias}' }} | Select-Object -First 1\n\
         if (-not $if) {{ $if = Get-NetIPInterface -InterfaceAlias '{alias}' -AddressFamily IPv4 -ErrorAction SilentlyContinue | Select-Object -First 1 }}\n\
         if (-not $if) {{ Write-Output 'MISSING'; exit 0 }}\n\
         {apply}\n\
         Write-Output 'OK'"
    )
}

/// Detailed adapter info for expert mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterDetails {
    pub name: String,
    pub interface_index: u32,
    pub status: String,
    pub description: String,
    pub mac_address: String,
    pub speed: String,
    pub ip_address: String,
    /// `None` quand le préfixe IPv4 n'a pas été lu: pas de `/24` inventé.
    pub subnet_mask: Option<String>,
    pub default_gateway: String,
    pub dns_servers: String,
    /// `None` quand DHCP n'a pas été lu: ni vrai ni faux inventé.
    pub dhcp_enabled: Option<bool>,
    /// `0` est une métrique valide; `None` signifie lecture absente.
    pub routing_metric: Option<u32>,
    /// `AutomaticMetric` d'origine. Absent d'un payload antérieur au champ.
    #[serde(default)]
    pub automatic_metric: Option<bool>,
    /// Les quatre lectures de la deuxième passe ont réussi. Une valeur
    /// `None`/`N/A` est alors une absence réelle, pas une lecture en échec.
    #[serde(skip)]
    pub details_known: bool,
}

/// Deuxième passe: quatre lectures globales, fusionnées par ifIndex côté Rust.
/// Aucune cmdlet n'est appelée par carte et aucun défaut n'est inventé.
const DETAILS_SCRIPT: &str = r#"
$sources = @{ ips = $true; interfaces = $true; gateways = $true; dns = $true }
try {
    $ips = @(Get-NetIPAddress -AddressFamily IPv4 -ErrorAction Stop | ForEach-Object {
        $prefix = $null
        if ($null -ne $_.PrefixLength) { $prefix = [int]$_.PrefixLength }
        [pscustomobject]@{
            interface_index = [int]$_.InterfaceIndex
            ip_address = $_.IPAddress
            prefix = $prefix
        }
    })
} catch {
    $ips = @()
    $sources['ips'] = $false
}
try {
    $interfaces = @(Get-NetIPInterface -AddressFamily IPv4 -ErrorAction Stop | ForEach-Object {
        $dhcp = $null
        if ($_.Dhcp -eq "Enabled") { $dhcp = $true }
        elseif ($_.Dhcp -eq "Disabled") { $dhcp = $false }
        $metric = $null
        if ($null -ne $_.InterfaceMetric) { $metric = [int]$_.InterfaceMetric }
        $automatic = $null
        if ($_.AutomaticMetric -eq "Enabled") { $automatic = $true }
        elseif ($_.AutomaticMetric -eq "Disabled") { $automatic = $false }
        [pscustomobject]@{
            interface_index = [int]$_.InterfaceIndex
            dhcp_enabled = $dhcp
            routing_metric = $metric
            automatic_metric = $automatic
        }
    })
} catch {
    $interfaces = @()
    $sources['interfaces'] = $false
}
try {
    $gateways = @(Get-NetIPConfiguration -ErrorAction Stop | Where-Object { $_.IPv4DefaultGateway } | ForEach-Object {
        [pscustomobject]@{
            interface_index = [int]$_.InterfaceIndex
            default_gateway = ($_.IPv4DefaultGateway.NextHop | Select-Object -First 1)
        }
    })
} catch {
    $gateways = @()
    $sources['gateways'] = $false
}
try {
    $dns = @(Get-DnsClientServerAddress -AddressFamily IPv4 -ErrorAction Stop | Where-Object { $_.ServerAddresses } | ForEach-Object {
        [pscustomobject]@{
            interface_index = [int]$_.InterfaceIndex
            dns_servers = ($_.ServerAddresses -join ", ")
        }
    })
} catch {
    $dns = @()
    $sources['dns'] = $false
}
[pscustomobject]@{
    sources = $sources
    ips = $ips
    interfaces = $interfaces
    gateways = $gateways
    dns = $dns
} | ConvertTo-Json -Compress -Depth 4
"#;

#[derive(Debug, Default, Deserialize)]
struct RawDetails {
    #[serde(default)]
    sources: RawSources,
    #[serde(default)]
    ips: Vec<RawIp>,
    #[serde(default)]
    interfaces: Vec<RawInterface>,
    #[serde(default)]
    gateways: Vec<RawGateway>,
    #[serde(default)]
    dns: Vec<RawDns>,
}

#[derive(Debug, Default, Deserialize)]
struct RawSources {
    #[serde(default)]
    ips: bool,
    #[serde(default)]
    interfaces: bool,
    #[serde(default)]
    gateways: bool,
    #[serde(default)]
    dns: bool,
}

#[derive(Debug, Deserialize)]
struct RawIp {
    interface_index: u32,
    #[serde(default)]
    ip_address: Option<String>,
    #[serde(default)]
    prefix: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawInterface {
    interface_index: u32,
    #[serde(default)]
    dhcp_enabled: Option<bool>,
    #[serde(default)]
    routing_metric: Option<u32>,
    #[serde(default)]
    automatic_metric: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct RawGateway {
    interface_index: u32,
    #[serde(default)]
    default_gateway: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawDns {
    interface_index: u32,
    #[serde(default)]
    dns_servers: Option<String>,
}

/// Deux passes: la liste des cartes, puis les détails réseau globaux.
///
/// L'ancienne version appelait quatre cmdlets par carte (1 + 4N requêtes).
/// Si la seconde passe échoue, les cartes restent listées avec des valeurs
/// inconnues; aucun `0`, `false` ou `/24` n'est fabriqué.
pub fn get_all_adapter_details() -> Result<Vec<AdapterDetails>> {
    let adapters = list_adapters()?;
    all_adapter_details(&adapters, run_powershell, logger::log_file)
}

/// Variante pour le monitor, qui vient déjà de lire les cartes.
pub fn get_all_adapter_details_from(adapters: &[NetworkAdapter]) -> Result<Vec<AdapterDetails>> {
    all_adapter_details(adapters, run_powershell, logger::log_file)
}

/// Orchestration de la seconde passe, lanceur et journal injectables.
fn all_adapter_details<F, L>(
    adapters: &[NetworkAdapter],
    run: F,
    log: L,
) -> Result<Vec<AdapterDetails>>
where
    F: Fn(&str) -> Result<String>,
    L: Fn(&str),
{
    if adapters.is_empty() {
        return Ok(Vec::new());
    }

    let details = match run(DETAILS_SCRIPT).and_then(|output| parse_details(&output)) {
        Ok(details) => details,
        Err(e) => {
            log(&format!(
                "WARN get_all_adapter_details: détails réseau indisponibles: {e:#}"
            ));
            RawDetails::default()
        }
    };

    Ok(parse_adapter_details(adapters, &details))
}

/// Une carte seule produit un objet JSON, pas un tableau: l'envelopper.
fn parse_json_array(output: &str) -> Result<Vec<serde_json::Value>> {
    let trimmed = output.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    let json = if trimmed.starts_with('[') {
        trimmed.to_string()
    } else {
        format!("[{trimmed}]")
    };
    serde_json::from_str(&json).context("Failed to parse adapter list JSON")
}

fn parse_details(output: &str) -> Result<RawDetails> {
    let trimmed = output.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(RawDetails::default());
    }
    serde_json::from_str(trimmed).context("Failed to parse adapter details JSON")
}

/// Fusionne les deux passes par ifIndex. Une ligne absente reste inconnue.
fn parse_adapter_details(adapters: &[NetworkAdapter], details: &RawDetails) -> Vec<AdapterDetails> {
    let details_known = details.sources.ips
        && details.sources.interfaces
        && details.sources.gateways
        && details.sources.dns;

    adapters
        .iter()
        .map(|adapter| {
            let interface_index = adapter.interface_index;
            let ip = details
                .ips
                .iter()
                .find(|r| r.interface_index == interface_index);
            let interface = details
                .interfaces
                .iter()
                .find(|r| r.interface_index == interface_index);
            let gateway = details
                .gateways
                .iter()
                .find(|r| r.interface_index == interface_index);
            let dns = details
                .dns
                .iter()
                .find(|r| r.interface_index == interface_index);

            AdapterDetails {
                name: adapter.name.clone(),
                interface_index,
                status: adapter.status.clone(),
                description: adapter.description.clone(),
                mac_address: adapter.mac_address.clone(),
                speed: adapter.speed.clone(),
                ip_address: text_or_na(ip.and_then(|r| r.ip_address.clone())),
                subnet_mask: ip.and_then(|r| r.prefix).and_then(prefix_to_mask),
                default_gateway: text_or_na(gateway.and_then(|r| r.default_gateway.clone())),
                dns_servers: text_or_na(dns.and_then(|r| r.dns_servers.clone())),
                dhcp_enabled: interface.and_then(|r| r.dhcp_enabled),
                routing_metric: interface.and_then(|r| r.routing_metric),
                automatic_metric: interface.and_then(|r| r.automatic_metric),
                details_known,
            }
        })
        .collect()
}

fn text_or_na(value: Option<String>) -> String {
    value
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| "N/A".to_string())
}

/// Convertit un préfixe CIDR en masque pointé, ou `None` si le préfixe est
/// invalide. Un préfixe 0 reste valide (`0.0.0.0`).
fn prefix_to_mask(prefix: u32) -> Option<String> {
    if prefix > 32 {
        return None;
    }
    let mask = if prefix == 0 {
        0u32
    } else {
        u32::MAX << (32 - prefix)
    };
    Some(format!(
        "{}.{}.{}.{}",
        (mask >> 24) & 0xFF,
        (mask >> 16) & 0xFF,
        (mask >> 8) & 0xFF,
        mask & 0xFF
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PING_EN: &str = "Pinging 8.8.8.8 with 32 bytes of data:\n\
                            Reply from 8.8.8.8: bytes=32 time=14ms TTL=117\n";

    const PING_EN_SUB_MS: &str = "Reply from 192.168.1.254: bytes=32 time<1ms TTL=64\n";

    const PING_FR: &str = "ping vers 8.8.8.8 avec 32 octets de données :\n\
                            Réponse de 8.8.8.8 : octets=32 temps=14 ms TTL=117\n";

    const PING_FR_SUB_MS: &str = "Réponse de 192.168.1.254 : octets=32 temps<1 ms TTL=64\n";

    const PING_FR_DUREE: &str = "Réponse de 8.8.8.8 : octets=32 durée=23 ms TTL=116\n";

    const PING_FR_DUREE_SUB_MS: &str = "Réponse de 8.8.8.8 : octets=32 durée<1 ms TTL=116\n";

    const PING_FAIL_FR: &str = "ping vers 8.8.8.8 avec 32 octets de données :\n\
                                Délai d'attente de la demande dépassé.\n";

    const PING_FAIL_EN: &str = "Pinging 8.8.8.8 with 32 bytes of data:\nRequest timed out.\n";

    /// Sortie réelle d'un Windows FR (page de code console cp850), après
    /// `String::from_utf8_lossy`: les accents deviennent U+FFFD.
    fn lossy(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).to_string()
    }

    #[test]
    fn parse_sortie_reelle_windows_francais() {
        // Capturé sur un Windows 11 FR, encodage console cp850.
        let ok = b"Envoi d'une requ\x82te 'Ping'  8.8.8.8 avec 32 octets de donn\x82es :\r\n\
                   R\x82ponse de 8.8.8.8 : octets=32 temps=17 ms TTL=118\r\n";
        assert_eq!(parse_latency(&lossy(ok)), Some(17));
        assert!(parse_ping_result(&lossy(ok), true).reachable);

        // Échec: aucun mot-clé de latence, code de sortie 1.
        let ko = b"D\x82lai d'attente de la demande d\x82pass\x82e.\r\n";
        assert_eq!(parse_latency(&lossy(ko)), None);
        let res = parse_ping_result(&lossy(ko), false);
        assert!(!res.reachable);
        assert_eq!(res.latency_ms, None);
    }

    #[test]
    fn parse_latence_ping_anglais() {
        assert_eq!(parse_latency(PING_EN), Some(14));
        assert_eq!(parse_latency(PING_EN_SUB_MS), Some(1));
    }

    #[test]
    fn parse_latence_ping_francais() {
        assert_eq!(parse_latency(PING_FR), Some(14));
        assert_eq!(parse_latency(PING_FR_SUB_MS), Some(1));
        assert_eq!(parse_latency(PING_FR_DUREE), Some(23));
        assert_eq!(parse_latency(PING_FR_DUREE_SUB_MS), Some(1));
    }

    #[test]
    fn parse_latence_sortie_cp850_non_utf8() {
        // Les octets 0x82 correspondent à 'é' en cp850/cp1252.
        let raw = b"R\x82ponse de 8.8.8.8 : octets=32 dur\x82e=23 ms TTL=116";
        assert_eq!(parse_latency(&lossy(raw)), Some(23));

        let raw = b"Reponse de 8.8.8.8 : octets=32 dur\x82e<1 ms TTL=116";
        assert_eq!(parse_latency(&lossy(raw)), Some(1));
    }

    #[test]
    fn parse_latence_aucune_dans_echec() {
        assert_eq!(parse_latency(PING_FAIL_FR), None);
        assert_eq!(parse_latency(PING_FAIL_EN), None);
        assert_eq!(parse_latency(""), None);
    }

    #[test]
    fn parse_resultat_depend_du_code_de_sortie() {
        let ok_en = parse_ping_result(PING_EN, true);
        assert!(ok_en.reachable);
        assert_eq!(ok_en.latency_ms, Some(14));

        let ok_fr = parse_ping_result(PING_FR, true);
        assert!(ok_fr.reachable);
        assert_eq!(ok_fr.latency_ms, Some(14));

        // Code 0 sans latence lisible (langue non gérée, sortie tronquée…):
        // le ping a réussi, donc joignable, avec une latence inconnue.
        let no_latency = parse_ping_result("Zeit=14ms\n", true);
        assert!(no_latency.reachable);
        assert_eq!(no_latency.latency_ms, None);
        assert!(!no_latency.degraded);

        // Latence lisible mais code de sortie non nul: échec.
        assert!(!parse_ping_result(PING_FAIL_FR, false).reachable);
        assert!(!parse_ping_result(PING_EN, false).reachable);
    }

    #[test]
    fn connectivity_result_deserialise_sans_champ_degraded() {
        // Compatibilité avec un frontend qui n'envoie/ignore pas `degraded`.
        let legacy = r#"{"reachable": true, "latency_ms": 12}"#;
        let parsed: ConnectivityResult = serde_json::from_str(legacy).unwrap();
        assert!(parsed.reachable);
        assert_eq!(parsed.latency_ms, Some(12));
        assert!(!parsed.degraded);

        let with_flag = r#"{"reachable": false, "latency_ms": null, "degraded": true}"#;
        let parsed: ConnectivityResult = serde_json::from_str(with_flag).unwrap();
        assert!(parsed.degraded);
    }

    #[test]
    fn restauration_automatique_reactive_la_metrique_auto() {
        let script = restore_script(7, "Wi-Fi", Some(25), Some(true));

        assert!(script.contains("-InterfaceIndex 7"));
        assert!(script.contains("-AutomaticMetric Enabled"));
        assert!(!script.contains("-InterfaceMetric 25"));
    }

    #[test]
    fn restauration_manuelle_repose_la_metrique() {
        let script = restore_script(12, "Ethernet", Some(35), Some(false));

        assert!(script.contains("-AutomaticMetric Disabled"));
        assert!(script.contains("-InterfaceMetric 35"));
    }

    #[test]
    fn restauration_repli_sur_le_nom_et_echappe_les_apostrophes() {
        let script = restore_script(7, "Stéphane's Wi-Fi", Some(25), Some(false));

        assert!(script.contains("-InterfaceAlias 'Stéphane''s Wi-Fi'"));
        assert!(script.contains("Where-Object { $_.InterfaceAlias -eq 'Stéphane''s Wi-Fi' }"));
    }

    #[test]
    fn restauration_repose_une_metrique_zero() {
        let script = restore_script(7, "Wi-Fi", Some(0), Some(false));

        assert!(script.contains("-InterfaceMetric 0"));
    }

    #[test]
    fn restauration_sans_donnees_ne_devine_pas() {
        let script = restore_script(7, "Wi-Fi", None, None);

        assert!(script.contains("Write-Output 'UNKNOWN'"), "{script}");
        assert!(!script.contains("Set-NetIPInterface"), "{script}");
    }

    #[test]
    fn validate_gateway_adresse_ipv4_stricte() {
        assert!(validate_gateway("192.168.1.1"));
        assert!(validate_gateway("0.0.0.0"));
        assert!(validate_gateway("255.255.255.255"));

        assert!(!validate_gateway(""));
        assert!(!validate_gateway("N/A"));
        assert!(!validate_gateway("1.2.3"));
        assert!(!validate_gateway("1.2.3.4.5"));
        assert!(!validate_gateway("256.1.1.1"));
        assert!(!validate_gateway("1.2.3.4 & calc"));
        assert!(!validate_gateway("a.b.c.d"));
        assert!(!validate_gateway("1..2.3"));
    }

    #[test]
    fn args_route_add_exacts() {
        let args = build_route_add_args("8.8.8.8", "192.168.1.1", 12);
        assert_eq!(
            args,
            vec![
                "ADD",
                "8.8.8.8",
                "MASK",
                "255.255.255.255",
                "192.168.1.1",
                "IF",
                "12",
                "METRIC",
                "1",
            ]
        );
        // Aucun argument ne passe par un interpréteur de commande.
        assert!(args.iter().all(|a| !a.contains(['&', '|', '"'])));
    }

    #[test]
    fn args_route_delete_exacts() {
        let args = build_route_delete_args("8.8.8.8", "192.168.1.1", 12);
        assert_eq!(
            args,
            vec![
                "DELETE",
                "8.8.8.8",
                "MASK",
                "255.255.255.255",
                "192.168.1.1",
                "IF",
                "12",
            ]
        );
    }

    fn adapters() -> Vec<NetworkAdapter> {
        vec![NetworkAdapter {
            name: "Ethernet".to_string(),
            interface_index: 7,
            status: "Up".to_string(),
            mac_address: "AA".to_string(),
            speed: "1 Gbps".to_string(),
            description: "Intel".to_string(),
            is_connected: true,
            is_virtual: false,
        }]
    }

    #[test]
    fn prefix_vers_masque() {
        assert_eq!(prefix_to_mask(24).as_deref(), Some("255.255.255.0"));
        assert_eq!(prefix_to_mask(25).as_deref(), Some("255.255.255.128"));
        assert_eq!(prefix_to_mask(16).as_deref(), Some("255.255.0.0"));
        assert_eq!(prefix_to_mask(8).as_deref(), Some("255.0.0.0"));
        assert_eq!(prefix_to_mask(30).as_deref(), Some("255.255.255.252"));
        assert_eq!(prefix_to_mask(32).as_deref(), Some("255.255.255.255"));
        assert_eq!(prefix_to_mask(0).as_deref(), Some("0.0.0.0"));
        assert!(prefix_to_mask(33).is_none());
    }

    #[test]
    fn une_carte_seule_est_lue_comme_un_tableau() {
        let cards = parse_json_array(r#"{"name":"Ethernet","interface_index":7}"#).unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["interface_index"].as_u64(), Some(7));
        assert!(parse_json_array("").unwrap().is_empty());
    }

    #[test]
    fn details_script_ne_devine_aucune_valeur() {
        assert!(DETAILS_SCRIPT.contains("Get-NetIPAddress"));
        assert!(DETAILS_SCRIPT.contains("Get-NetIPInterface"));
        assert!(DETAILS_SCRIPT.contains("Get-NetIPConfiguration"));
        assert!(DETAILS_SCRIPT.contains("Get-DnsClientServerAddress"));
        assert!(!DETAILS_SCRIPT.contains("$prefix = 24"));
        assert!(DETAILS_SCRIPT.contains("$prefix = $null"));
        assert!(DETAILS_SCRIPT.contains("$dhcp = $null"));
        assert!(DETAILS_SCRIPT.contains("$metric = $null"));
        assert!(!DETAILS_SCRIPT.contains("Get-NetIPAddress -InterfaceIndex"));
        assert!(!DETAILS_SCRIPT.contains("Get-NetIPInterface -InterfaceIndex"));
        assert!(DETAILS_SCRIPT.contains("$sources['ips'] = $false"));
        assert!(DETAILS_SCRIPT.contains("sources = $sources"));
        assert!(DETAILS_SCRIPT.contains("$automatic = $null"));
        assert!(!DETAILS_SCRIPT.contains("-ErrorAction SilentlyContinue"));
        assert!(!DETAILS_SCRIPT.contains("-InterfaceIndex"));
    }

    #[test]
    fn resume_une_erreur_powershell_sur_une_ligne() {
        // Sortie réelle: le message utile est la première ligne, le reste est
        // du contexte (position, CategoryInfo) qui noie le journal.
        let stderr = "\r\nGet-NetAdapter : Aucun objet MSFT_NetAdapter avec la \
                      propriété 'Name' égal à « Ethernet 5 » n'a été trouvé.\r\n\
                      Au caractère Ligne:1 : 7\r\n+ $if = Get-NetAdapter ...\r\n";
        assert_eq!(
            first_error_line(stderr),
            "Get-NetAdapter : Aucun objet MSFT_NetAdapter avec la propriété \
             'Name' égal à « Ethernet 5 » n'a été trouvé."
        );
        assert_eq!(first_error_line("   \r\n\t\n"), "");
    }

    #[test]
    fn resolution_sonde_en_ipv4() {
        // Adresse numérique: renvoyée telle quelle, sans DNS.
        assert_eq!(resolve_ipv4("1.1.1.1").unwrap(), "1.1.1.1");
        assert_eq!(resolve_ipv4("  8.8.8.8  ").unwrap(), "8.8.8.8");

        // `localhost` résout en IPv4 sur toute machine Windows.
        assert_eq!(resolve_ipv4("localhost").unwrap(), "127.0.0.1");

        // Une cible IPv6 ou vide ne peut pas être épinglée par une route IPv4.
        assert!(resolve_ipv4("::1").is_err());
        assert!(resolve_ipv4("").is_err());
    }

    #[test]
    fn refus_tcp_prouve_que_l_hote_repond() {
        // Connexion établie ou refusée: la cible a répondu.
        assert!(tcp_outcome(Ok(())));
        assert!(tcp_outcome::<()>(Err(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        ))));

        // Délai ou réseau injoignable: aucune preuve que la cible vit.
        assert!(!tcp_outcome::<()>(Err(std::io::Error::from(
            std::io::ErrorKind::TimedOut
        ))));
        assert!(!tcp_outcome::<()>(Err(std::io::Error::from(
            std::io::ErrorKind::ConnectionReset
        ))));
    }

    #[test]
    fn cible_non_numerique_ne_produit_aucune_mesure() {
        // Une route /32 ne peut pas viser un nom d'hôte: aucune tentative
        // n'est faite, donc pas de route.exe lancé ni de WARN par tick.
        let route = RouteTarget {
            interface_index: 1,
            source_ip: None,
            gateway: Some("192.168.1.1".to_string()),
        };

        let probes = probe_targets_via(&route, &["dns.google".to_string()]);

        assert_eq!(probes[0].icmp, None);
        assert_eq!(probes[0].tcp, None);
    }

    #[test]
    fn sonde_sans_passerelle_ne_produit_aucune_mesure() {
        // Sans passerelle, la route /32 est impossible: aucune mesure, et
        // surtout aucun processus lance (le test ne touche pas au reseau).
        let route = RouteTarget {
            interface_index: 1,
            source_ip: None,
            gateway: None,
        };

        let probes = probe_targets_via(&route, &["1.1.1.1".to_string()]);

        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].icmp, None);
        assert_eq!(probes[0].tcp, None);
    }

    #[test]
    fn cible_ping_valide_refuse_metacaracteres() {
        assert!(is_valid_ping_target("8.8.8.8"));
        assert!(is_valid_ping_target("dns.google"));
        assert!(!is_valid_ping_target(""));
        assert!(!is_valid_ping_target("8.8.8.8 & calc"));
        assert!(!is_valid_ping_target("a|b"));
        assert!(!is_valid_ping_target("a\"b"));
        assert!(!is_valid_ping_target("a;b"));
        assert!(!is_valid_ping_target("$(whoami)"));
    }

    #[test]
    fn vpn_au_nom_de_carte_physique_reste_virtuel() {
        // Bug: un VPN nommé « Ethernet 2 » passait pour une carte physique,
        // car la décision cherchait des mots-clés dans le nom.
        let vpn = serde_json::json!({
            "Name": "Ethernet 2",
            "ifIndex": 7,
            "Status": "Up",
            "MacAddress": "00-11-22-33-44-55",
            "LinkSpeed": "1 Gbps",
            "InterfaceDescription": "Realtek PCIe GbE Family Controller",
            "Virtual": true,
            "HardwareInterface": false
        });

        let adapter = parse_adapter(&vpn);

        assert!(adapter.is_virtual);
        assert!(adapter.is_connected);
    }

    #[test]
    fn carte_physique_au_nom_piege_reste_eligible() {
        // Symétrique: une vraie carte dont le nom contient « Virtual » ne
        // doit pas être écartée.
        let card = serde_json::json!({
            "Name": "Virtual Ethernet",
            "ifIndex": 3,
            "Status": "Up",
            "MacAddress": "AA-BB-CC-DD-EE-FF",
            "LinkSpeed": "866 Mbps",
            "InterfaceDescription": "Intel(R) Wi-Fi 6 AX201 160MHz",
            "Virtual": false,
            "HardwareInterface": true
        });

        let adapter = parse_adapter(&card);

        assert!(!adapter.is_virtual);
    }

    #[test]
    fn restauration_inconnue_ne_devine_pas() {
        let partiel = restore_script(7, "Ethernet", None, Some(false));
        assert!(partiel.contains("UNKNOWN"), "{partiel}");
        assert!(!partiel.contains("Set-NetIPInterface"), "{partiel}");

        let sans_automatique = restore_script(7, "Ethernet", Some(25), None);
        assert!(sans_automatique.contains("UNKNOWN"), "{sans_automatique}");
        assert!(
            !sans_automatique.contains("Set-NetIPInterface"),
            "{sans_automatique}"
        );
    }

    #[test]
    fn details_lit_une_metrique_zero_et_automatique_desactive() {
        let raw_details = parse_details(
            r#"{"sources":{"ips":true,"interfaces":true,"gateways":true,"dns":true},"ips":[{"interface_index":7,"ip_address":"192.168.1.2","prefix":24}],"interfaces":[{"interface_index":7,"dhcp_enabled":true,"routing_metric":0,"automatic_metric":false}],"gateways":[{"interface_index":7,"default_gateway":"192.168.1.1"}],"dns":[{"interface_index":7,"dns_servers":"1.1.1.1"}]}"#,
        )
        .unwrap();

        let details = parse_adapter_details(&adapters(), &raw_details);

        assert!(details[0].details_known);
        assert_eq!(details[0].routing_metric, Some(0));
        assert_eq!(details[0].automatic_metric, Some(false));
        assert_eq!(details[0].subnet_mask.as_deref(), Some("255.255.255.0"));
        assert_eq!(details[0].dhcp_enabled, Some(true));
        assert_eq!(details[0].ip_address, "192.168.1.2");
        assert_eq!(details[0].default_gateway, "192.168.1.1");
        assert_eq!(details[0].dns_servers, "1.1.1.1");
    }

    #[test]
    fn details_absents_ne_deviennent_pas_zero_false_ou_24() {
        let details = parse_adapter_details(&adapters(), &RawDetails::default());

        assert_eq!(details[0].routing_metric, None);
        assert_eq!(details[0].automatic_metric, None);
        assert_eq!(details[0].subnet_mask, None);
        assert_eq!(details[0].dhcp_enabled, None);
        assert_eq!(details[0].ip_address, "N/A");
        assert_eq!(details[0].default_gateway, "N/A");
        assert_eq!(details[0].dns_servers, "N/A");
        assert!(!details[0].details_known);

        // Une ligne IP existe mais le préfixe manque: pas de /24 inventé.
        let raw_details = parse_details(
            r#"{"ips":[{"interface_index":7,"ip_address":"192.168.1.2"}],"interfaces":[{"interface_index":7}]}"#,
        )
        .unwrap();
        let details = parse_adapter_details(&adapters(), &raw_details);

        assert_eq!(details[0].ip_address, "192.168.1.2");
        assert_eq!(details[0].subnet_mask, None);
        assert_eq!(details[0].dhcp_enabled, None);
        assert_eq!(details[0].routing_metric, None);
        assert!(!details[0].details_known);
    }

    #[test]
    fn details_garde_un_dhcp_false_explicite() {
        let raw_details = parse_details(
            r#"{"interfaces":[{"interface_index":7,"dhcp_enabled":false,"routing_metric":100,"automatic_metric":true}]}"#,
        )
        .unwrap();

        let details = parse_adapter_details(&adapters(), &raw_details);

        assert_eq!(details[0].dhcp_enabled, Some(false));
        assert_eq!(details[0].routing_metric, Some(100));
        assert_eq!(details[0].subnet_mask, None);
    }

    #[test]
    fn seconde_passe_en_echec_laisse_les_details_inconnus() {
        let cards = all_adapter_details(
            &adapters(),
            |_| Err(anyhow::anyhow!("détails indisponibles")),
            |_| {},
        )
        .unwrap();

        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].subnet_mask, None);
        assert_eq!(cards[0].dhcp_enabled, None);
        assert_eq!(cards[0].routing_metric, None);
        assert!(!cards[0].details_known);
    }

    #[test]
    fn seconde_passe_partielle_laisse_le_reste_inconnu() {
        let cards = all_adapter_details(
            &adapters(),
            |_| {
                Ok(r#"{"sources":{"ips":true,"interfaces":false,"gateways":true,"dns":true},"ips":[{"interface_index":7,"ip_address":"192.168.1.2","prefix":25}],"interfaces":[],"gateways":[],"dns":[]}"#.to_string())
            },
            |_| {},
        )
        .unwrap();

        assert_eq!(cards[0].ip_address, "192.168.1.2");
        assert_eq!(cards[0].subnet_mask.as_deref(), Some("255.255.255.128"));
        assert_eq!(cards[0].dhcp_enabled, None);
        assert_eq!(cards[0].routing_metric, None);
        assert!(!cards[0].details_known);
    }

    #[test]
    fn details_partiels_gardent_ce_qui_est_lu() {
        let raw_details = parse_details(
            r#"{"ips":[{"interface_index":7,"ip_address":"192.168.1.2","prefix":25}],"interfaces":[],"gateways":[],"dns":[]}"#,
        )
        .unwrap();

        let details = parse_adapter_details(&adapters(), &raw_details);

        assert_eq!(details[0].ip_address, "192.168.1.2");
        assert_eq!(details[0].subnet_mask.as_deref(), Some("255.255.255.128"));
        assert_eq!(details[0].dhcp_enabled, None);
        assert_eq!(details[0].routing_metric, None);
        assert_eq!(details[0].automatic_metric, None);
        assert!(!details[0].details_known);
    }

    #[test]
    fn champs_absents_ne_decident_pas_du_virtuel() {
        // Une propriété manquante (Windows ancien) ne doit pas écarter une
        // carte: seule une valeur explicite tranche.
        assert!(!is_virtual_adapter(None, None));
        assert!(!is_virtual_adapter(None, Some(true)));
        assert!(!is_virtual_adapter(Some(false), None));

        // Les deux champs qui font foi.
        assert!(is_virtual_adapter(Some(true), Some(true)));
        assert!(is_virtual_adapter(Some(false), Some(false)));
        assert!(is_virtual_adapter(None, Some(false)));
    }
}
