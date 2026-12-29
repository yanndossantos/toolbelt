//! Capture du mixage système par WASAPI loopback, vers un fichier WAV.
//!
//! ffmpeg ne sait pas faire de loopback sur Windows : on enregistre donc le
//! mix dans un WAV (temporaire) que `ffmpeg::mux` montera ensuite avec la
//! vidéo. Le format du mix (float 32 bits le plus souvent) est conservé tel
//! quel — ffmpeg le convertira en AAC au montage.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEXTENSIBLE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use crate::wav::{WavWriter, WaveFormat};

/// Une capture du mixage système en cours, vers `wav_path`.
///
/// Le thread de capture vit tant que `stop` n'est pas appelé. Les erreurs
/// survenues **après** le démarrage (périphérique débranché…) sont
/// conservées et rendues par `stop` — la vidéo, elle, continue.
pub struct Loopback {
    wav_path: PathBuf,
    stop: Arc<AtomicBool>,
    audio_error: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
    started_at: SystemTime,
}

impl Loopback {
    /// Démarre la capture et attend (5 s max) que la session soit prête.
    /// En cas d'échec, rien n'est laissé ouvert côté appelant.
    pub fn start(wav_path: PathBuf) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let audio_error = Arc::new(Mutex::new(None));

        let thread = {
            let stop = Arc::clone(&stop);
            let audio_error = Arc::clone(&audio_error);
            let path = wav_path.clone();
            std::thread::Builder::new()
                .name("loopback".into())
                .spawn(move || unsafe { run(path, stop, audio_error, tx) })
                .map_err(|e| format!("thread de capture impossible : {e}"))?
        };

        let started_at = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(started_at)) => started_at,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("la session audio n'a pas répondu en 5 s".to_string()),
        };

        Ok(Self { wav_path, stop, audio_error, thread: Some(thread), started_at })
    }

    /// Arrête la capture et ferme le WAV. Renvoie l'erreur audio éventuelle
    /// survenue pendant l'enregistrement (la vidéo n'est pas affectée).
    pub fn stop(self) -> Option<String> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread {
            let _ = thread.join();
        }
        self.audio_error.lock().ok().and_then(|mut slot| slot.take())
    }

    /// Heure murale correspondant au premier échantillon du WAV.
    pub fn started_at(&self) -> SystemTime {
        self.started_at
    }

    pub fn wav_path(&self) -> &Path {
        &self.wav_path
    }
}

/// Corps du thread : initialise COM, capture, déinitialise. Les erreurs
/// sont transmises par le canal `ready` (avant démarrage) ou déposées dans
/// `audio_error` (pendant).
unsafe fn run(
    wav_path: PathBuf,
    stop: Arc<AtomicBool>,
    audio_error: Arc<Mutex<Option<String>>>,
    ready: mpsc::Sender<Result<SystemTime, String>>,
) {
    // Chaque thread qui touche COM doit l'initialiser lui-même.
    let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
    if let Err(e) = hr.ok() {
        let _ = ready.send(Err(format!("CoInitializeEx : {e}")));
        return;
    }
    let result = capture(&wav_path, &stop, &ready);
    if let Err(e) = &result {
        if let Ok(mut slot) = audio_error.lock() {
            *slot = Some(e.clone());
        }
        // Remonter l'erreur par le canal : si le « prêt » n'a pas encore été
        // reçu, l'appelant ne voit qu'une déconnexion du thread et la vraie
        // cause serait perdue. Si le « prêt » a déjà été reçu (échec en cours
        // de session), l'envoi échoue silencieusement — l'erreur est déjà
        // dans audio_error, rendue par stop.
        let _ = ready.send(Err(e.clone()));
    }
    CoUninitialize();
}

