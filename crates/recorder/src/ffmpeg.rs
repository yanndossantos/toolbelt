//! Localisation et pilotage de ffmpeg.
//!
//! ffmpeg est un exécutable complet (~150 Mo) fourni avec l'application :
//! il est cherché d'abord à côté de l'exécutable, puis dans le PATH.
//! L'arrêt est gracieux — la commande `q` sur stdin — avec repli sur
//! `TerminateProcess` si ffmpeg ne rend pas la main.

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, PROCESS_TERMINATE,
};

/// Nom de l'exécutable, tel qu'attendu à côté de l'app ou dans le PATH.
pub const FFMPEG_NAME: &str = "ffmpeg.exe";

/// `CREATE_NO_WINDOW` : ffmpeg.exe est un exécutable de sous-système console.
/// Lancé depuis une app GUI (sous-système windows) sans ce drapeau, Windows
/// ouvre une fenêtre console — visible et inutile pendant l'enregistrement.
/// Ce drapeau la supprime.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Rectangle à capturer, dans les coordonnées du bureau virtuel
/// (l'origine peut être négative sur un écran secondaire à gauche/gauche-haut).
#[derive(Debug, Clone, Copy)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Processus ffmpeg de capture, avec sa stderr draine en continu.
///
/// ffmpeg écrit ses diagnostics sur stderr. Sans lecture, le pipe se remplit
/// et le vrai message d'erreur se perd — c'est exactement ce qui cachait
/// « width not divisible by 2 » derrière un simple code de sortie. Un thread
/// dédié lit jusqu'à la fermeture du pipe ; `stop_video` relit le tampon pour
/// composer l'erreur finale.
pub struct Video {
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Signal émis quand le thread de drainage a fini sa lecture.
    drained: mpsc::Receiver<()>,
}

/// Dimensions réellement demandées à gdigrab : paires, minimum 2.
///
/// yuv420p (le pix_fmt de libx264) exige des dimensions paires ; ffmpeg meurt
/// instantanément sur 501x301 (« width not divisible by 2 »). Or une
/// sélection à la souris a environ une chance sur deux de donner une
/// dimension impaire. On arrondit vers le pair inférieur : le pixel perdu est
/// invisible, l'impaire tuerait l'enregistrement dès la première image.
pub(crate) fn even_dims(width: u32, height: u32) -> (u32, u32) {
    (width.max(2) & !1, height.max(2) & !1)
}

/// Cherche ffmpeg : d'abord à côté de l'exécutable (cas de l'installation),
/// puis dans le PATH (cas du développement).
pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(FFMPEG_NAME);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(FFMPEG_NAME))
        .find(|candidate| candidate.is_file())
}

/// Lance la capture vidéo gdigrab. Le processus garde stdin ouvert : c'est
/// par là que `stop` lui demande de rendre la main proprement.
///
/// Le niveau de log `info` est nécessaire : ffmpeg y annonce l'heure de la
/// première image capturée (voir `first_frame_time`).
pub fn spawn_video(
    ffmpeg: &Path,
    region: Region,
    out_path: &Path,
    fps: u32,
    crf: u8,
    max_kbps: u32,
    preset: &str,
) -> Result<Video, String> {
    // gdigrab + yuv420p exigent des dimensions paires (voir `even_dims`).
    let (width, height) = even_dims(region.width, region.height);
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("info")
        .arg("-nostats")
        .arg("-y")
        .arg("-f")
        .arg("gdigrab")
        .arg("-framerate")
        .arg(fps.to_string())
        .arg("-offset_x")
        .arg(region.x.to_string())
        .arg("-offset_y")
        .arg(region.y.to_string())
        .arg("-video_size")
        .arg(format!("{width}x{height}"))
        .arg("-i")
        .arg("desktop")
        .arg("-c:v")
        .arg("libx264")
        .arg("-preset")
        .arg(preset)
        .arg("-crf")
        .arg(crf.to_string())
        .arg("-maxrate")
        .arg(format!("{max_kbps}k"))
        .arg("-bufsize")
        .arg(format!("{}k", max_kbps * 2))
        .arg("-pix_fmt")
        .arg("yuv420p");
    let mut child = cmd
        .arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("impossible de lancer ffmpeg : {e}"))?;

    // Drain de stderr dans un thread dédié : ne jamais laisser le pipe se
    // remplir, ne jamais perdre le diagnostic.
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    if let Some(mut pipe) = child.stderr.take() {
        let buf = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = pipe.read_to_end(&mut data);
            if let Ok(mut guard) = buf.lock() {
                *guard = data;
            }
            let _ = tx.send(());
        });
    } else {
        let _ = tx.send(());
    }

    Ok(Video { child, stderr, drained: rx })
}

