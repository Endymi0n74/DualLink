# Journal des versions — DualLink

Format inspiré de [Keep a Changelog](https://keepachangelog.com/fr/1.1.0/), versions selon
[SemVer](https://semver.org/lang/fr/). Fenêtre Windows uniquement.

## [1.3.8] — 2026-12-07

Fiabilité de la restauration et durcissement de l'outillage. Le comportement nominal est inchangé ;
les cas d'erreur sont désormais visibles et les métriques d'origine survivent à un quit ou à un
crash.

### Corrigé

- **Métriques d'origine perdues après un quit ou un crash** : journal write-ahead `routing.json`
  écrit avant tout apply, synchronisé sur disque (`sync_all` puis `MoveFileExW` avec écriture
  traversante), validé au chargement et jamais écrasé quand il est illisible. La restauration
  couvre disable, quit et démarrage ; une carte absente garde son entrée pour retenter, et le
  journal n'est supprimé qu'une fois toutes les interfaces restaurées.
- **Reprise au démarrage sur des métriques supposées** : `metrics_known` empêche toute capture
  quand la table n'a pas pu être lue ; un failover déjà basculé ne crée plus un journal avec
  100/10 comme valeurs d'origine. `routing_ready` et la bannière « Routage non prêt » rendent le
  blocage visible.
- **Écrasement des originales pendant un apply** : `apply_lock` sérialise enable, configure,
  disable et quit ; `enabled` et la couverture du journal sont revérifiés sous le verrou, et quit
  publie `is_failed_over=false` après restauration.
- **Détails Expert inventés après une lecture partielle** : `details_known` et champs `Option`
  distinguent l'inconnu de `0`/`false` ; gateway et IP sont conservés, l'UI affiche « N/A » et la
  reprise exige les deux métriques.
- **Sonde impossible traitée comme une panne** : `ProbeOutcome::Unmeasurable` suspend la décision,
  remet les compteurs à zéro et affiche « Sonde non mesurable » au lieu de basculer.
- **Passerelle primaire périmée** : `primary_gateway`, `primary_ip` et `probe_targets` sont relus
  à chaque refresh des cartes (30 s par défaut) et mis à jour en mémoire ; un changement DHCP, VPN
  ou DNS ne fige plus la sonde sur une ancienne passerelle.

### Modifié

- Commandes `configure_load_balancing` et `enable_auto_failover` : un adaptateur non-Tauri unique
  possède préflight, verrou, journal, validation, application et publication ; les wrappers
  `#[tauri::command]` se limitent à une expression de délégation, contrôlée par un test structurel.
- Monitor : la liste de cartes lue pour le tick est réutilisée au lieu d'un second appel
  PowerShell, ce qui réduit les processus lancés par intervalle.
- Tests Rust : 154 (48 `monitor`, 34 `network`, 4 `adb`, 4 `logger`, 44 `routing`, 20 `lib`), dont
  les parcours complets des adaptateurs, l'ordre journal/application, l'offload sur un autre
  ThreadId et les échecs préflight/journal.
- Frontend : ESLint 10 en mode contrôle, helpers de rendu Expert (`format.js`) couverts par quatre
  tests Node, bannières de routage non prêt et de sonde non mesurable.
- CI : lint JS, build Vite, `npm test` et `npm audit --omit=dev` avant les contrôles Rust ; la
  release conserve le contrôle UAC de l'exe.

### Vérifié

- `npm ci`, `check:versions`, `lint:js`, `build`, `npm test` (4/4) et `npm audit --omit=dev` (0).
- `cargo fmt --check`, `cargo clippy --all-targets --offline -- -D warnings`, 154 tests,
  `cargo build --offline`.
- Run CI master `47904496118` vert (2 min 08) ; run release `47904500750` vert, contrôle UAC et ZIP
  portable inclus, trois artefacts publiés (NSIS 2,30 Mio, MSI 3,41 Mio, ZIP portable 3,02 Mio) et
  release marquée *Latest*.

## [1.3.7] — 2026-12-07

Garde-fous de CI et documentation. **Aucun changement fonctionnel** : la sélection des sondes est
refactorée sans modifier le comportement, et deux tests couvrent les cas virtuel routable et non
routable.

### Ajouté

- Workflow `ci.yml` sur `push`/`pull_request` vers `master` : contrôle de version avant installation,
  `npm ci`, `cargo fmt --check`, `cargo clippy -D warnings` et 68 tests.
- `scripts/check-uac-manifest.ps1` : extraction de `RT_MANIFEST` avec `mt.exe`, vérification de
  `requireAdministrator` avant publication.

### Modifié

- Release : `npm ci` au lieu de `npm install`, composants `rustfmt`/`clippy`, formatage, tests hors
  ligne et contrôle UAC de l'exe après le build, avant la publication.
- Sélection des sondes : prédicat unique `probe_target`, sans changement de comportement ; deux tests
  couvrent les cartes virtuelles routables et non routables.
- `MEMORY.md` compacté (418 → 239 lignes) ; l'historique des releases et les preuves CI vivent dans
  `CHANGELOG.md`.

### Vérifié

- Run CI master `47809265511` vert : versions, fmt, clippy, 68 tests.
- 68 tests, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `npm run build`.
- Build release Windows et manifeste UAC (`requireAdministrator`) vérifiés localement.
- Run release `47810371333` réussi, trois artefacts publiés (NSIS 2,25 Mio, MSI 3,35 Mio, ZIP
  portable 2,96 Mio), release marquée *Latest*.

## [1.3.6] — 2026-12-07

Failover plus fiable après un redémarrage, sondes multi-cibles et cartes virtuelles reconnues par
Windows.

### Ajouté

- **Persistance du failover** : la configuration est écrite dans `settings.json` et l'état est
  réaligné au démarrage sur les métriques réellement en place. Un arrêt en pleine bascule ne
  repart plus en affichant « aucun failover » alors que le secondaire reste prioritaire.
- **Sondes multi-cibles** : la sonde du primaire teste 2 à 3 adresses (cible configurée complétée
  par des résolveurs publics), en ICMP puis en TCP 443 quand l'ICMP se tait. Une seule cible
  joignable suffit ; la bascule n'a lieu que si toutes échouent. Le bandeau affiche les cibles et
  le journal garde une ligne par transition.
- `Agents.md` : règle d'installation immuable (tout va sous `D:\codex`, rien sous `C:\` sans
  accord explicite).

### Modifié

- Les cartes virtuelles sont reconnues côté Rust par les champs `Virtual` et `HardwareInterface`
  de `Get-NetAdapter`, et non plus par les mots-clés du nom dans `ui.js` : un VPN nommé
  « Ethernet 2 » n'est plus proposé pour le mode appliqué, une carte physique nommée « Virtual
  Ethernet » le redevient.
- README FR/EN : « Load Balancing » décrit comme une répartition de priorité (une destination
  suit une seule interface), note sur l'élévation UAC, icônes de l'en-tête.

### Vérifié

- Run CI `47784968578` (tag `v1.3.6`) : build Windows réussi en 7 min 09, release en 15 s, trois
  artefacts publiés (NSIS 2,25 Mio, MSI 3,35 Mio, ZIP portable 2,95 Mio), release marquée *Latest*.
- 66 tests à la release, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, build
  Vite 26,62 kB à la release.

## [1.3.5] — 2026-10-29

Outillage de publication. **Aucun changement de code** : binaire fonctionnellement identique à la
v1.3.4.

### Modifié

- Workflow de release : `actions/checkout` et `actions/setup-node` en `v7`, `actions/upload-artifact`
  en `v7`, `actions/download-artifact` en `v8`, `softprops/action-gh-release` en `v3`. Toutes
  déclarent `using: node24`, ce qui supprime l'avertissement de dépréciation Node 20 sur les runners
  GitHub.
- Node du build porté de 20 à 24 (Node 20 en fin de vie depuis avril 2026) ; `vite@5.4.21` et
  `@tauri-apps/cli@2.12.2` déclarent une plage qui l'accepte.

### Vérifié

- Run CI `40898795301` (`workflow_dispatch` sur `master`) : build Windows réussi, `node v24.22.1`
  installé, plus aucune annotation `Node.js 20 is deprecated`.
- Run CI `40902420943` (tag `v1.3.5`) : les deux jobs passent, y compris `download-artifact@v8` et
  `action-gh-release@v3`, jamais exercés avant. `Node.js 20` compte 2 occurrences dans les logs de la
  v1.3.4 contre 0 dans ceux de la v1.3.5.
- 44 tests, build Vite 27,60 kB ; artefacts NSIS 2,36 Mio, MSI 3,52 Mio, ZIP portable 3,10 Mio.

## [1.3.4] — 2026-10-29

Documentation et outillage. **Aucun changement de code** : binaire fonctionnellement identique à
la v1.3.3.

### Modifié

- `CHANGELOG.md` créé, historique consolidé depuis la v1.2.0.
- README FR et EN : badge de version, lien vers le journal des versions, section Téléchargement
  alignée sur les trois artefacts réellement publiés.
- `Agents.md` : renommage de `kumo agent.md`.

### Retiré

- Releases et tags v1.3.2 et v1.3.3, remplacés par celles de la v1.3.4.

### Vérifié

- 44 tests, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, build Vite 27,60 kB.
- Run CI `40872170968` ; NSIS 2,36 Mio, MSI 3,52 Mio, ZIP portable 3,10 Mio.
- Corps de release : un lien relatif (`../blob/master/CHANGELOG.md`) ne résout pas sur GitHub ;
  utiliser l'URL absolue.

## [1.3.3] — 2026-10-26

### Corrigé

- **Failover bloqué sur le secondaire avec une cible de ping en nom d'hôte** : `route.exe` n'accepte
  qu'une IPv4 numérique, la pose de la route `/32` échouait à chaque tick et était traduite en
  « primaire injoignable ». La cible est résolue en IPv4 à l'activation (`probe_target`) et
  l'activation est refusée si aucune adresse n'existe.
- **Toast du partage USB jamais affiché** : `showToast` manquait dans l'import de `app.js`, l'appel
  restait une globale inexistante (`ReferenceError`).

### Modifié

- `settings.json` écrit dans un fichier temporaire puis renommé : un arrêt pendant l'écriture ne
  laisse plus un JSON tronqué remplacé silencieusement par les défauts.

### Vérifié

- 44 tests, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, build release Windows.
- Run CI `40287261678` ; NSIS 2,25 Mio, MSI 3,36 Mio, ZIP portable 2,96 Mio.

## [1.3.2] — 2026-10-20

### Ajouté

- **Partage USB du téléphone via ADB** : au branchement, la fonction USB du téléphone passe en
  `rndis` et la carte RNDIS apparaît seule. Réglages `adb_path` et `usb_tether_auto`, boutons
  « Tester ADB » et « Écran de partage ».

### Corrigé

- Processus sans délai maximal : un `Get-NetAdapter` bloqué pendant une ré-énumération USB gelait le
  monitor. Délais appliqués (PowerShell 20 s, ping/route 10 s, adb 15 s).

### Modifié

- README FR/EN : prérequis et limites du partage ADB, section Monitoring, onglets Interface et Logs
  à jour.

### Vérifié

- 41 tests, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, build release Windows.
- Cycle ADB testé sur POCO X7 : partage activé, ping à 0 % de perte.
- Run CI `39487390914` ; NSIS 2,35 Mio, MSI 3,51 Mio, ZIP portable 3,10 Mio.

## [1.3.1] — 2026-10-20

### Retiré

- Montage automatique du partage USB (v1.3.0) : Android seul décide d'exposer une carte RNDIS, le PC
  ne peut pas déclencher le partage, la fonctionnalité n'avait pas de déclencheur fiable.

### Modifié

- Cible de connectivité par défaut `1.1.1.1` : `8.8.8.8` perdait jusqu'à 100 % des paquets sur la
  ligne testée et faisait clignoter le badge.
- Badge avec hystérésis (2 échecs pour perdre l'état, 1 succès pour le reprendre), « Vérification… »
  avant la première mesure.
- Sondes limitées aux cartes ayant une passerelle IPv4 valide.
- Liste des cartes rafraîchie à chaud quand le matériel change.
- Journal : rendu uniquement si le fichier a grossi.

### Vérifié

- 36 tests, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, build release Windows.
- Run CI `39478984625` ; NSIS 2,32 Mio, MSI 3,46 Mio, ZIP portable 3,05 Mio.

## [1.3.0] — 2026-10-16

### Ajouté

- Montage automatique du partage USB du téléphone au branchement (retiré en v1.3.1).

### Modifié

- README FR/EN : ligne « Montage USB auto » ajoutée ; badges de version alignés.

### Vérifié

- Build release Windows ; artefacts NSIS 2,21 Mio et MSI 3,29 Mio.
- CI réussie, trois artefacts publiés (NSIS, MSI, ZIP portable).

## [1.2.3] — 2026-10-14

### Corrigé

- Métriques nominales rétablies lors d'une désactivation pendant une bascule, et à la sortie par le
  menu Quitter.

### Modifié

- README FR/EN et badges de version mis à jour.

### Vérifié

- 27/27 tests, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, build release.
- NSIS 2,21 Mio, MSI 3,29 Mio ; ZIP portable généré par la CI.
- Workflow CI réussi, trois artefacts téléchargeables.

## [1.2.2] — 2026-10-11

### Ajouté

- Bannière persistante quand l'application tourne sans droits administrateur.

### Corrigé

- Back-end durci : nettoyage des routes `/32` orphelines au démarrage, indicateur `degraded` et
  `status_known` (une sonde de repli ne simule plus une carte joignable), `ensure_elevated` avant
  toute cmdlet, pin/unpin de route via `route.exe` natif.

## [1.2.1] — 2026-10-11

### Corrigé

- Manifeste UAC réellement embarqué via `tauri-build` : l'élévation demandée n'était jamais
  appliquée, l'exe démarrait en `asInvoker`.
- Chaque paramètre `windowsSettings` placé dans son espace de noms enregistré, sans quoi tout le
  manifeste est rejeté (erreur SxS 14001 au démarrage).

## [1.2.0] — 2026-10-11

### Modifié

- Versions alignées (`package.json`, `Cargo.toml`, `tauri.conf.json`, `app.manifest`) et métadonnées
  de version réparées.

---

Versions antérieures : voir les [releases GitHub](https://github.com/Endymi0n74/DualLink/releases).
