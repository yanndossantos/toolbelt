//! Écriture d'un fichier WAV PCM/float minimal.
//!
//! Le format est conservé tel quel (le mix WASAPI est du float 32 bits le
//! plus souvent) : ffmpeg sait lire les WAV float et les convertir en AAC
//! au montage. Aucune conversion n'est donc nécessaire ici, et le son
//! n'est pas dégradé avant l'encodage.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

/// Les champs du `WAVEFORMATEX` qui servent à écrire l'en-tête.
#[derive(Debug, Clone, Copy)]
pub struct WaveFormat {
    /// 1 = PCM, 3 = float IEEE (valeurs `wFormatTag` WAVEFORMATEX).
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    /// Octets par image (cadence) — `nBlockAlign`.
    pub block_align: u16,
    pub bits_per_sample: u16,
}

/// Écrivain WAV : en-tête complété à `finish()`, les données écrites au fil
/// de l'enregistrement. Un fichier inachevé (processus tué) reste lisible
/// tant que `finish()` n'a pas été appelé — l'en-tête porte alors une taille
/// à zéro, ce qui est sans intérêt ; d'où le `finish()` systématique dans
/// `Loopback::stop`.
pub struct WavWriter {
    file: File,
    format: WaveFormat,
    data_len: u64,
    finished: bool,
}

impl WavWriter {
    /// Crée le fichier et réserve l'emplacement de l'en-tête (44 octets).
    pub fn create(path: &Path, format: WaveFormat) -> io::Result<Self> {
        let mut file = File::create(path)?;
        file.write_all(&header(&format, 0))?;
        Ok(Self { file, format, data_len: 0, finished: false })
    }

    /// Ajoute un paquet d'échantillons tels quels (tels qu'écrits par
    /// `IAudioCaptureClient`, déjà alignés sur `block_align`).
    pub fn write_packets(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.finished {
            return Err(io::Error::new(io::ErrorKind::Other, "écrivain déjà terminé"));
        }
        self.file.write_all(bytes)?;
        self.data_len += bytes.len() as u64;
        Ok(())
    }

    /// Complète avec du silence jusqu'à l'image `target`, si le retard
    /// dépasse `tolerance` images. Sans cela, un trou dans la capture avance
    /// tout le son qui suit.
    pub fn pad_to(&mut self, target: u64, tolerance: u64) -> io::Result<()> {
        let align = u64::from(self.format.block_align);
        let missing = target.saturating_sub(self.data_len / align);
        if missing <= tolerance {
            return Ok(());
        }
        let zeros = [0u8; 4096];
        let mut left = missing * align;
        while left > 0 {
            let n = left.min(zeros.len() as u64) as usize;
            self.write_packets(&zeros[..n])?;
            left -= n as u64;
        }
        Ok(())
    }

    /// Réécrit l'en-tête avec la taille réelle des données.
    pub fn finish(mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&header(&self.format, self.data_len))?;
        self.file.flush()?;
        self.finished = true;
        Ok(())
    }
}

/// En-tête RIFF/WAVE de 44 octets : « fmt » (16 octets de données) + « data ».
fn header(format: &WaveFormat, data_len: u64) -> [u8; 44] {
    let mut h = [0u8; 44];
    let mut put = |at: usize, bytes: &[u8]| h[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"RIFF");
    // Taille du fichier moins les 8 octets de « RIFF » + taille :
    // 4 (WAVE) + 8+16 (fmt) + 8+data (taille réelle des données).
    let riff_len: u32 = 4 + 8 + 16 + 8 + data_len.min(u32::MAX as u64) as u32;
    put(4, &riff_len.to_le_bytes());
    put(8, b"WAVE");
    put(12, b"fmt ");
    // Taille du bloc « fmt » : 16 octets de données (tag…bits). Écrire autre
    // chose désynchronise l'analyse ffmpeg, qui avale une partie de « data ».
    put(16, &16u32.to_le_bytes());
    put(20, &format.format_tag.to_le_bytes());
    put(22, &format.channels.to_le_bytes());
    put(24, &format.sample_rate.to_le_bytes());
    put(28, &(format.sample_rate * format.block_align as u32).to_le_bytes());
    put(32, &format.block_align.to_le_bytes());
    put(34, &format.bits_per_sample.to_le_bytes());
    put(36, b"data");
    put(40, &(data_len.min(u32::MAX as u64) as u32).to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn les_trous_sont_combles_par_du_silence() {
        let path = std::env::temp_dir().join("toolbelt-wav-pad.wav");
        let format = WaveFormat {
            format_tag: 3,
            channels: 2,
            sample_rate: 48000,
            block_align: 8,
            bits_per_sample: 32,
        };
        let mut wav = WavWriter::create(&path, format).unwrap();
        wav.write_packets(&[1; 80]).unwrap(); // 10 images
        wav.pad_to(15, 5).unwrap(); // dans la tolérance : rien
        wav.pad_to(1000, 5).unwrap(); // trou : silence jusqu'à 1000
        wav.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(bytes.len(), 44 + 1000 * 8);
        assert!(bytes[44 + 80..].iter().all(|b| *b == 0));
    }

    #[test]
    fn entete_riff_valide() {
        let format = WaveFormat {
            format_tag: 3,
            channels: 2,
            sample_rate: 48000,
            block_align: 8,
            bits_per_sample: 32,
        };
        let h = header(&format, 1234);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..12], b"WAVE");
        assert_eq!(&h[12..16], b"fmt ");
        // Taille du bloc « fmt » : 16 octets de données pour un format classique.
        assert_eq!(u32::from_le_bytes(h[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(h[20..22].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 48000);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 1234);
    }
}