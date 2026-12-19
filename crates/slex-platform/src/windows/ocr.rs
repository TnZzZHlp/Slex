use std::time::Instant;

use slex_core::{ImageData, OcrBlock, OcrResult, Rect};
use windows::Globalization::Language as WinLanguage;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine as WinOcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::core::HSTRING;

use crate::error::{PlatformError, PlatformResult};
use crate::traits::NativeOcr;

pub struct WindowsNativeOcr;

impl NativeOcr for WindowsNativeOcr {
    fn engine_name(&self) -> &'static str {
        "Windows WinRT OCR"
    }

    fn recognize_sync(
        &self,
        image: &ImageData,
        language_hint: Option<&str>,
    ) -> PlatformResult<OcrResult> {
        let start = Instant::now();

        // Query WinRT OCR max dimension; fall back conservatively to 2600px (WinRT default) on failure.
        let max_dim = WinOcrEngine::MaxImageDimension().unwrap_or(2600);
        if image.width() > max_dim || image.height() > max_dim {
            return Err(PlatformError::OcrFailed(format!(
                "image {}x{} exceeds Windows WinRT OCR MaxImageDimension ({max_dim})",
                image.width(),
                image.height()
            )));
        }

        let engine = match language_hint.map(str::trim).filter(|s| !s.is_empty()) {
            Some(tag) => {
                let lang = WinLanguage::CreateLanguage(&HSTRING::from(tag)).map_err(|e| {
                    PlatformError::OcrFailed(format!("invalid language '{tag}': {e}"))
                })?;
                WinOcrEngine::TryCreateFromLanguage(&lang).map_err(|e| {
                    PlatformError::OcrFailed(format!("WinRT OCR unavailable for '{tag}': {e}"))
                })?
            }
            None => WinOcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
                PlatformError::OcrFailed(format!(
                    "WinRT OCR unavailable for user profile languages: {e}"
                ))
            })?,
        };

        // WinRT SoftwareBitmap prefers BGRA8; convert from RGBA8.
        let mut bgra = image.rgba().to_vec();
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }

        let buffer = CryptographicBuffer::CreateFromByteArray(&bgra)
            .map_err(|e| PlatformError::OcrFailed(format!("CreateFromByteArray failed: {e}")))?;

        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            image.width().cast_signed(),
            image.height().cast_signed(),
        )
        .map_err(|e| PlatformError::OcrFailed(format!("SoftwareBitmap creation failed: {e}")))?;

        let result = engine
            .RecognizeAsync(&bitmap)
            .map_err(|e| PlatformError::OcrFailed(format!("RecognizeAsync failed: {e}")))?
            .get()
            .map_err(|e| PlatformError::OcrFailed(format!("OCR await failed: {e}")))?;

        let lines = result
            .Lines()
            .map_err(|e| PlatformError::OcrFailed(format!("failed to read OCR lines: {e}")))?;

        let mut blocks = Vec::new();
        let mut joined_lines = Vec::new();

        for i in 0..lines.Size().unwrap_or(0) {
            if let Ok(line) = lines.GetAt(i)
                && let Ok(text) = line.Text()
            {
                let line_str = text.to_string();
                let bounds = line.Words().ok().and_then(|words| {
                    let count = words.Size().ok()?;
                    if count == 0 {
                        return None;
                    }
                    let mut min_x = f32::MAX;
                    let mut min_y = f32::MAX;
                    let mut max_x = 0.0f32;
                    let mut max_y = 0.0f32;
                    for w_idx in 0..count {
                        if let Ok(word) = words.GetAt(w_idx)
                            && let Ok(rect) = word.BoundingRect()
                        {
                            min_x = min_x.min(rect.X);
                            min_y = min_y.min(rect.Y);
                            max_x = max_x.max(rect.X + rect.Width);
                            max_y = max_y.max(rect.Y + rect.Height);
                        }
                    }
                    if min_x < max_x && min_y < max_y {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        Some(Rect {
                            x: min_x.max(0.0) as u32,
                            y: min_y.max(0.0) as u32,
                            width: (max_x - min_x).max(1.0) as u32,
                            height: (max_y - min_y).max(1.0) as u32,
                        })
                    } else {
                        None
                    }
                });

                joined_lines.push(line_str.clone());
                blocks.push(OcrBlock {
                    text: line_str,
                    bounds,
                });
            }
        }

        let full_text = if joined_lines.is_empty() {
            result.Text().map_or_default(|s| s.to_string())
        } else {
            joined_lines.join("\n")
        };

        Ok(OcrResult {
            text: full_text,
            blocks,
            detected_language: language_hint.map(ToString::to_string),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}
