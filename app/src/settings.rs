//! Réglages de l'utilisateur, gardés dans
//! `%APPDATA%\Toolbelt\settings.json`, et leur fenêtre.

use std::path::PathBuf;

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};
use toolbelt_recorder::RecorderSettings;
use windows::core::HSTRING;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
    FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

const WINDOW: &str = "settings";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub fps: u32,
    /// « bas », « moyen » ou « eleve ».
    pub quality: String,
    pub sound: bool,
    /// Compte à rebours en secondes.
    pub countdown: u32,
    /// `None` : dossier par défaut.
    pub video_dir: Option<PathBuf>,
    pub photo_dir: Option<PathBuf>,
    /// « Enregistrer » place aussi l'image dans le presse-papiers.
    pub copy_on_save: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fps: 30,
            quality: "moyen".into(),
            sound: true,
            countdown: 3,
            video_dir: None,
            photo_dir: None,
            copy_on_save: false,
        }
    }
}

impl Settings {
    pub fn video_dir(&self) -> PathBuf {
        self.video_dir.clone().unwrap_or_else(toolbelt_recorder::output_dir)
    }

    pub fn recorder(&self, audio: bool) -> RecorderSettings {
        let (crf, max_kbps) = match self.quality.as_str() {
            "bas" => (28, 4_000),
            "eleve" => (18, 16_000),
            _ => (23, 8_000),
        };
        RecorderSettings {
            fps: self.fps,
            crf,
            max_kbps,
            audio,
            output_dir: self.video_dir(),
            ..RecorderSettings::default()
        }
    }
}

fn file() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("Toolbelt").join("settings.json"))
}

/// Fichier absent ou illisible : valeurs par défaut.
pub fn load() -> Settings {
    let Some(text) = file().and_then(|f| std::fs::read_to_string(f).ok()) else {
        return Settings::default();
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        eprintln!("réglages illisibles, valeurs par défaut : {e}");
        Settings::default()
    })
}

pub fn photo_dir() -> Option<PathBuf> {
    load().photo_dir.or_else(crate::screenshot::output_dir)
}

/// Ce que la fenêtre affiche : les réglages et les dossiers réels.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    settings: Settings,
    video_path: String,
    photo_path: String,
}

#[tauri::command]
pub fn get_settings() -> View {
    let settings = load();
    View {
        video_path: settings.video_dir().display().to_string(),
        photo_path: photo_dir().unwrap_or_default().display().to_string(),
        settings,
    }
}

#[tauri::command]
pub fn set_settings(settings: Settings) -> Result<(), String> {
    let file = file().ok_or("APPDATA introuvable")?;
    let text = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    let dir = file.parent().ok_or("dossier invalide")?;
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&file, text))
        .map_err(|e| format!("réglages non enregistrés : {e}"))
}

/// Ouvre la fenêtre, ou la ramène devant. À appeler hors du thread
/// principal : y créer une fenêtre depuis un événement bloque Windows.
pub fn show_window(app: &tauri::AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window(WINDOW) {
        let _ = win.unminimize();
        let _ = win.show();
        return win.set_focus().map_err(|e| e.to_string());
    }
    // Fenêtre « possédée » par l'overlay : Windows la garde toujours devant
    // lui, même après un clic sur la capture.
    let overlay = app.get_webview_window(crate::OVERLAY).ok_or("overlay introuvable")?;
    WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::App("settings.html".into()))
        .owner(&overlay)
        .map_err(|e| format!("fenêtre des réglages : {e}"))?
        .title("Réglages Toolbelt")
        .inner_size(520.0, 720.0)
        .resizable(false)
        .center()
        .build()
        .map(|_| ())
        .map_err(|e| format!("fenêtre des réglages : {e}"))
}

#[tauri::command(async)]
pub fn open_settings(app: tauri::AppHandle) -> Result<(), String> {
    show_window(&app)
}

/// Sélecteur de dossier de Windows. `None` si l'utilisateur annule.
#[tauri::command(async)]
pub fn pick_folder(
    window: tauri::WebviewWindow,
    current: String,
) -> Result<Option<PathBuf>, String> {
    // Sans propriétaire, le dialogue s'ouvrirait derrière les réglages.
    let owner = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    // Le dialogue exige un thread COM « apartment » : on lui en donne un.
    std::thread::spawn(move || unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|e| e.to_string())?;
        let picked = dialog(HWND(owner as *mut _), &current).map_err(|e| format!("sélecteur de dossier : {e}"));
        CoUninitialize();
        picked
    })
    .join()
    .map_err(|_| "sélecteur de dossier interrompu".to_string())?
}

unsafe fn dialog(owner: HWND, current: &str) -> windows::core::Result<Option<PathBuf>> {
    let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
    dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
    // Dossier de départ : ignoré s'il n'existe pas encore.
    if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(current), None)
    {
        dialog.SetFolder(&item)?;
    }
    if dialog.Show(owner).is_err() {
        return Ok(None);
    }
    let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
    let path = name.to_string().ok().map(PathBuf::from);
    CoTaskMemFree(Some(name.0 as *const _));
    Ok(path)
}