/// Arrête ffmpeg proprement (commande `q`), puis tue le processus si rien
/// ne répond dans le délai imparti. Renvoie une erreur si ffmpeg a échoué,
/// avec la fin de sa stderr — sans elle, on ne voit qu'un code brut.
pub fn stop_video(video: Video) -> Result<Option<SystemTime>, String> {
    let Video { mut child, stderr, drained } = video;
    let pid = child.id();
    if let Some(mut stdin) = child.stdin.take() {
        // `q` demande à ffmpeg de finaliser le fichier ; l'écriture peut
        // échouer si le processus est déjà mort, ce qui est sans importance.
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
    }

    // `wait` consomme le processus : il doit être déplacé dans le thread.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });

    let status = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(format!("ffmpeg : {e}")),
        Err(_) => {
            // Rien au bout de 10 s : terminate. Le fichier risque d'être
            // inachevé — l'appelant le découvrira au montage. Le processus
            // tué ferme son pipe : le drain finit sa lecture, et le journal
            // s'ajoute à l'erreur comme pour un échec classique.
            terminate_process(pid);
            let _ = drained.recv_timeout(Duration::from_millis(500));
            return Err(format!(
                "ffmpeg n'a pas rendu la main en 10 s ; processus terminé de force{}",
                tail_of(&stderr)
            ));
        }
    };

    if status.success() {
        let _ = drained.recv_timeout(Duration::from_millis(500));
        let log = stderr.lock().map(|g| g.clone()).unwrap_or_default();
        return Ok(first_frame_time(&String::from_utf8_lossy(&log)));
    }

    // Le processus est mort, le pipe se vide tout seul : on laisse au drain
    // un court délai pour finir, puis on attache la fin du journal à
    // l'erreur. C'est le seul diagnostic disponible.
    let _ = drained.recv_timeout(Duration::from_millis(500));
    Err(format!(
        "ffmpeg s'est arrêté avec le code {}{}",
        status.code().unwrap_or(-1),
        tail_of(&stderr)
    ))
}

/// Heure murale de la première image capturée, lue dans le journal ffmpeg
/// (`Duration: N/A, start: 1766920000.123456, …`). gdigrab date chaque image
/// avec l'horloge système au moment de la capture : contrairement à la sortie
/// de l'encodeur, cette valeur ne dépend pas du retard de x264.
fn first_frame_time(log: &str) -> Option<SystemTime> {
    let value = log.split_once(" start: ")?.1.split(',').next()?;
    let secs: f64 = value.trim().parse().ok()?;
    Duration::try_from_secs_f64(secs).ok().map(|d| UNIX_EPOCH + d)
}

/// Fin du journal ffmpeg (six dernières lignes), préfixée d'un saut de ligne
/// si non vide. Le diagnostic utile est toujours à la fin.
fn tail_of(stderr: &Mutex<Vec<u8>>) -> String {
    let bytes = match stderr.lock() {
        Ok(guard) => guard.clone(),
        Err(_) => return String::new(),
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(6)..].join("\n");
    if tail.trim().is_empty() {
        return String::new();
    }
    format!("\n{tail}")
}

/// Tue un processus par son PID. Échec ignoré : l'appelant a déjà décidé
/// que l'attente était perdue.
fn terminate_process(pid: u32) {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, false, pid);
        if let Ok(handle) = handle {
            let _ = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
        }
    }
}

/// Monte la vidéo et le WAV en MP4 (vidéo recopiée, audio encodé AAC).
/// Renvoie la stderr de ffmpeg en cas d'échec — c'est le seul diagnostic.
///
/// `audio_offset` : décalage (secondes) à retirer du début du WAV. La
/// capture audio démarre avant la première image vidéo (lancement de ffmpeg
/// gdigrab), donc le WAV porte un « pre-roll » que `-shortest` ne rattrape
/// pas — l'audio sonne en avance d'autant. `Some(d)` avec d > epsilon place
/// `-ss d` avant l'entrée audio ; en deçà, on mute sans trim.
const MUX_TRIM_EPSILON_SECS: f64 = 0.05;

pub fn mux(
    video: &Path,
    audio: &Path,
    out_path: &Path,
    ffmpeg: &Path,
    audio_offset: Option<f64>,
) -> Result<(), String> {
    let trim = audio_offset.filter(|d| *d > MUX_TRIM_EPSILON_SECS);
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(video);
    if let Some(d) = trim {
        // `-ss` avant l'entrée audio = trim du début du WAV uniquement.
        cmd.arg("-ss")
            .arg(format!("{d:.3}"))
            .arg("-i")
            .arg(audio);
    } else {
        cmd.arg("-i").arg(audio);
    }
    let output = cmd
        .arg("-c:v")
        .arg("copy")
        .arg("-c:a")
        .arg("aac")
        .arg("-b:a")
        .arg("192k")
        .arg("-shortest")
        .arg(out_path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("impossible de lancer le montage : {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let mut stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if stderr.trim().is_empty() {
        stderr = String::from_utf8_lossy(&output.stdout).to_string();
    }
    Err(if stderr.trim().is_empty() {
        "le montage a échoué sans message".to_string()
    } else {
        stderr.trim().to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::{even_dims, first_frame_time};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn heure_de_la_premiere_image_lue_dans_le_journal() {
        let log = "Input #0, gdigrab, from 'desktop':\n  Duration: N/A, start: 1766920000.500000, bitrate: 1 kb/s\n";
        let t = first_frame_time(log).expect("heure présente");
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap(), Duration::from_millis(1_766_920_000_500));
        assert_eq!(first_frame_time("erreur sans heure"), None);
    }

    #[test]
    fn dimensions_impaies_arrondies_aux_paires() {
        // Le cas qui tuait ffmpeg : sélection à la souris, dimension paire
        // requise par yuv420p.
        assert_eq!(even_dims(501, 301), (500, 300));
        assert_eq!(even_dims(1920, 1081), (1920, 1080));
        assert_eq!(even_dims(3, 7), (2, 6));
    }

    #[test]
    fn dimensions_deja_paires_inchangees() {
        assert_eq!(even_dims(320, 240), (320, 240));
        assert_eq!(even_dims(2, 2), (2, 2));
    }

    #[test]
    fn dimensions_minimal_au_moins_deux() {
        // gdigrab refuse une dimension nulle : 1 pixel devient 2.
        assert_eq!(even_dims(1, 1), (2, 2));
        assert_eq!(even_dims(0, 3), (2, 2));
    }
}