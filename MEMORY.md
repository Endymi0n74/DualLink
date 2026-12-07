# DualLink — mémoire projet

> **Historique des releases : `CHANGELOG.md` uniquement.** Ce fichier ne garde que les règles,
> l'état courant, les invariants et le registre des bugs.
>
> Dernière vérification : 2026-12-07.

## Règles

1. **MEMORY.md est mis à jour après chaque changement de code** — sans exception.
2. **Aucune régression** : tout bug corrigé reste dans le registre et ne doit pas revenir.
3. **Lire MEMORY.md en premier** au début de chaque session.
4. **Pas de modification de code sans accord explicite** ; une demande de l'utilisateur vaut accord
   pour son périmètre. Seule la mémoire peut être mise à jour sans accord.
5. **Checklist de release** : README à jour, MEMORY à jour, fichiers temporaires nettoyés, exe
   release testé.
6. **Installation** : tout va sous `D:\codex` ; aucune écriture sous `C:\` sans accord explicite
   (lecture seule autorisée).
7. **Style, commits et tests-first** : `AGENTS.md` fait foi. Rappels : réponses commençant par
   « Stephane, » ; peu de mots, pas de flatterie ; noms de fonctions < 30 caractères ; `{}`
   systématiques ; constantes plutôt que nombres/chaînes magiques ; retours anticipés ; commentaire
   court sur le *quoi* et le *pourquoi* ; tests avant correctif. Commits : sujet ≤ 50 caractères,
   impératif, majuscule, sans point ; corps ≤ 72 caractères expliquant le pourquoi.

## État courant (2026-12-07)

- **Version** : 1.3.6, tag `v1.3.6`, release GitHub *Latest* du 2026-12-07. Aucun bump depuis.
- **17 commandes Tauri** : cartes (`list_adapters`, `enable_adapter`, `disable_adapter`,
  `configure_load_balancing`), failover (`enable_auto_failover`, `disable_auto_failover`), réglages
  (`get_settings`, `save_settings`), USB (`arm_usb_tethering`, `open_tethering_screen`, `adb_status`),
  logs/version (`get_logs_if_changed`, `get_log_files`, `get_log_by_date`, `get_app_version`,
  `get_elevation_status`), expert (`get_all_adapter_details`).
- **Tests** : 68 unitaires — 40 `monitor`, 20 `network`, 4 `adb`, 4 `logger` ; 0 dans `lib`, `main`,
  `proc`. Tous passent avec `cargo test --offline` (66 au moment de la v1.3.6 ; 2 ajoutés depuis).
- **Taille** : src Rust 4 605 lignes (5 `main`, 75 `proc`, 201 `logger`, 393 `adb`, 746 `lib`,
  1 313 `network`, 1 872 `monitor`, tests inclus), frontend 1 264 lignes, scripts + CI 371.
  Build local actuel : 26,94 kB JS, 14,95 kB CSS (26,62 kB au moment de la v1.3.6).
- **Dépendances** : Tauri 2, `tauri-plugin-single-instance`, serde, serde_json, tokio (`rt`, `sync`,
  `time`), anyhow, chrono ; frontend `@tauri-apps/api` 2.12.3, CLI 2.12.2, Vite 5.4.21.
- **Réglages par défaut** : intervalle 5 s, cible `1.1.1.1`, refresh adaptateurs 30 s,
  `usb_tether_auto=true`, `adb_path` vide (détection), failover désactivé.
- **Fenêtre** : 960×720, minimum 780×580, thème sombre. Logs dans
  `%LOCALAPPDATA%/DualLink/logs/AAAA-MM-JJ.log` ; réglages dans
  `%LOCALAPPDATA%/DualLink/settings.json`.
- **CI** : publication sur tag `v*` ; `workflow_dispatch` pour un build manuel, mais le job de
  publication reste réservé aux tags. Contrôles sur `push`/`pull_request` vers `master`.
  Node 24 ; `check:versions`, `npm ci`, `fmt`, `clippy`, 68 tests ; clippy sans avertissement.
  La release vérifie aussi le manifeste UAC de l'exe avec `mt.exe`.
- **Vérifications au 2026-12-07** : les garde-fous locaux passent (fmt, clippy, 68 tests, versions,
  manifeste UAC) ; aucun run GitHub réel ni lancement de l'app depuis le lot de garde-fous.

## Structure

```text
src-tauri/src/   main, lib (commandes + setup), monitor (boucle, settings, failover, tests),
                 network (PowerShell, ping, routes, tests), adb, logger, proc (timeout/kill)
