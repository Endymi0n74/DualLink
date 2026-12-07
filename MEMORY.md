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

- **Version** : 1.3.8, release en préparation ; tag annoté `v1.3.8` à créer.
- **17 commandes Tauri** : cartes (`list_adapters`, `enable_adapter`, `disable_adapter`,
  `configure_load_balancing`), failover (`enable_auto_failover`, `disable_auto_failover`), réglages
  (`get_settings`, `save_settings`), USB (`arm_usb_tethering`, `open_tethering_screen`, `adb_status`),
  logs/version (`get_logs_if_changed`, `get_log_files`, `get_log_by_date`, `get_app_version`,
  `get_elevation_status`), expert (`get_all_adapter_details`).
- **Tests** : 154 unitaires Rust — 48 `monitor`, 34 `network`, 4 `adb`, 4 `logger`, 44 `routing`,
  20 `lib` ; 0 dans `main`, `proc`. Tous passent avec `cargo test --offline`. 4 tests Node du
  rendu Expert via `npm test`.
- **Taille** : src Rust 8 207 lignes (5 `main`, 75 `proc`, 201 `logger`, 393 `adb`, 1 864 `lib`,
  1 726 `network`, 2 232 `monitor`, 1 711 `routing`, tests inclus), frontend 1 348 lignes,
  config ESLint 48, scripts + CI 438.
- **Dépendances** : Tauri 2, `tauri-plugin-single-instance`, serde, serde_json, tokio (`rt`, `sync`,
  `time`), anyhow, chrono ; frontend `@tauri-apps/api` 2.12.3, CLI 2.12.2, Vite 5.4.21.
  Linter : ESLint 10.16, `@eslint/js` 10.0.1, `globals` 17.15 (dev).
- **Réglages par défaut** : intervalle 5 s, cible `1.1.1.1`, refresh adaptateurs 30 s,
  `usb_tether_auto=true`, `adb_path` vide (détection), failover désactivé.
- **Fenêtre** : 960×720, minimum 780×580, thème sombre. Logs dans
  `%LOCALAPPDATA%/DualLink/logs/AAAA-MM-JJ.log` ; réglages dans
  `%LOCALAPPDATA%/DualLink/settings.json` ; métriques d'origine dans
  `%LOCALAPPDATA%/DualLink/routing.json`.
- **CI** : publication sur tag `v*` ; `workflow_dispatch` pour un build manuel, mais le job de
  publication reste réservé aux tags. Contrôles sur `push`/`pull_request` vers `master`.
  Node 24 ; `check:versions`, `npm ci`, `lint:js`, `build`, `npm test`, `npm audit --omit=dev`,
  `fmt`, `clippy`, 154 tests Rust ; clippy sans avertissement. La release vérifie aussi le
  manifeste UAC de l'exe avec `mt.exe`.
- **Vérifications au 2026-12-07** : garde-fous locaux, CI master (`47809265511`) et release
  (`47810371333`) verts ; manifeste UAC contrôlé. CI locale du 2026-12-07 : `check:versions`,
  `npm ci`, `lint:js`, `build`, `npm audit --omit=dev`, `fmt`, `clippy`, 154 tests verts ; YAML
  parsé. Node 24.23.0 + npm 11.21.3 portables rejoués : `npm ci`, `lint:js`, `build`,
  `npm audit --omit=dev` (0) verts ; les runs GitHub de la v1.3.8 restent à consigner dans
  `CHANGELOG.md` après publication.
  Après les deux passes de détails, le journal write-ahead et le rendu Expert : `fmt --check`,
  `clippy -D warnings`, 154 tests Rust, `cargo build --offline`, `lint:js`, `build`, `npm test`
  (4/4) verts ; le journal synchronise son temporaire et utilise `MoveFileExW` avec écriture
  traversante, conserve tout journal inutilisable et refuse de l'écraser, et valide son contenu ;
  le test de rendu couvre aussi le HTML des champs
  Masque/DHCP/Métrique. Le script global extrait
  s'exécute et produit les quatre tableaux attendus ;
  une cmdlet rendue absente laisse son tableau vide et `sources` à faux. La seconde passe expose
  `details_known` : une lecture partielle ne remplace plus gateway/IP, et `restore_failover`
  exige les deux métriques. Le monitor réutilise la liste de cartes déjà lue. L'app n'a pas été
  lancée depuis ces changements ; aucun apply/quit/crash réel n'a été rejoué.
