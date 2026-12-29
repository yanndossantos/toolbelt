//! Repère visuel pendant l'enregistrement : le bureau hors zone est assombri
//! et la zone est entourée d'une bordure rouge.
//!
//! Deux fenêtres Win32 traversantes à la souris, découpées par une région :
//! elles ne couvrent AUCUN pixel de la zone filmée, elles n'apparaissent
//! donc pas dans la vidéo.

use std::sync::mpsc;
use std::thread::JoinHandle;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, CreateSolidBrush, DeleteObject, SetWindowRgn, RGN_DIFF,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, PostThreadMessageW, RegisterClassW, SetLayeredWindowAttributes, ShowWindow,
    LWA_ALPHA, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, WM_QUIT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::Region;

/// Épaisseur de la bordure, en pixels physiques.
const BORDER: i32 = 3;
/// Opacité de l'assombrissement (0 = invisible, 255 = noir).
const DIM_ALPHA: u8 = 115;

/// Espace entre la bordure et la pilule d'arrêt, en pixels physiques.
const GAP: i32 = 8;

/// Coin haut-gauche de la pilule d'arrêt, de taille `size`, pour la zone
/// filmée `region` sur l'écran `screen` (pixels physiques).
///
/// Ordre de préférence, toujours hors de la zone : au-dessus (alignée à
/// droite), en dessous, à droite, à gauche. Si rien ne tient (plein écran),
/// elle va dans le coin haut-droit de la zone. Elle ne sort jamais de l'écran.
pub fn indicator_position(region: Region, screen: Region, size: (i32, i32)) -> (i32, i32) {
    let (w, h) = size;
    let margin = BORDER + GAP;
    let (left, top) = (region.x, region.y);
    let (right, bottom) = (left + region.width as i32, top + region.height as i32);
    let (s_right, s_bottom) = (screen.x + screen.width as i32, screen.y + screen.height as i32);

    let (x, y) = if top - margin - h >= screen.y {
        (right - w, top - margin - h)
    } else if bottom + margin + h <= s_bottom {
        (right - w, bottom + margin)
    } else if right + margin + w <= s_right {
        (right + margin, top)
    } else if left - margin - w >= screen.x {
        (left - margin - w, top)
    } else {
        (right - w - GAP, top + GAP)
    };
    (
        x.min(s_right - w).max(screen.x),
        y.min(s_bottom - h).max(screen.y),
    )
}

/// Le cadre affiché ; il disparaît quand la valeur est libérée.
pub struct Frame {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Frame {
    /// `region` : la zone réellement filmée, en pixels écran.
    pub fn show(region: Region) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("rec-frame".into())
            .spawn(move || unsafe { run(region, tx) })
            .map_err(|e| format!("thread du cadre impossible : {e}"))?;
        let thread_id = rx.recv().map_err(|_| "thread du cadre arrêté".to_string())??;
        Ok(Self { thread_id, thread: Some(thread) })
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let posted =
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let (Ok(()), Some(thread)) = (posted, self.thread.take()) {
            let _ = thread.join();
        }
    }
}

/// Les fenêtres appartiennent au thread qui les crée : il les crée, pompe
/// leurs messages, puis les détruit à la réception de `WM_QUIT`.
unsafe fn run(region: Region, ready: mpsc::Sender<Result<u32, String>>) {
    // Coordonnées en pixels physiques, comme la région filmée.
    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

    let screen = (
        GetSystemMetrics(SM_XVIRTUALSCREEN),
        GetSystemMetrics(SM_YVIRTUALSCREEN),
        GetSystemMetrics(SM_CXVIRTUALSCREEN),
        GetSystemMetrics(SM_CYVIRTUALSCREEN),
    );
    let inner = (region.x, region.y, region.width as i32, region.height as i32);
    let outer = (
        inner.0 - BORDER,
        inner.1 - BORDER,
        inner.2 + 2 * BORDER,
        inner.3 + 2 * BORDER,
    );

    // Voile : tout le bureau moins la zone et sa bordure.
    let dim = window(w!("ToolbeltRecDim"), COLORREF(0), DIM_ALPHA, screen, outer);
    // Bordure : l'anneau autour de la zone (COLORREF = 0x00BBGGRR).
    let border = window(w!("ToolbeltRecBorder"), COLORREF(0x0030_3BE8), 255, outer, inner);

    let result = match (&dim, &border) {
        (Ok(_), Ok(_)) => Ok(GetCurrentThreadId()),
        (Err(e), _) | (_, Err(e)) => Err(e.clone()),
    };
    let ok = result.is_ok();
    let _ = ready.send(result);

    if ok {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    }
    for hwnd in [dim, border].into_iter().flatten() {
        let _ = DestroyWindow(hwnd);
    }
}

/// Crée et affiche une fenêtre unie couvrant `area` moins `hole`
/// (rectangles `(x, y, largeur, hauteur)` en coordonnées écran).
unsafe fn window(
    class: PCWSTR,
    color: COLORREF,
    alpha: u8,
    area: (i32, i32, i32, i32),
    hole: (i32, i32, i32, i32),
) -> Result<HWND, String> {
    let instance = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW : {e}"))?;
    // Au deuxième enregistrement la classe existe déjà : l'échec est normal,
    // et `CreateWindowExW` signale tout vrai problème.
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        hbrBackground: CreateSolidBrush(color),
        lpszClassName: class,
        ..Default::default()
    });
    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        class,
        PCWSTR::null(),
        WS_POPUP,
        area.0,
        area.1,
        area.2,
        area.3,
        None,
        None,
        instance,
        None,
    )
    .map_err(|e| format!("CreateWindowExW : {e}"))?;

    // La région est relative à la fenêtre.
    let (hx, hy) = (hole.0 - area.0, hole.1 - area.1);
    let shape = CreateRectRgn(0, 0, area.2, area.3);
    let cut = CreateRectRgn(hx, hy, hx + hole.2, hy + hole.3);
    CombineRgn(shape, shape, cut, RGN_DIFF);
    let _ = DeleteObject(cut);
    // Le système devient propriétaire de `shape`.
    SetWindowRgn(hwnd, shape, false);

    if let Err(e) = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA) {
        let _ = DestroyWindow(hwnd);
        return Err(format!("SetLayeredWindowAttributes : {e}"));
    }
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    Ok(hwnd)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Region {
        Region { x, y, width, height }
    }

    #[test]
    fn la_pilule_reste_hors_zone_et_dans_l_ecran() {
        let screen = rect(0, 0, 1920, 1080);
        let size = (196, 56);
        let at = |r| indicator_position(r, screen, size);
        // Au-dessus, alignée à droite.
        assert_eq!(at(rect(500, 300, 600, 400)), (904, 233));
        // Zone collée en haut : en dessous.
        assert_eq!(at(rect(500, 0, 600, 400)), (904, 411));
        // Toute la hauteur : à droite, puis à gauche.
        assert_eq!(at(rect(500, 0, 600, 1080)), (1111, 0));
        assert_eq!(at(rect(1000, 0, 920, 1080)), (793, 0));
        // Plein écran : dans le coin haut-droit.
        assert_eq!(at(rect(0, 0, 1920, 1080)), (1716, 8));
        // Zone étroite au bord gauche : pas de sortie d'écran.
        assert_eq!(at(rect(0, 300, 50, 50)), (0, 233));
    }

    #[test]
    fn ecran_secondaire_aux_coordonnees_negatives() {
        let screen = rect(-1920, -200, 1920, 1080);
        let pos = indicator_position(rect(-300, 100, 300, 200), screen, (196, 56));
        assert_eq!(pos, (-196, 33));
    }
}
