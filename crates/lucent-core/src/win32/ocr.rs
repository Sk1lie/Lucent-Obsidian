//! Offline OCR via Windows WinRT `Windows.Media.Ocr.OcrEngine`.
//!
//! Performance invariant: `OcrEngine` and `SoftwareBitmap` are created per request on a
//! short-lived worker thread and dropped immediately once recognition finishes (0 resident RAM).

use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrError {
    /// No Windows OCR language packs are installed on the machine.
    NoLanguagePack,
    /// Technical failure during bitmap creation or recognition.
    Failed(String),
}

impl std::fmt::Display for OcrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoLanguagePack => write!(f, "No Windows OCR language pack installed"),
            Self::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

/// Runs offline Windows OCR on a top-down 32-bit BGRA image buffer.
/// Prefers the user's profile languages, falling back to `AvailableRecognizerLanguages` (RU/EN first).
pub fn recognize_bgra(bgra: &[u8], width: u32, height: u32) -> Result<String, OcrError> {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if width == 0 || height == 0 || bgra.len() < expected {
        return Err(OcrError::Failed("empty or invalid image".into()));
    }

    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let res = recognize_inner(&bgra[..expected], width as i32, height as i32);
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
    res
}

fn create_engine() -> Result<OcrEngine, OcrError> {
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }
    let langs = OcrEngine::AvailableRecognizerLanguages().map_err(|_| OcrError::NoLanguagePack)?;
    let count = langs.Size().unwrap_or(0);
    if count == 0 {
        return Err(OcrError::NoLanguagePack);
    }
    let mut best: Option<Language> = None;
    let mut best_rank = 99u8;
    for i in 0..count {
        let Ok(lang) = langs.GetAt(i) else { continue };
        let tag = lang.LanguageTag().map(|s| s.to_string().to_ascii_lowercase()).unwrap_or_default();
        let rank = if tag.starts_with("ru") {
            0
        } else if tag.starts_with("en") {
            1
        } else {
            2
        };
        if rank < best_rank {
            best_rank = rank;
            best = Some(lang);
            if rank == 0 {
                break;
            }
        }
    }
    let lang = best.ok_or(OcrError::NoLanguagePack)?;
    OcrEngine::TryCreateFromLanguage(&lang).map_err(|_| OcrError::NoLanguagePack)
}

fn recognize_inner(bgra: &[u8], width: i32, height: i32) -> Result<String, OcrError> {
    let engine = create_engine()?;
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(4096) as i32;
    if width > max_dim || height > max_dim {
        return Err(OcrError::Failed(format!("region exceeds OCR max dimension ({max_dim}px)")));
    }

    let buf = CryptographicBuffer::CreateFromByteArray(bgra)
        .map_err(|e| OcrError::Failed(format!("CreateFromByteArray: {e}")))?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buf,
        BitmapPixelFormat::Bgra8,
        width,
        height,
    )
    .map_err(|e| OcrError::Failed(format!("CreateCopyFromBuffer: {e}")))?;

    let result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| OcrError::Failed(format!("RecognizeAsync: {e}")))?
        .join()
        .map_err(|e| OcrError::Failed(format!("RecognizeAsync::join: {e}")))?;

    let mut lines_out = Vec::new();
    if let Ok(lines) = result.Lines() {
        let n = lines.Size().unwrap_or(0);
        for i in 0..n {
            if let Ok(line) = lines.GetAt(i) {
                if let Ok(txt) = line.Text() {
                    let s = txt.to_string();
                    if !s.trim().is_empty() {
                        lines_out.push(s);
                    }
                }
            }
        }
    }
    if lines_out.is_empty() {
        let fallback = result.Text().map(|s| s.to_string()).unwrap_or_default();
        return Ok(fallback.trim().to_string());
    }
    Ok(lines_out.join("\n"))
}