- **Write-ahead par cœur de commande (2026-12-07)** : `routing::configure_load_balancing_core`
  prend les closures préflight, lecture des détails, validation, écriture du journal, application
  et offload ; il exécute tout l'enchaînement dans une seule tâche bloquante. `routing::enable_auto_failover_core`
  prend les mêmes closures, exécute le préflight avant le verrou, puis lecture, validation et
  journal dans une tâche bloquante, attend l'application des métriques et retourne
  `EnableDetails` avec le guard du verrou. La validation configure vérifie la paire avant la
  relève du journal; la validation complète des métriques reste dans `ensure_snapshot_from`, ce
  qui conserve la réutilisation d'un journal déjà couvrant. La validation d'activation
  (`enable_details_for`) est une fonction pure testée pour carte absente, passerelle/IP manquante
  et cas valide. Chaque commande possède un adaptateur non-Tauri unique
  (`configure_load_balancing_adapter`, `enable_auto_failover_adapter`) qui possède le verrou, le
  journal par défaut (`JournalFn` + `routing::ensure_snapshot_from`), la validation,
  l'application et la publication ; l'activation porte aussi `probe_list`, `FailoverState` et
  la persistance. Les primitives sont injectées par `ConfigurePorts`/`EnablePorts` : `None`
  sélectionne la production, `Some` les fake tests. `EnablePreflight::run` porte le préflight
  DNS (élévation, résolution, message, log, offload). Les wrappers Tauri n'ont plus qu'une
  expression de délégation, sans `let`, log, validation, construction de journal/application ni
  état monitor ; le test nommé `wrappers_deleguent_exactement_aux_adaptateurs` compare le corps
  compact à l'appel exact et rejette toute instruction ajoutée, y compris une délégation suivie
  d'une séquence. Les tests exécutent les adaptateurs de bout en bout avec le `blocking` réel :
  appel du cœur (`mark_core_call`/`take_core_called`), journal écrit avant application sur le
  même ThreadId pour configure, écriture offloadée sur un ThreadId distinct pour l'activation,
  lecture puis validation des détails, guard tenu pendant `persist`, et échecs préflight
  (sans verrou), journal (sans application ni publication), détails invalides. `store_failover`,
  `failover_state_for` et `production_preflight_offload` ont leurs tests. Mutations finales
  rejouées et restaurées au hash : ordre écriture/application →
  `routing::tests::configure_ecrit_le_journal_avant_l_application` et
  `tests::command_configure_adapter_journal_et_application_meme_thread` ; offload retiré →
  `routing::tests::activation_offloade_avec_le_blocking_de_la_commande` et
  `tests::command_enable_adapter_offloade_ecriture_et_publie` ; lecture détails déplacée →
  `routing::tests::configure_core_possede_lecture_et_validation` et
  `tests::command_configure_adapter_journal_et_application_meme_thread` ; adaptateur sans cœur →
  `tests::command_configure_adapter_journal_et_application_meme_thread` ; wrapper appelant le
  cœur ou déléguant puis rejouant → `tests::wrappers_deleguent_exactement_aux_adaptateurs`.
  Limite exacte : le chemin `None` de production (réseau et écriture réelle de settings.json)
  n'est pas exécuté par les tests ; les attributs `#[tauri::command]`, l'IPC, `State`, l'élévation
  et la table Windows ne sont pas exécutés ; la délégation des wrappers reste une inspection de
  source stricte, pas une preuve comportementale, et la concurrence réelle du verrou/lancement
  complet de l'app ne sont pas couverts. Hashes finaux : `lib.rs`
  `cf2e9bf1ef09d133c8d4b2cd1cad236105d5097e17bd699e692df5f9474d922e`, `routing.rs`
  `7545ebb95067da7f84e54146b180ea67b2959347c7f60c000db598343254d1f5`, `monitor.rs`
  `c456fadd61d129a039afff2cb5a8161b41c78ff4130815d903e1b46857f9871f` (inchangé).
  `prepare_restore` lit strictement pour
  disable/quit avant de publier `enabled=false`, puis `PreparedRestore::restore` applique le
  snapshot déjà lu ; un journal inutilisable renvoie une erreur avant tout repli nominal.
  L'orchestration `restore_after_prepare` possède l'ordre lecture → publication → restauration →
  repli et est testée avec des closures injectées (erreur de lecture : rien n'est publié ni
  restauré). Le démarrage fait une seule lecture tolérante et restaure ce snapshot.
  `RoutingSnapshot::load()` reste la seule lecture publique ; `load_from` est `cfg(test)`, et
  `load_checked_from`/`prepare_restore_at` restent privés. 154 tests Rust, dont 44 `routing` et
  20 `lib` ; fmt/clippy/test/build verts ; commit et release v1.3.8.

## Structure

