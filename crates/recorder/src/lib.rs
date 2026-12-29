//! Enregistrement d'écran : vidéo gdigrab + audio WASAPI loopback, montés
//! en MP4 par ffmpeg.
//!
//! Le son ne peut pas être capturé directement par ffmpeg sur Windows : on
//! enregistre donc le mixage système dans un WAV (temporaire, à côté du
//! fichier final) que `mux` assemble ensuite avec la vidéo.

pub mod ffmpeg;
mod frame;
mod loopback;
mod wav;

use std::path::PathBuf;
use std::time::SystemTime;

pub use frame::indicator_position;
pub use ffmpeg::{find_ffmpeg, mux, spawn_video, stop_video, Region, Video};
pub use loopback::Loopback;

/// Paramètres d'enregistrement.
///
/// Pour l'instant ce sont des constantes (pas de menu de réglages), mais la
/// struct est déjà paramétrée : un futur menu n'aura qu'à la remplir.
#[derive(Debug, Clone)]
pub struct RecorderSettings {
    pub fps: u32,
    /// Constant de qualité x264 : plus bas = meilleur (18…28).
    pub crf: u8,
    /// Débit vidéo maximal, en kbit/s.
    pub max_kbps: u32,
    pub preset: &'static str,
    /// Capturer le son du système (loopback de la sortie par défaut).
    pub audio: bool,
    pub output_dir: PathBuf,
}

impl Default for RecorderSettings {
    fn default() -> Self {
        Self {
            fps: 30,
            crf: 23,
            max_kbps: 8_000,
            preset: "medium",
            audio: true,
            output_dir: output_dir(),
        }
    }
}

/// Dossier de destination : `%USERPROFILE%\Videos\Toolbelt Recordings`.
///
/// Même logique que les captures d'écran : la variable d'environnement
/// plutôt que COM ; le dossier est créé au démarrage d'un enregistrement.
pub fn output_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|profile| {
            PathBuf::from(profile)
                .join("Videos")
                .join("Toolbelt Recordings")
        })
        .unwrap_or_else(|| std::env::temp_dir().join("Toolbelt Recordings"))
}

/// Fin d'un enregistrement : le fichier final, l'erreur audio éventuelle
/// survenue pendant la session (la vidéo, elle, est intacte), et le
/// pre-roll mesuré (`None` sans mesure → pas de trim au montage).
pub struct RecordingEnd {
    pub output: PathBuf,
    pub audio_error: Option<String>,
    pub audio_offset: Option<f64>,
}

/// Un enregistrement en cours : processus ffmpeg + thread de capture audio.
pub struct Recording {
    video: Video,
    loopback: Option<Loopback>,
    video_path: PathBuf,
    final_path: PathBuf,
    ffmpeg: PathBuf,
    audio: bool,
    /// Heure murale du début de la capture audio (`None` sans audio).
    audio_start: Option<SystemTime>,
    /// Assombrissement et bordure autour de la zone (`None` si Windows a
    /// refusé les fenêtres : l'enregistrement continue sans repère).
    frame: Option<frame::Frame>,
}

