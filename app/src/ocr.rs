//! Copie du texte d'une capture, avec la reconnaissance de texte de Windows
//! (hors ligne, langues installées sur la machine).

use arboard::Clipboard;
use base64::Engine;
use windows::Graphics::Imaging::BitmapDecoder;
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

/// Lit le texte de l'image, le place dans le presse-papiers et le renvoie.
/// Une image sans texte rend une chaîne vide et ne touche pas au
/// presse-papiers.
///
/// `async` : la reconnaissance bloque, hors du thread principal.
#[tauri::command(async)]
pub fn ocr_copy_text(png_data: String) -> Result<String, String> {
    let encoded = png_data
        .strip_prefix("data:image/png;base64,")
        .ok_or("format PNG invalide")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "données PNG invalides")?;
    let text = recognize(&bytes).map_err(|e| format!("reconnaissance de texte : {e}"))?;
    if !text.is_empty() {
        Clipboard::new()
            .and_then(|mut c| c.set_text(text.clone()))
            .map_err(|e| format!("presse-papiers : {e}"))?;
    }
    Ok(text)
}

fn recognize(png: &[u8]) -> windows::core::Result<String> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(png)?;
    writer.StoreAsync()?.get()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    let bitmap = BitmapDecoder::CreateAsync(&stream)?.get()?.GetSoftwareBitmapAsync()?.get()?;
    let result = OcrEngine::TryCreateFromUserProfileLanguages()?
        .RecognizeAsync(&bitmap)?
        .get()?;
    let mut lines = Vec::new();
    for line in result.Lines()? {
        lines.push(line.Text()?.to_string());
    }
    Ok(lines.join("\r\n"))
}
