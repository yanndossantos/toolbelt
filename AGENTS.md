# AGENTS.md — Toolbelt

Mémoire projet pour accélérer le travail futur. Les règles de comportement
générales (simplicité, changements chirurgicaux, conventions…) sont dans
`CLAUDE.md` — les lire d'abord. Ce fichier documente le projet lui-même.

## Vue d'ensemble

Boîte à outils Windows (icône dans la barre de notification) avec 4 fonctions :

1. **Luminosité DDC/CI** par écran (VCP 0x10)
2. **Sélection de la sortie audio** par défaut
3. **Mélangeur de volume par application** (+ volume master)
4. **Capture d'écran** : Win+Shift+X → overlay de sélection (zone ou fenêtre
   survolée) → PNG sur disque + toast de confirmation

Stack : **Tauri 2** (UI web) + crates Rust avec FFI Win32 **à la main**
(pas de `windows-rs` dans `ddc`/`capture`, mais `windows` 0.58 épinglé dans
`audio`/`app`). Pas de plugin Tauri : tous les appels système sont écrits en
FFI direct (voir « Conventions »).

## Structure du dépôt

```
Cargo.toml            workspace : crates/ddc, crates/audio, crates/capture,
                      probe, app. windows/windows-core épinglés en 0.58.
                      release : opt-level = "z" + LTO.
CLAUDE.md             règles de comportement (12 règles) — lire en premier.
README.md             documentation principale (en français).
crates/ddc/           DDC/CI : énumération écrans, VCP codes, FFI Win32
                      (sys.rs) + Dxva2. Handles écran invalidés au sleep/hotplug.
crates/audio/         sorties audio (IMMDeviceEnumerator), IPolicyConfig
                      (non documentée, vtable sensible), sessions par app,
                      icônes via SHGetFileInfoW.
crates/capture/       capture du bureau virtuel (BitBlt→GetDIBits), recadrage
                      en coordonnées ÉCRAN (origine peut être négative), PNG.
probe/                CLI de diagnostic (voir plus bas). Premier outil à lancer.
app/                  l'app Tauri.
  src/main.rs         ~1000 lignes : tray, flyout, commandes Tauri, toast,
                      capture, menu du tray. Le fichier le plus gros.
  src/ddc_worker.rs   thread DDC dédié : fusionne les commandes en attente
                      (transaction ~60 ms bloquante, une seule valeur gardée
                      par écran — seule la position finale compte).
  src/hotkey.rs       RegisterHotKey Win+Shift+X sur thread dédié avec sa
                      propre boucle GetMessageW (le hotkey est rattaché au
                      thread appelant, sans fenêtre).
  src/screenshot.rs   Pending (Mutex<Option<Screenshot>>) + HotkeyError.
  src/autostart.rs    démarrage auto via HKCU\...\Run, écriture registre
                      directe (pas de plugin).
  ui/                 frontend : index.html (flyout), overlay.html (capture,
                      ~950 lignes), toast.html, viewer.html.
  tauri.conf.json     withGlobalTauri: true, CSP null, AUCUNE capability ACL
                      déclarée → le toast est piloté par eval(), pas par
                      événements Tauri. Ne pas « corriger » sans raison.
install.ps1           build release + installation.
```

## Build & vérification

```powershell
cargo run -p toolbelt-app     # debug : la console reste ouverte
                              # (windows_subsystem="windows" seulement en release)
cargo test -p toolbelt-capture  # 4 tests purs (recadrage, coords écran)
cargo check --workspace       # voir « État de vérification » ci-dessous
```