```text
src-tauri/src/   main, lib (commandes + setup), monitor (boucle, settings, failover, tests),
                 network (PowerShell, ping, routes, tests), routing (journal des métriques
                 d'origine, tests), adb, logger, proc (timeout/kill)
src-tauri/       Cargo.toml, build.rs, tauri.conf.json, app.manifest, capabilities, icons
src/             app.js, api.js, format.js, ui.js, styles.css
eslint.config.js  configuration ESLint plate (browser + scripts Node, check-only)
scripts/         check-versions.mjs (9 contrôles), expert-format.test.mjs, check-uac-manifest.ps1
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
- La désactivation, la sortie et le démarrage restaurent les métriques d'origine depuis
  `routing.json` (primaire + secondaire, `InterfaceMetric` + `AutomaticMetric`). Sans journal, les
  métriques nominales restent le repli. Désactivation passe `enabled=false` sous le verrou
  d'écriture ; `is_failed_over` et le journal sont lus sous `apply_lock`, et le monitor revérifie
  `enabled` avant de publier une bascule.
- Le journal est écrit AVANT tout apply, n'est jamais écrasé pour une autre paire, et ne conserve
  que les interfaces non restaurées (échecs et cartes absentes). Une carte absente est conservée
  pour retenter à son retour ; le journal n'est supprimé que lorsque tout est restauré. Un failover
  déjà actif au démarrage crée le journal s'il manque, sauf s'il est déjà basculé
  (`is_failed_over`) ou si la reprise n'a pas pu lire la table (`metrics_known=false`): les
  métriques en place ne sont alors pas forcément les originales. La politique
  conservation/réapparition/suppression est testée via `restore_with_at`.
- Un journal partiel n'est jamais restauré en succès: `from_details` exige `AutomaticMetric` connu
  et, s'il était désactivé, une métrique manuelle ; le script renvoie `UNKNOWN` et l'entrée reste
  dans le journal pour une inspection ou une nouvelle tentative.
- `apply_lock` sérialise l'apply du monitor (décision → publication → revert nominal) et les
  commandes enable/configure/disable/quit. Le monitor revérifie `enabled` et la couverture du
  journal sous ce verrou ; disable lit `was_failed_over` sous le même verrou et quit publie
  `is_failed_over=false` après restauration, pour qu'aucun repli nominal n'écrase les originales.
- `routing_ready` est publié à chaque tick: faux quand le failover est actif sans journal couvrant
  la paire. La bannière « Routage non prêt » rend le blocage visible au lieu d'afficher un
  failover armé.
- La restauration utilise l'ifIndex mais valide `InterfaceAlias`, puis se replie sur le nom ; `0`
  est une métrique valide (`$null -ne InterfaceMetric`), pas une lecture absente.
- Configuration persistée dans `settings.json` et réalignée au démarrage sur les métriques réelles.
  `primary_gateway`, `primary_ip` et `probe_targets` sont relus au refresh des cartes (30 s par
  défaut) et mis à jour en mémoire ; `persist_failover` les écrit au prochain disable.
- Sondes multi-cibles : 2 à 3 adresses, ICMP puis TCP 443, une cible joignable suffit. Route `/32`
  par cible, retirée après la mesure. `ProbeOutcome::Unmeasurable` (route impossible, passerelle
  absente) suspend la décision, remet les compteurs à zéro et publie `probe_measurable=false` ;
  l'UI affiche « Sonde non mesurable ». Le retour à une mesure est journalisé.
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
8. Mode Expert lent (5N+1 PowerShell) → deux passes : liste des cartes, puis quatre lectures
   globales jointes par ifIndex ; le monitor réutilise la liste déjà lue.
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
20. `subnet_mask` avec `/24` → `prefix_to_mask` renvoie le masque seul ; préfixe absent → `None`.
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
35. Métriques d'origine perdues après quit/crash → journal `routing.json` (metric + automatic),
    écrit avant apply, restauré au disable/quit/démarrage ; échecs conservés pour retenter.
36. Passerelle périmée et sonde impossible traitée comme panne → refresh gateway/IP/DNS au refresh,
    `ProbeOutcome::Unmeasurable` suspend la décision et `probe_measurable=false` est visible.
37. Disable/quit pendant un apply écrasait les originales → `apply_lock` partagé, re-check
    `enabled`/journal sous le verrou, revert nominal avant la restauration finale.
38. IfIndex réutilisé ou métrique 0 perdue → filtre `InterfaceAlias` + repli nom, `$null -ne`.
39. Apply priorité non élevé créait un journal fantôme → `ensure_elevated` avant toute écriture.
40. Failover repris sans journal figeait 100/10 comme originales → pas de création si
    `is_failed_over`; `routing_ready=false` et avertissement.
41. Repli nominal de disable/quit écrasait une restauration concurrente → `was_failed_over` lu
    sous `apply_lock`, quit publie `is_failed_over=false`.
42. Enable/configure hors verrou → `apply_lock` sur les quatre chemins (enable, configure,
    disable, quit).
43. Échec de création du journal au démarrage invisible → `routing_ready` publié chaque tick et
    bannière dédiée.
44. Reprise au démarrage avec lecture en échec puis relecture réussie figeait 100/10 → drapeau
    `metrics_known` + `can_capture_startup`; aucune capture si la table n'a pas été lue.
45. Journal partiel (`automatic=false` sans métrique, ou automaticité inconnue) restauré comme
    succès sans reposer la valeur → `from_details` refuse, script `UNKNOWN`, journal conservé.
46. Détails réseau inventés après un échec (`routing_metric=0`, `dhcp=false`, masque `/24`) →
    deux passes, `details_known`, champs `Option`, UI « N/A », gateway/IP conservés sur lecture
    partielle, reprise exigeant les deux métriques, tests de ligne absente.
47. Rendu Expert non couvert (`/24`, `false`, `0` pour l'inconnu) → `formatMask`/`formatDhcp`/
    `formatMetric` et champs HTML purs, `npm test` (4 tests) et étape CI.
48. Journal write-ahead non durable ou écrasé après lecture impossible → `sync_all` + move
    write-through, `load_checked` bloque l'apply et le repli nominal, journal inutilisable
    conservé, index dupliqués refusés, validation du contenu, tests d'ordre, de sauvegarde en
    échec et de journal illisible.
49. Carte absente au quit perdait ses métriques d'origine → entrées absentes conservées, journal
    supprimé seulement après restauration complète, test de réapparition au lancement suivant.

## Backlog

1. Notifications Windows quand le failover bascule.
2. Autostart Windows.
3. CSP de production (actuellement `null`).
4. Tauri Updater.
5. Export/import des réglages.
6. Historique des métriques (SQLite).
7. Multi-langue FR/EN.
8. Crash reporting.
9. Permettre de forcer manuellement une passerelle primaire (le refresh automatique suit DHCP,
   VPN et DNS, mais ne remplace pas un choix explicite).
10. Renommer `configure_load_balancing` (répartition de priorité, pas load balancing).

## Limites connues

- CSP désactivée ; les capacités Tauri restent larges (`core:default`, event listen/emit).
- Les tests couvrent la logique pure et les parseurs, pas l'IPC Tauri, l'UI ni les actions réseau
  réelles (élévation, table de routage).
- La restauration réelle (`routing.json` → `Set-NetIPInterface`) n'a pas été exécutée sous Windows
  élevé dans cette passe : le script est testé, pas l'écriture dans la table de routage.
- Le journal est propre à la machine et n'est pas migré ; un fichier corrompu ou invalide est
  conservé et bloque les nouvelles applications jusqu'à intervention (inspection/suppression).
- Une carte absente conserve son entrée pour retenter, mais peut bloquer une nouvelle application
  de la même paire jusqu'à son retour ou la suppression manuelle du journal ; pas encore d'action
  d'abandon explicite dans l'UI.
- Le mode priorité n'est restauré qu'à la sortie ou au redémarrage, pas encore au clic « Individuel »
  (cycle de vie des modes : lot 2b).
- Si la création du journal au démarrage échoue (détails indisponibles, paire incompatible), le
  monitor bloque toute bascule, `routing_ready` passe à faux et la bannière l'affiche ; pas de
  retry automatique, il faut désactiver puis réactiver le failover.
- Le protocole `apply_lock` n'est pas exercé par un test de concurrence réel (seuls les helpers
  purs le sont) ; l'ordre est vérifié par revue, pas par une app élevée. Le verrou d'enable est
  pris après le préflight (élévation + résolution DNS) mais avant la lecture qui alimente le
  journal, puis rendu au wrapper pour couvrir la publication de l'état.
- Le cycle enable/disable/quit reste réparti entre `routing.rs`, `lib.rs` et `monitor.rs`; le
  coordinateur unique (`AppliedRouting`) reste réservé au lot C.
- Le contrôle UAC inspecte l'exe release, pas les installeurs NSIS/MSI.
- Aucun run GitHub réel des nouveaux garde-fous au 2026-12-07 ; `pwsh` 7 et `mt.exe` du runner
  restent à confirmer. Le job CI n'a pas tourné : Node 24.23/npm 11.21 ont été rejoués en local,
  pas `windows-latest`.
- `npm ci` signale 3 vulnérabilités dev (Vite 5/esbuild), hors `npm audit --omit=dev` (0).

## Conventions

- Rust : `anyhow::Result`, serde, modules privés par défaut ; changement de visibilité = accord
  explicite.
- Frontend : modules ES, `invoke` via `@tauri-apps/api/core`, CSS unique avec variables.
- Cargo package `duallink` ; identifiant Tauri `com.endymi0n74.duallink`.
- Historique des releases : `CHANGELOG.md` ; ne pas le recopier ici.
