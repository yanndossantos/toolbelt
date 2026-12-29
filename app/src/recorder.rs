//! Enregistrement d'écran : commandes Tauri et état partagé.
//!
//! L'état tient dans `RecordingState`, même motif que `Pending` pour les
//! captures : `None` hors session, l'enregistrement en cours pendant la
//! session. Le hotkey et le menu du tray s'en servent pour décider s'il
//! faut arrêter ou ouvrir le sélecteur de mode.

use std::sync::Mutex;

use tauri::Manager;
use toolbelt_recorder::{Recording, Region};

use crate::screenshot::Pending;

/// L'enregistrement en cours, `None` hors session.
#[derive(Default)]
pub struct RecordingState(pub Mutex<Option<Recording>>);

/// Fin d'un arrêt réussi, sérialisée pour le frontend.
#[derive(serde::Serialize)]
pub struct StopResult {
    pub output: String,
    pub audio_error: Option<String>,
    /// Pre-roll mesuré entre le début de l'audio et la première image
    /// (`None` si le veilleur n'a rien observé → pas de trim).
    pub audio_offset: Option<f64>,
}

/// Dimensions de la carte d'erreur : plus grande que la pilule, car un
/// message ffmpeg complet (code de sortie + fin du journal) ne tient pas
/// dans 196×56. Retours à la ligne gérés par la page (pre-wrap + défilement).
const REC_ERROR_W: f64 = 460.0;
const REC_ERROR_H: f64 = 148.0;

/// Démarre l'enregistrement sur la région sélectionnée dans l'overlay.
///
/// Coordonnées CSS de l'overlay, exactement comme `save_capture` : le
/// facteur d'échelle les ramène en pixels physiques, l'origine du bureau
/// virtuel en coordonnées écran. L'échec laisse la sélection ajustable :
/// le buffer figé n'est libéré qu'après un démarrage réussi.
///
/// `async` sur une fonction synchrone : la macro route l'appel sur le
/// pool de threads synchrones — le thread principal reste libre.
#[tauri::command(async)]
pub fn begin_recording(
    app: tauri::AppHandle,
    pending: tauri::State<Pending>,
    state: tauri::State<RecordingState>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    audio: bool,
) -> Result<(), String> {
    let (origin_x, origin_y, scale) = {
        let guard = pending
            .0
            .lock()
            .map_err(|_| "état de capture corrompu".to_string())?;
        let shot = guard.as_ref().ok_or("aucune capture en attente")?;
        let win = app
            .get_webview_window(crate::OVERLAY)
            .ok_or("overlay introuvable")?;
        (shot.origin_x, shot.origin_y, win.scale_factor().unwrap_or(1.0))
    };

    let region = Region {
        x: origin_x + (x * scale).round() as i32,
        y: origin_y + (y * scale).round() as i32,
        width: (w * scale).round().max(1.0) as u32,
        height: (h * scale).round().max(1.0) as u32,
    };

    // La fenêtre des réglages n'a pas à figurer dans la vidéo.
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.close();
    }
    let settings = crate::settings::load().recorder(audio);
    let rec = Recording::start(region, &settings)?;

    if let Ok(mut guard) = state.0.lock() {
        *guard = Some(rec);
    }
    // La sélection a servi : buffer libéré, overlay masqué, indicateur
    // affiché. Le menu du tray porte désormais « Arrêter l'enregistrement ».
    if let Ok(mut guard) = pending.0.lock() {
        *guard = None;
    }
    crate::close_overlay(&app);
    show_rec_indicator(&app, region);
    crate::refresh_tray_menu(&app, true);

    Ok(())
}

/// Arrête l'enregistrement en cours (bouton de l'indicateur).
///
/// `async` : le mux peut bloquer quelques secondes, hors du thread principal.
#[tauri::command(async)]
pub fn stop_recording(
    app: tauri::AppHandle,
    state: tauri::State<RecordingState>,
) -> Result<StopResult, String> {
    let rec = {
        let mut guard = state
            .0
            .lock()
            .map_err(|_| "état d'enregistrement corrompu".to_string())?;
        guard.take()
    };
    let Some(rec) = rec else {
        return Err("aucun enregistrement en cours".to_string());
    };
    finish_recording(app, rec)
}

/// Arrête l'enregistrement depuis le hotkey ou le menu du tray.
///
/// Appelé hors du thread principal (le hotkey a le sien, le menu du tray
/// aussi) : `stop` peut bloquer quelques secondes pendant le mux, ce qui
/// est tolérable hors de l'UI mais pas dedans. En cas d'échec,
/// `finish_recording` affiche déjà la carte d'erreur — pas de double
/// remontée ici.
pub fn stop_recording_now(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<RecordingState>() else {
        return;
    };
    let rec = {
        let Ok(mut guard) = state.0.lock() else {
            return;
        };
        guard.take()
    };
    if let Some(rec) = rec {
        let _ = finish_recording(app.clone(), rec);
    }
}

/// Ferme la carte d'erreur (bouton « Fermer » de la page).
#[tauri::command]
pub fn close_rec_indicator(app: tauri::AppHandle) {
    hide_rec_indicator(&app);
}