Diagnostic matériel (à lancer **avant** de toucher au DDC ou l'audio) :

```powershell
cargo run -p probe                # diag complet
cargo run -p probe -- monitors    # écrans + luminosité
cargo run -p probe -- bench 0     # latence DDC de l'écran 0
cargo run -p probe -- caps 0      # chaîne de capacités MCCS
cargo run -p probe -- set 0 50    # régler luminosité
cargo run -p probe -- audio       # sorties audio
cargo run -p probe -- audio-set 1 # basculer la sortie par défaut
cargo run -p probe -- capture out.png
```

## Conventions du code (important)

- **Commentaires et messages en français.** Tout le projet est en français ;
  le nouveau code doit matcher.
- **FFI Win32 direct plutôt que plugins Tauri** : le comportement doit rester
  visible dans le code, et les erreurs Win32 doivent remonter jusqu'à l'UI
  avec leur code (affiché dans le flyout). C'est le motif répété dans
  `autostart.rs`, `hotkey.rs`, `policy_config.rs`. Ne pas introduire de
  plugin « parce que c'est plus court ».
- **Pas de gestion d'erreur pour scénarios impossibles** ; les erreurs
  remontent à l'interface, jamais silencieusement.
- Persister les périphériques audio par **ID** (`{0.0.0.00000000}.{guid}`),
  jamais par nom (les noms sont « Generic PnP Monitor »).
- Le nom de la valeur registre d'autostart (`VALUE_NAME`) et les IDs de
  fenêtre (`FLYOUT`, `OVERLAY`, `TOAST`, `VIEWER`, `TRAY`) sont structurels :
  les changer casse des états déjà posés.

## Décisions de conception non évidentes

- **Flyout jamais détruit** : masqué/seulement affiché. Le recréer à chaque
  clic coûte trop (webview) et perd l'état.
- **Menu du tray reconstruit au survol** (`TrayIconEvent::Enter`), jamais sur
  l'événement clic droit ; cooldown de 500 ms (`MENU_REBUILD_COOLDOWN`).
- **Capture avant sélection** : les pixels sont figés (`Pending`) avant que
  l'overlay ne s'affiche — l'overlay ne peut pas se photographier lui-même,
  et le recadrage se fait en mémoire. Le buffer fait ~25 Mo pour
  6000×1440 → remis à `None` dès validation/annulation.
- **`save_capture` n'emprunte pas puis consomme** : tant que l'écriture n'a
  pas réussi, le rectangle reste ajustable pour réessayer.
- **Overlay** : `DWMWA_TRANSITIONS_FORCEDISABLED` (pas de fade), capturable
  par aucun outil (il couvre le bureau virtuel entier).
- **Worker DDC** : l'UI émet une valeur par image de slider ; le worker vide
  sa file et ne garde que la dernière par écran.
- **Sessions audio regroupées par PID** (Chrome en ouvre une par onglet) ;
  réénumérer après un changement de sortie.
- **Polling 1 s du mélangeur seulement quand le flyout est ouvert.**

## Points fragiles (ne pas toucher sans comprendre)

1. **`IPolicyConfig`** (`crates/audio/src/policy_config.rs`) : interface COM
   non documentée. `SetDefaultEndpoint` est la 11e méthode → entrée 13 de la
   vtable. Les 10 méthodes stub au-dessus sont des bouchons obligatoires :
   **rien ajouter ni retirer au-dessus d'elles**. C'est LE point le plus
   fragile du projet.
2. **Handles DDC invalidés** au sleep/hotplug/màj pilote GPU. Pas encore de
   listener `WM_DISPLAYCHANGE`/`WM_POWERBROADCAST` → re-enumeration manuelle
   via `reload_monitors`.
3. **VCP 0x60** (contraste?) est une énumération, pas une grandeur ; HDR
   ignore VCP 0x10.
4. **Échelle multi-ÉCrans** : `save_capture` reçoit des pixels CSS de
   l'overlay ; un écran à DPI différent du principal peut fausser le
   calcul d'échelle (connu, non corrigé).
5. **Toast via `eval`** : aucune capability ACL déclarée dans
   `tauri.conf.json` — c'est volontaire, voir structure.
6. **`windows` épinglé 0.58** : les upgrades de majeure cassent
   `policy_config.rs` (vtable) et les bindings audio.

## État de vérification (vérifié le 2026-12-24, commit 75db1d1)

- `crates/ddc`, `probe`, `ddc_worker.rs`, `autostart.rs`, `icons.rs` :
  type-check hors Windows OK.
- `crates/capture` : 4 tests purs passent.
- `crates/audio` et `app/src/main.rs` : **jamais compilés hors Windows** —
  ne pas supposer qu'un `cargo check` global suffit comme preuve.
- `overlay.html` vérifié par rendu headless Edge avec `window.__TAURI__`
  stubbé.
- Arbre de travail propre, 4 commits, HEAD = « Add window capture mode ».

## Prochaines étapes (liste « Ensuite » du README)

1. Re-énumération auto au changement d'affichage / réveil (WM_DISPLAYCHANGE).
2. Vrais noms de monitors via `QueryDisplayConfig`.
3. `IAudioSessionNotification`/`IMMNotificationClient` pour supprimer le
   polling du mélangeur.
4. Meilleures icônes d'app via `SHGetFileInfoW`.
5. Redimensionnement clavier de la sélection (flèches) + Entrée pour valider.

## Git

- Langue des commits : anglais (impératif court), ex. « Add window capture mode ».
- Ne jamais commander de commit sans demande explicite.