impl Recording {
    /// Démarre l'enregistrement. `region` est dans les coordonnées du bureau
    /// virtuel (origine négative possible sur écran secondaire).
    ///
    /// L'audio démarre **avant** la vidéo : si la session loopback est
    /// impossible, rien n'est lancé et l'erreur remonte telle quelle.
    pub fn start(region: Region, settings: &RecorderSettings) -> Result<Self, String> {
        let ffmpeg = find_ffmpeg().ok_or_else(|| {
            "ffmpeg.exe introuvable : placez-le à côté de toolbelt.exe ou dans le PATH".to_string()
        })?;

        std::fs::create_dir_all(&settings.output_dir)
            .map_err(|e| format!("dossier de destination créé impossible : {e}"))?;

        let stamp = timestamp();
        let video_path = settings.output_dir.join(format!(".rec-{stamp}.tmp.mp4"));
        let final_path = settings.output_dir.join(format!("rec-{stamp}.mp4"));
        let (loopback, audio_start) = if settings.audio {
            let wav_path = settings.output_dir.join(format!(".rec-{stamp}.tmp.wav"));
            let lb = Loopback::start(wav_path)?;
            let started = lb.started_at();
            (Some(lb), Some(started))
        } else {
            (None, None)
        };

        let video = match spawn_video(
            &ffmpeg,
            region,
            &video_path,
            settings.fps,
            settings.crf,
            settings.max_kbps,
            settings.preset,
        ) {
            Ok(video) => video,
            Err(e) => {
                // La vidéo n'a pas démarré : on referme l'audio ouvert et on
                // supprime les temporaires déjà créés.
                if let Some(lb) = loopback {
                    let wav = lb.wav_path().to_path_buf();
                    lb.stop();
                    let _ = std::fs::remove_file(wav);
                }
                return Err(e);
            }
        };

        // La zone réellement filmée a des dimensions paires.
        let (width, height) = ffmpeg::even_dims(region.width, region.height);
        let frame = frame::Frame::show(Region { width, height, ..region })
            .map_err(|e| eprintln!("enregistrement : cadre non affiché : {e}"))
            .ok();

        Ok(Self {
            video,
            loopback,
            video_path,
            final_path,
            ffmpeg,
            audio: settings.audio,
            audio_start,
            frame,
        })
    }

    /// Arrête l'enregistrement et produit le MP4 final.
    ///
    /// Ordre : fermer l'audio d'abord (le WAV doit être complet), puis
    /// demander à ffmpeg de finaliser (`q`), puis monter. En cas d'échec,
    /// les temporaires sont supprimés et l'erreur remonte.
    pub fn stop(self) -> Result<RecordingEnd, String> {
        let Self {
            video,
            loopback,
            video_path,
            final_path,
            ffmpeg,
            audio,
            audio_start,
            frame,
        } = self;
        // Retiré dès la demande d'arrêt, sans attendre le montage.
        drop(frame);

        let wav_path = loopback.as_ref().map(|lb| lb.wav_path().to_path_buf());
        let audio_error = loopback.map(Loopback::stop).flatten();

        // ffmpeg peut être déjà mort de lui-même (offset invalide, disque
        // plein…) : l'erreur remonte, le fichier est de toute façon douteux.
        let first_frame = stop_video(video).map_err(|e| {
            cleanup(&video_path, wav_path.as_deref());
            e
        })?;

        // Pre-roll : écart entre le début de l'audio et la première image
        // capturée, retiré du WAV au montage. Pas de mesure = pas de trim.
        let audio_offset = match (audio_start, first_frame) {
            (Some(start), Some(frame)) => {
                let d = frame.duration_since(start).unwrap_or_default().as_secs_f64();
                Some(d)
            }
            _ => None,
        };

        let output = if audio {
            let wav = wav_path.expect("audio activé mais WAV absent");
            mux(&video_path, &wav, &final_path, &ffmpeg, audio_offset).map_err(|e| {
                cleanup(&video_path, Some(&wav));
                e
            })?;
            let _ = std::fs::remove_file(&wav);
            let _ = std::fs::remove_file(&video_path);
            final_path
        } else {
            // Sans audio, la vidéo est déjà un MP4 valide : simple renommage.
            std::fs::rename(&video_path, &final_path).map_err(|e| {
                cleanup(&video_path, None);
                format!("renommage du fichier : {e}")
            })?;
            final_path
        };

        Ok(RecordingEnd { output, audio_error, audio_offset })
    }
}

fn cleanup(video: &std::path::Path, wav: Option<&std::path::Path>) {
    let _ = std::fs::remove_file(video);
    if let Some(wav) = wav {
        let _ = std::fs::remove_file(wav);
    }
}

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Default)]
struct SYSTEMTIME {
    wYear: u16,
    wMonth: u16,
    wDayOfWeek: u16,
    wDay: u16,
    wHour: u16,
    wMinute: u16,
    wSecond: u16,
    wMilliseconds: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lpSystemTime: *mut SYSTEMTIME);
}

/// Horodatage local, même motif que les captures d'écran : six entiers via
/// Win32 plutôt qu'un crate de calendrier. Tri chronologique alphabétique.
fn timestamp() -> String {
    let mut t = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02}_{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}