src-tauri/       Cargo.toml, build.rs, tauri.conf.json, app.manifest, capabilities, icons
src/             app.js, api.js, ui.js, styles.css
scripts/         check-versions.mjs (9 contrôles), check-uac-manifest.ps1
.github/         workflows/release.yml, workflows/ci.yml
```

`build.rs` embarque `app.manifest` **uniquement en release** via `append_rc_content`
(`1 24 "<chemin absolu>"`), jamais via `WindowsAttributes::app_manifest`. Debug/test gardent le
manifeste par défaut pour rester exécutables sans élévation. Il n'y a plus `app.rc` ni
`embed-resource`.

## Commandes utiles

```bash
npm ci
npm run build                 # Vite -> dist/
npm run check:versions
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --offline --manifest-path src-tauri/Cargo.toml
npm run tauri:build           # installeurs + exe release
powershell -File scripts/check-uac-manifest.ps1 -Exe src-tauri/target/release/duallink.exe
```

## Invariants

### Processus et réseau

- Tous les processus externes passent par `proc::run_hidden` : `CREATE_NO_WINDOW`, stdout/stderr
  capturés, kill au timeout. Délais : PowerShell 20 s, ping/route 10 s, adb 15 s. Aucun
  `Command::output()` direct dans le runtime async.
- PowerShell, ping et route sont appelés dans `spawn_blocking`; un `JoinError` abandonne le tick,
  il ne propage pas la panique.
- `ping.exe` est parsé en FR/EN/cp850 ; succès = code de sortie 0 **et** latence lisible.
- Les noms d'adaptateurs sont localisés : `Enable/Disable-NetAdapter` reçoivent l'objet de
  `Get-NetAdapter -Name` (`-InputObject`), jamais `-InterfaceIndex`.
- `-AutomaticMetric Disabled` est obligatoire avec `-InterfaceMetric`. Ne jamais activer
  `-Forwarding` (la machine deviendrait un routeur).

### Failover et monitoring

- `decide()` est pure : 2 échecs consécutifs → bascule, 3 succès → retour. Les compteurs sont remis à
  zéro à chaque changement et à l'activation/désactivation.
- Le primaire est testé via une route hôte `/32` épinglée sur sa passerelle (`RouteMetric 1`). Un
  ping normal suivrait la route par défaut (le secondaire) et recréerait l'oscillation.
- Métriques nominales : primaire 10, secondaire 100. `is_failed_over` ne change que si toutes les
  métriques ont été appliquées ; sinon les compteurs sont réarmés pour réessayer.
- La désactivation et la sortie restaurent les métriques nominales. Désactivation et lecture de
  `is_failed_over` se font sous le même verrou d'écriture ; le monitor revérifie `enabled` avant de
  publier une bascule.
- Configuration persistée dans `settings.json` et réalignée au démarrage sur les métriques réelles.
  `primary_gateway`, `primary_ip` et `probe_targets` restent figés à l'activation ; les changer
  pendant un failover n'a d'effet qu'après réactivation.
- Sondes multi-cibles : 2 à 3 adresses, ICMP puis TCP 443, une cible joignable suffit. Route `/32`
  par cible, retirée après la mesure.
- Une carte est sondable si elle est connectée, avec IPv4 et passerelle valides (`probe_target`).
  Une carte virtuelle routable reste sondée ; une carte sans passerelle affiche « État inconnu ».
- `HARDWARE` virtuel = `Virtual=true` ou `HardwareInterface=false` ; ne jamais décider sur le nom.
- Budget hors failover, pour N cartes sondées : `1 + 1/6 + N/2` processus par 5 s (ping global
  chaque tick, liste 1/30 s, 3N/30 s pour les sondes). Failover actif : 3 processus par cible et
  par tick.

### Réglages et logs

- `Settings` : `interval_secs`, `ping_target`, `adapter_refresh_secs`, `usb_tether_auto`,
  `adb_path`, `failover`. Validation au chargement **et** à la sauvegarde : intervalle 1–300 s,
  refresh 5–600 s, cible IP/nom valide, chemin adb ≤ 260 caractères.
- Écriture atomique dans `settings.json.tmp` puis renommage ; un JSON tronqué ne doit pas remplacer
  les réglages par les défauts.
- Logs : heure locale, un fichier par jour, chemin recalculé à chaque écriture ; date validée
  (`AAAA-MM-JJ`, 10 caractères) avant construction du chemin.
- L'UI interroge le log du jour via `get_logs_if_changed` (taille connue) ; aucun transfert si le
  fichier n'a pas grossi. Polling 10 s, suspendu si fenêtre masquée ou onglet inactif.

### ADB / USB

- Android seul décide d'exposer une carte RNDIS. `adb shell svc usb setFunctions rndis` au
  branchement ; l'état ne survit pas au débranchement, la commande est rejouée.
- `svc` peut renvoyer 255 même en cas de succès : lire `setCurrentFunctions opId:1` dans la sortie.
- Une tentative toutes les 10 s dans une tâche détachée, avec indicateur `adb_busy` pour éviter
  l'empilement. `Adb::check()` renvoie `Present` / `NoDevice` / `Armed` / `Failed`.
- Le point d'accès Wi-Fi ne s'active pas à distance sur HyperOS ; seul l'écran de partage peut être
  ouvert.
- **Ne pas réintroduire le montage USB automatique** : Android doit exposer la carte lui-même.

### Frontend

- Vanilla JS, aucun framework. `patchLiveView()` met à jour header, badges, dashboard et bandeau
  sans reconstruire la vue ni perdre l'historique du canvas.
- Canvas 500×120, DPR-aware, historique de 10 mesures, seuils 50 ms (vert) et 100 ms (orange).
- Les cartes virtuelles sont exclues du choix primaire/secondaire. La liste des cartes est rechargée
  quand `adapter_names` change, avec espacement de 15 s.
- `showToast` doit rester importé explicitement (bug #34). Les erreurs PowerShell sont réduites à
  leur première ligne utile.

### UAC et CI

- Exe release : `requireAdministrator` embarqué verbatim, ressource `RT_MANIFEST` id 1. Debug/test :
  manifeste par défaut. `is_elevated()` vérifie le jeton au démarrage et la bannière UI prévient
  avant toute action.
- Manifeste : chaque paramètre `windowsSettings` dans son espace de noms (`dpiAware` 2005,
  `dpiAwareness` 2016). Un mauvais couplage fait rejeter tout le manifeste (SxS 14001, event 79).
- `scripts/check-versions.mjs` vérifie 9 emplacements : `package.json`, les deux champs de
  `package-lock.json`, `Cargo.toml`, `Cargo.lock`, `tauri.conf.json`, `app.manifest` (`x.y.z.0`) et
  les badges README FR/EN.
- Publication : tag `v*` uniquement ; `workflow_dispatch` ne fait qu'un build manuel. Étapes :
  `npm ci`, fmt, clippy, tests, build, contrôle UAC, ZIP portable nommé d'après le tag ; corps de
  release en URLs absolues (un lien relatif ne résout pas sur GitHub). Push/PR : `ci.yml` avec
  `check:versions`, `npm ci`, fmt, clippy, tests, sans build Tauri (placeholder `dist/index.html`).

## Registre des bugs (ne pas régresser)

1. `tokio::spawn` hors runtime → `tauri::async_runtime::spawn`.
2. Icône tray : `Image::from_bytes` n'accepte pas `.ico` → PNG + feature `image-png`.
3. Double fenêtre au clic tray → handler redondant supprimé.
4. Fenêtres PowerShell → `CREATE_NO_WINDOW` sur tous les lancements, ping natif.
5. Élévation demandée mais ignorée → vrai correctif au #29.
6. 7–9 processus/5 s → ping par carte supprimé, liste mise en cache ; le budget réel est la
   formule des invariants, pas ~1/5 s.
7. Latence `None` sur Windows FR → parser `temps=`/`durée=`.
8. Mode Expert lent (5N+1 PowerShell) → un seul script batch.
9. Icône PNG RGB → RGBA.
10. Écriture bloquante du monitor pendant les métriques → verrou relâché avant l'I/O.
11. Oscillation failover → route `/32` épinglée sur le primaire + `decide()` pure 2/3. **Ne pas
    revenir à un ping par route par défaut.**
12. `-InterfaceMetric` ignoré → `-AutomaticMetric Disabled`.
13. Machine transformée en routeur → `-Forwarding Enabled` retiré.
14. Failover activable sans route testable → refus si IP/passerelle manquantes.
15. Nom/date de log faux → `chrono::Local`, chemin recalculé, minuit géré.
16. Traversée de chemin via `get_log_by_date` → date validée avant le chemin.
17. Instance unique cassée → plugin officiel, plus de lock file/PID.
18. Runtime async gelé → `spawn_blocking` + gestion du `JoinError`.
19. Statut par carte trompeur → sonde par carte via route épinglée.
20. `subnet_mask` avec `/24` → `prefix_to_mask` renvoie le masque seul.
21. Ping « réussi » sans latence → succès = exit 0 **et** latence parsée, FR/EN/cp850 testés.
22. `enable_adapter` par nom → `-InputObject`, pas `-InterfaceIndex`.
23. Réglages hors bornes → `validated()` au chargement et à la sauvegarde.
24. ZIP portable nommé avec la version précédente → nom dérivé du tag.
25. Artefacts macOS/Linux inutilisables → CI Windows uniquement, artefacts supprimés.
26. `Disable-NetAdapter` refuse `-InterfaceIndex` → `Get-NetAdapter -Name` + `-InputObject`.
    Vérifier les paramètres d'un cmdlet avant de l'utiliser.
27. Sondes « Déconnecté » sans élévation → repli `ping -S`, `degraded`/`status_known` ; le failover
    reste strict et ne décide pas sur une mesure dégradée.
28. X laisse croire à un plantage → premier clic : toast 4 s avant masquage dans le tray.
29. Manifeste UAC ignoré → `build.rs` inclut `app.manifest` verbatim via `append_rc_content`
    (release only), Common-Controls v6, espaces de noms DPI corrects, debug sans élévation. Vérifier
    `RT_MANIFEST` id 1 et l'absence de SxS 14001 ; log `Elevated`.
30. Montage USB automatique retiré (sans déclencheur fiable) → ne pas le réintroduire.
31. Badge qui clignote → hystérésis 2 échecs / 1 succès, « Vérification… » avant première mesure.
32. Sondes inutiles et WARN en boucle → seules les cartes avec passerelle valide ; log de la liste
    uniquement si la signature change.
33. Failover définitif sur le secondaire avec cible nom d'hôte → `resolve_ipv4` à l'activation,
    `probe_targets` figés, refus si pas d'IPv4.
34. Toast USB jamais affiché → `showToast` importé explicitement ; vérification REA.

## Backlog

1. Notifications Windows quand le failover bascule.
2. Autostart Windows.
3. CSP de production (actuellement `null`).
4. Tauri Updater.
5. Export/import des réglages.
6. Historique des métriques (SQLite).
7. Multi-langue FR/EN.
8. Crash reporting.
9. Permettre de changer la passerelle primaire ou la cible de sonde sans réactiver le failover.
10. Renommer `configure_load_balancing` (répartition de priorité, pas load balancing).

## Limites connues

- CSP désactivée ; les capacités Tauri restent larges (`core:default`, event listen/emit).
- Les tests couvrent la logique pure et les parseurs, pas l'IPC Tauri, l'UI ni les actions réseau
  réelles (élévation, table de routage).
- Le contrôle UAC inspecte l'exe release, pas les installeurs NSIS/MSI.
- Aucun run GitHub réel des nouveaux garde-fous au 2026-12-07 ; `pwsh` 7 et `mt.exe` du runner
  restent à confirmer.

## Conventions

- Rust : `anyhow::Result`, serde, modules privés par défaut ; changement de visibilité = accord
  explicite.
- Frontend : modules ES, `invoke` via `@tauri-apps/api/core`, CSS unique avec variables.
- Cargo package `duallink` ; identifiant Tauri `com.endymi0n74.duallink`.
- Historique des releases : `CHANGELOG.md` ; ne pas le recopier ici.