unsafe fn capture(
    wav_path: &Path,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<SystemTime, String>>,
) -> Result<(), String> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        .map_err(|e| format!("IMMDeviceEnumerator : {e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eMultimedia)
        .map_err(|e| format!("sortie par défaut introuvable : {e}"))?;
    let client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("activation de IAudioClient : {e}"))?;

    let mix = client
        .GetMixFormat()
        .map_err(|e| format!("GetMixFormat : {e}"))?;
    // Mode partagé + flag loopback. Le tampon de 3 s évite les sous-lectures
    // si le thread est occupé un instant.
    let buffer_duration: i64 = 3 * 10_000_000; // 3 s en unités de 100 ns
    client
        .Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            buffer_duration,
            0,
            mix,
            None,
        )
        .map_err(|e| format!("Initialize : {e}"))?;

    // Le client de capture s'obtient depuis le client audio.
    let capture_client: IAudioCaptureClient = client
        .GetService()
        .map_err(|e| format!("GetService (IAudioCaptureClient) : {e}"))?;

    // Le mix est presque toujours au format WAVEFORMATEXTENSIBLE (tag
    // 0xFFFE) : le format concret est alors dans SubFormat.GUID. ffmpeg ne
    // sait pas lire les WAV « extensible », on le déroule donc en un tag
    // classique (1 = PCM, 3 = float IEEE) avant d'écrire l'en-tête.
    let raw_tag = (*mix).wFormatTag;
    let format_tag = if raw_tag == 0xFFFE {
        let ext = mix as *const WAVEFORMATEXTENSIBLE;
        match (*ext).SubFormat.data1 {
            1 => 1u16, // KSDATAFORMAT_SUBTYPE_PCM
            3 => 3u16, // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            other => {
                CoTaskMemFree(Some(mix as *const std::ffi::c_void));
                return Err(format!(
                    "format de mixage non géré (sous-format GUID {other:#010x})"
                ));
            }
        }
    } else {
        raw_tag
    };
    let format = WaveFormat {
        format_tag,
        channels: (*mix).nChannels,
        sample_rate: (*mix).nSamplesPerSec,
        block_align: (*mix).nBlockAlign,
        bits_per_sample: (*mix).wBitsPerSample,
    };
    // Le format du mix est alloué par le système : on le libère.
    CoTaskMemFree(Some(mix as *const std::ffi::c_void));

    // Formats que le WAV/ffmpeg acceptent sans ambiguïté.
    let known = (format.format_tag == 1) // PCM, toutes tailles
        || (format.format_tag == 3 && format.bits_per_sample == 32); // float 32
    if !known {
        return Err(format!(
            "format de mixage non géré (tag {}, {} bits)",
            format.format_tag, format.bits_per_sample
        ));
    }

    let mut wav = WavWriter::create(wav_path, format)
        .map_err(|e| format!("écriture du WAV impossible : {e}"))?;

    client.Start().map_err(|e| format!("Start : {e}"))?;
    // Le même instant sur deux horloges : QPC pour placer les paquets dans le
    // WAV, horloge système pour se caler sur les images de gdigrab.
    let origin = qpc_100ns();
    let _ = ready.send(Ok(SystemTime::now()));
    let rate = u64::from(format.sample_rate);
    // Nombre d'images audio écoulées depuis l'origine à l'instant `t`.
    let frames_at = |t: u64| t.saturating_sub(origin) * rate / 10_000_000;

    let block_align = format.block_align as usize;
    loop {
        let packets = match capture_client.GetNextPacketSize() {
            Ok(n) => n,
            Err(e) => {
                let _ = client.Stop();
                let _ = wav.finish();
                return Err(format!("GetNextPacketSize : {e}"));
            }
        };
        if packets == 0 {
            // On ne s'arrête qu'une fois le tampon vidé. Quand rien ne joue,
            // le loopback ne livre AUCUN paquet : les trous sont comblés
            // d'après l'horodatage du paquet suivant.
            if stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        let mut data: *mut u8 = std::ptr::null_mut();
        let mut frames: u32 = 0;
        let mut flags: u32 = 0;
        let mut position: u64 = 0; // heure QPC du paquet, unités de 100 ns
        if let Err(e) = capture_client.GetBuffer(
            &mut data,
            &mut frames,
            &mut flags,
            None,
            Some(&mut position),
        ) {
            let _ = client.Stop();
            let _ = wav.finish();
            return Err(format!("GetBuffer : {e}"));
        }
        if !data.is_null() && frames > 0 {
            let bytes = std::slice::from_raw_parts(data, frames as usize * block_align);
            let timed = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0;
            // Tolérance de 20 ms : la gigue normale ne doit rien insérer.
            let padded = match timed {
                true => wav.pad_to(frames_at(position), rate / 50),
                false => Ok(()),
            };
            let written = padded.and_then(|()| {
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    // Contenu du tampon à ignorer : c'est du silence.
                    wav.write_packets(&vec![0; bytes.len()])
                } else {
                    wav.write_packets(bytes)
                }
            });
            if let Err(e) = written {
                let _ = capture_client.ReleaseBuffer(frames);
                let _ = client.Stop();
                return Err(format!("écriture du WAV : {e}"));
            }
        }
        let _ = capture_client.ReleaseBuffer(frames);
    }

    let _ = client.Stop();
    // Silence final : sans lui, `-shortest` couperait la fin de la vidéo.
    wav.pad_to(frames_at(qpc_100ns()), 0)
        .map_err(|e| format!("écriture du WAV : {e}"))?;
    wav.finish().map_err(|e| format!("fermeture du WAV : {e}"))?;
    Ok(())
}

/// Compteur de performance converti en unités de 100 ns, la même base que
/// l'horodatage des paquets rendu par `GetBuffer`.
fn qpc_100ns() -> u64 {
    let (mut count, mut freq) = (0i64, 0i64);
    // Ces deux appels ne peuvent pas échouer depuis Windows XP.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (count as u128 * 10_000_000 / freq.max(1) as u128) as u64
}
