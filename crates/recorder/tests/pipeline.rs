//! Test de bout en bout du pipeline d'enregistrement : vidéo gdigrab,
//! audio WASAPI loopback, montage MP4.
//!
//! Nécessite une session interactive, une sortie audio par défaut et
//! ffmpeg.exe trouvable (déposé à la racine du dépôt, à côté de
//! install.ps1). Sans ffmpeg, le test échoue avec un message explicite —
//! ce n'est pas un scénario à ignorer en silence.

use std::path::PathBuf;
use std::time::Duration;

use toolbelt_recorder::{Recording, RecorderSettings, Region};

/// ffmpeg.exe se trouve à la racine du dépôt (à côté de install.ps1), mais
/// le binaire de test vit dans target\debug\deps : on ajoute la racine au
/// PATH pour que `find_ffmpeg` le voie.
fn ensure_ffmpeg() {
    if toolbelt_recorder::find_ffmpeg().is_some() {
        return;
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    if !root.join(toolbelt_recorder::ffmpeg::FFMPEG_NAME).is_file() {
        panic!(
            "ffmpeg.exe introuvable : déposez-le à la racine du dépôt ({}) ou dans le PATH",
            root.display()
        );
    }
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{};{}", root.display(), path));
}

/// Enregistre 3 s du coin du bureau avec le son système, puis vérifie le
/// MP4 final et la disparition des temporaires.
#[test]
fn pipeline_enregistre_video_et_audio() {
    ensure_ffmpeg();

    let out_dir = std::env::temp_dir().join("toolbelt-recorder-test");
    let _ = std::fs::remove_dir_all(&out_dir);

    let settings = RecorderSettings {
        output_dir: out_dir.clone(),
        ..RecorderSettings::default()
    };

    // Coin haut-gauche du bureau virtuel : région petite, encodage rapide.
    let region = Region { x: 0, y: 0, width: 320, height: 240 };

    let recording = Recording::start(region, &settings).expect("démarrage de l'enregistrement");
    std::thread::sleep(Duration::from_secs(3));
    let end = recording.stop().expect("arrêt de l'enregistrement");

    assert!(end.output.exists(), "le MP4 final est absent");
    assert!(end.audio_offset.is_some(), "heure de la première image non lue");
    let size = std::fs::metadata(&end.output).unwrap().len();
    assert!(size > 0, "le MP4 final est vide");
    assert_eq!(end.audio_error, None, "erreur audio pendant la session");

    // Les temporaires (.rec-*.tmp.mp4 / .rec-*.tmp.wav) doivent avoir
    // disparu : seul le MP4 final reste dans le dossier.
    let restants: Vec<String> = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let temporaires: Vec<&String> = restants.iter().filter(|f| f.starts_with(".rec-")).collect();
    assert!(temporaires.is_empty(), "temporaires restants dans le dossier : {temporaires:?}");

    let _ = std::fs::remove_dir_all(&out_dir);
}