/// Arrête, monte le MP4, referme l'indicateur et confirme.
///
/// En cas d'échec, la carte d'erreur s'affiche à la place de l'indicateur
/// (même fenêtre, redimensionnée) : le message ffmpeg complet doit rester
/// lisible, jamais une pilule tronquée. Le menu du tray est rafraîchi dans
/// les deux cas — « Arrêter l'enregistrement » ne doit pas survivre à un
/// arrêt terminé, réussi ou non.
fn finish_recording(app: tauri::AppHandle, rec: Recording) -> Result<StopResult, String> {
    let end = match rec.stop() {
        Ok(end) => end,
        Err(e) => {
            show_rec_error(&app, &e);
            crate::refresh_tray_menu(&app, true);
            return Err(e);
        }
    };
    hide_rec_indicator(&app);
    crate::show_recording_toast(&app, &end.output, None);
    if let Some(e) = &end.audio_error {
        // La vidéo est intacte ; le son a échoué en cours de route.
        eprintln!("enregistrement : erreur audio : {e}");
    }
    crate::refresh_tray_menu(&app, true);
    Ok(StopResult {
        output: end.output.to_string_lossy().into_owned(),
        audio_error: end.audio_error,
        audio_offset: end.audio_offset,
    })
}

/// Positionne la fenêtre REC_INDICATOR en haut à droite de l'écran
/// principal, à la taille indiquée (logique → physique).
///
/// `inner_size` du builder est logique, mais `set_size`/`set_position` du
/// runtime travaillent en pixels physiques : la conversion se fait ici, une
/// seule fois. L'ancien calcul lisait `inner_size()` (déjà physique) et
/// remultiplicait par l'échelle — correct seulement à 100 %.
fn place_rec_window(win: &tauri::WebviewWindow, w_logical: f64, h_logical: f64) {
    let scale = win.scale_factor().unwrap_or(1.0);
    let w = (w_logical * scale).round() as u32;
    let h = (h_logical * scale).round() as u32;
    let _ = win.set_size(tauri::PhysicalSize::new(w, h));
    if let Ok(Some(monitor)) = win.primary_monitor() {
        let ms = monitor.size();
        let mp = monitor.position();
        let x = mp.x as f64 + ms.width as f64 - w as f64 - 16.0 * scale;
        let y = mp.y as f64 + 16.0 * scale;
        let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
    }
}

/// Place la pilule près du coin haut-droit de la zone filmée, sans sortir
/// de l'écran qui porte ce coin (voir `indicator_position`).
fn place_near_region(win: &tauri::WebviewWindow, region: Region) {
    let monitors = win.available_monitors().unwrap_or_default();
    let bounds = |m: &tauri::Monitor| Region {
        x: m.position().x,
        y: m.position().y,
        width: m.size().width,
        height: m.size().height,
    };
    // Écran qui contient le pixel haut-droit de la zone.
    let (cx, cy) = (region.x + region.width as i32 - 1, region.y);
    let found = monitors.iter().find(|m| {
        let b = bounds(m);
        cx >= b.x && cx < b.x + b.width as i32 && cy >= b.y && cy < b.y + b.height as i32
    });
    let Some(monitor) = found.or_else(|| monitors.first()) else {
        return;
    };
    let scale = monitor.scale_factor();
    let w = (crate::REC_INDICATOR_W * scale).round() as i32;
    let h = (crate::REC_INDICATOR_H * scale).round() as i32;
    let (x, y) = toolbelt_recorder::indicator_position(region, bounds(monitor), (w, h));
    let position = tauri::PhysicalPosition::new(x, y);
    // Déplacer d'abord : changer d'écran peut changer l'échelle, donc la
    // taille. On redimensionne ensuite, puis on repositionne.
    let _ = win.set_position(position);
    let _ = win.set_size(tauri::PhysicalSize::new(w as u32, h as u32));
    let _ = win.set_position(position);
}

/// Affiche l'indicateur flottant (bouton d'arrêt + durée).
pub fn show_rec_indicator(app: &tauri::AppHandle, region: Region) {
    let Some(win) = app.get_webview_window(crate::REC_INDICATOR) else {
        return;
    };
    let _ = app.run_on_main_thread(move || {
        // Remet aussi la taille de la pilule après une carte d'erreur.
        place_near_region(&win, region);
        let _ = win.show();
        // Le voile de l'enregistrement est lui aussi « toujours au-dessus » :
        // on réapplique le drapeau pour repasser la pilule devant lui.
        let _ = win.set_always_on_top(false);
        let _ = win.set_always_on_top(true);
        // Le minuteur démarre à l'affichage, pas au chargement : la page
        // est gardée en vie et cachée entre deux sessions. `startTimer`
        // remet aussi la page en mode enregistrement.
        let _ = win.eval("window.startTimer()");
    });
}

/// Affiche la carte d'erreur à la place de l'indicateur : fenêtre
/// redimensionnée, message ffmpeg complet (retours à la ligne compris),
/// bouton « Fermer ». Appelé depuis n'importe quel thread.
pub fn show_rec_error(app: &tauri::AppHandle, msg: &str) {
    let Some(win) = app.get_webview_window(crate::REC_INDICATOR) else {
        return;
    };
    let msg = msg.to_string();
    let _ = app.run_on_main_thread(move || {
        place_rec_window(&win, REC_ERROR_W, REC_ERROR_H);
        let _ = win.show();
        // Échappement JSON : le message contient des retours à la ligne et
        // des guillemets venus de stderr de ffmpeg.
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = win.eval(&format!("window.showRecError({json})"));
        }
    });
}

/// Masque l'indicateur. La taille sera de toute façon remise à la pilule au
/// prochain `show_rec_indicator` — inutile de la restaurer ici.
pub fn hide_rec_indicator(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window(crate::REC_INDICATOR) {
        let _ = win.hide();
    }
}