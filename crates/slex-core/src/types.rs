use std::fmt;
use std::io::Cursor;
use std::sync::{Arc, OnceLock};

use base64::Engine as _;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};

/// Maximum allowed image width or height (16K pixels) to prevent OOM `DoS`.
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
/// Maximum allowed decoded RGBA8 image buffer size (128 MiB).
pub const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;

/// Monotonically increasing identifier for user-initiated operations (translation or OCR -> translation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RequestId(pub u64);

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Monotonically increasing attempt counter for a single provider within a `RequestId`.
/// Prevents overlapping `RetryProvider` calls from interleaving stream deltas or stale errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AttemptId(pub u64);

impl fmt::Display for AttemptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "attempt#{}", self.0)
    }
}

/// Supported translation languages.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    #[default]
    Auto,
    ZhCn,
    ZhTw,
    En,
    Ja,
    Ko,
    Fr,
    De,
    Es,
    Ru,
    Pt,
    It,
    Ar,
    Custom(String),
}

impl Language {
    /// Canonical BCP-47 / ISO code.
    pub const fn code(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::ZhCn => "zh-CN",
            Self::ZhTw => "zh-TW",
            Self::En => "en",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::Fr => "fr",
            Self::De => "de",
            Self::Es => "es",
            Self::Ru => "ru",
            Self::Pt => "pt",
            Self::It => "it",
            Self::Ar => "ar",
            Self::Custom(c) => c.as_str(),
        }
    }

    /// `DeepL` API language code (uppercase).
    pub const fn deepl_code(&self) -> &str {
        match self {
            Self::Auto => "AUTO",
            Self::ZhCn | Self::ZhTw => "ZH",
            Self::En => "EN",
            Self::Ja => "JA",
            Self::Ko => "KO",
            Self::Fr => "FR",
            Self::De => "DE",
            Self::Es => "ES",
            Self::Ru => "RU",
            Self::Pt => "PT",
            Self::It => "IT",
            Self::Ar => "AR",
            Self::Custom(c) => c.as_str(),
        }
    }

    /// Human-readable language name used in LLM translation prompts.
    pub const fn prompt_name(&self) -> &str {
        match self {
            Self::Auto => "the source language (auto-detected)",
            Self::ZhCn => "Simplified Chinese",
            Self::ZhTw => "Traditional Chinese",
            Self::En => "English",
            Self::Ja => "Japanese",
            Self::Ko => "Korean",
            Self::Fr => "French",
            Self::De => "German",
            Self::Es => "Spanish",
            Self::Ru => "Russian",
            Self::Pt => "Portuguese",
            Self::It => "Italian",
            Self::Ar => "Arabic",
            Self::Custom(c) => c.as_str(),
        }
    }

    /// Lightweight Unicode script heuristic used ONLY to infer target language when target is `Auto`.
    pub fn detect_heuristic(text: &str) -> Self {
        let mut cjk = 0usize;
        let mut kana = 0usize;
        let mut hangul = 0usize;
        let mut cyrillic = 0usize;
        let mut arabic = 0usize;
        let mut latin = 0usize;

        for ch in text.chars() {
            let cp = ch as u32;
            match cp {
                0x3040..=0x309F | 0x30A0..=0x30FF | 0x31F0..=0x31FF => kana += 1,
                0xAC00..=0xD7AF | 0x1100..=0x11FF => hangul += 1,
                0x4E00..=0x9FFF | 0x3400..=0x4DBF => cjk += 1,
                0x0400..=0x04FF => cyrillic += 1,
                0x0600..=0x06FF => arabic += 1,
                _ if ch.is_ascii_alphabetic() => latin += 1,
                _ => {}
            }
        }

        if kana > 0 {
            return Self::Ja;
        }
        if hangul > 0 && hangul >= cjk {
            return Self::Ko;
        }
        if cjk > 0 && cjk * 3 >= latin {
            return Self::ZhCn;
        }
        if cyrillic > latin && cyrillic > 0 {
            return Self::Ru;
        }
        if arabic > latin && arabic > 0 {
            return Self::Ar;
        }
        Self::En
    }

    /// Resolves `(effective_source, target)` for dispatching.
    ///
    /// Preserves `Language::Auto` for `effective_source` so translation engines can use their own
    /// superior language detection (e.g. distinguishing French/German/Spanish), while using the
    /// fast script heuristic only to decide the target language when `requested_target == Auto`.
    pub fn resolve_pair(
        requested_source: &Self,
        requested_target: &Self,
        primary_target: &Self,
        secondary_target: &Self,
        text: &str,
    ) -> (Self, Self) {
        let detected = match requested_source {
            Self::Auto => Self::detect_heuristic(text),
            other => other.clone(),
        };

        let target = match requested_target {
            Self::Auto => {
                if &detected == primary_target {
                    secondary_target.clone()
                } else {
                    primary_target.clone()
                }
            }
            other => other.clone(),
        };

        (requested_source.clone(), target)
    }
}

/// Axis-aligned pixel rectangle in image coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug)]
struct ImageDataInner {
    rgba: Vec<u8>,
    rgba_hash: OnceLock<[u8; 32]>,
}

/// Validated, reference-counted RGBA8 bitmap passed across capture, crop, and OCR layers.
///
/// Fields are private to enforce the invariant `rgba.len() == width * height * 4` and size caps.
/// Cloning is O(1) via `Arc`, and the `blake3` pixel digest is computed lazily at most once.
#[derive(Debug, Clone)]
pub struct ImageData {
    width: u32,
    height: u32,
    inner: Arc<ImageDataInner>,
}

impl PartialEq for ImageData {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && (Arc::ptr_eq(&self.inner, &other.inner) || self.inner.rgba == other.inner.rgba)
    }
}

impl Eq for ImageData {}

impl Serialize for ImageData {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut st = serializer.serialize_struct("ImageData", 3)?;
        st.serialize_field("width", &self.width)?;
        st.serialize_field("height", &self.height)?;
        st.serialize_field("rgba", &self.inner.rgba)?;
        st.end()
    }
}

impl<'de> Deserialize<'de> for ImageData {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawImage {
            width: u32,
            height: u32,
            rgba: Vec<u8>,
        }
        let raw = RawImage::deserialize(deserializer)?;
        Self::new_rgba(raw.width, raw.height, raw.rgba).map_err(serde::de::Error::custom)
    }
}

impl ImageData {
    /// Creates a validated RGBA8 bitmap, enforcing non-zero dimensions and memory bounds.
    pub fn new_rgba(width: u32, height: u32, rgba: Vec<u8>) -> CoreResult<Self> {
        if width == 0 || height == 0 {
            return Err(CoreError::InvalidImage(
                "image dimensions must be non-zero".into(),
            ));
        }
        if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
            return Err(CoreError::InvalidImage(format!(
                "image dimensions {width}x{height} exceed limit {MAX_IMAGE_DIMENSION}"
            )));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| CoreError::InvalidImage("image dimensions overflow".into()))?;
        if expected > MAX_IMAGE_BYTES {
            return Err(CoreError::InvalidImage(format!(
                "image buffer {expected} bytes exceeds limit {MAX_IMAGE_BYTES}"
            )));
        }
        if rgba.len() != expected {
            return Err(CoreError::InvalidImage(format!(
                "expected {expected} RGBA bytes for {width}x{height}, got {}",
                rgba.len()
            )));
        }
        Ok(Self {
            width,
            height,
            inner: Arc::new(ImageDataInner {
                rgba,
                rgba_hash: OnceLock::new(),
            }),
        })
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn rgba(&self) -> &[u8] {
        &self.inner.rgba
    }

    /// Returns the cached `blake3` digest of the raw RGBA8 pixel buffer (computed at most once).
    pub fn rgba_blake3_hash(&self) -> &[u8; 32] {
        self.inner
            .rgba_hash
            .get_or_init(|| *blake3::hash(&self.inner.rgba).as_bytes())
    }

    pub fn into_rgba(self) -> Vec<u8> {
        Arc::try_unwrap(self.inner).map_or_else(|arc| arc.rgba.clone(), |inner| inner.rgba)
    }

    /// Crops the image to `rect`, clamping bounds to the image extents.
    pub fn crop(&self, rect: Rect) -> CoreResult<Self> {
        if rect.width == 0 || rect.height == 0 {
            return Err(CoreError::InvalidImage(
                "crop region must have non-zero width and height".into(),
            ));
        }
        if rect.x >= self.width || rect.y >= self.height {
            return Err(CoreError::InvalidImage(format!(
                "crop origin ({}, {}) is outside {}x{} image",
                rect.x, rect.y, self.width, self.height
            )));
        }

        let max_w = self.width - rect.x;
        let max_h = self.height - rect.y;
        let crop_w = rect.width.min(max_w);
        let crop_h = rect.height.min(max_h);

        let src_stride = (self.width as usize) * 4;
        let row_bytes = (crop_w as usize) * 4;
        let x_offset = (rect.x as usize) * 4;
        let src = self.rgba();
        let mut out = Vec::with_capacity(row_bytes * (crop_h as usize));

        for row in 0..(crop_h as usize) {
            let src_start = ((rect.y as usize) + row) * src_stride + x_offset;
            out.extend_from_slice(&src[src_start..src_start + row_bytes]);
        }

        Self::new_rgba(crop_w, crop_h, out)
    }

    /// Encodes the RGBA8 bitmap as PNG bytes (using fast compression tuned for low-latency OCR uploads).
    pub fn to_png_bytes(&self) -> CoreResult<Vec<u8>> {
        let est_cap = ((self.width as usize).saturating_mul(self.height as usize) / 2).max(4096);
        let mut buf = Vec::with_capacity(est_cap);
        {
            let mut encoder = png::Encoder::new(&mut buf, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            encoder.set_filter(png::FilterType::Sub);
            let mut writer = encoder
                .write_header()
                .map_err(|e| CoreError::InvalidImage(format!("png header error: {e}")))?;
            writer
                .write_image_data(self.rgba())
                .map_err(|e| CoreError::InvalidImage(format!("png encode error: {e}")))?;
        }
        Ok(buf)
    }

    /// Decodes PNG bytes into an RGBA8 `ImageData`, enforcing strict memory and dimension caps.
    pub fn from_png_bytes(bytes: &[u8]) -> CoreResult<Self> {
        let limits = png::Limits {
            bytes: MAX_IMAGE_BYTES,
        };
        let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), limits);
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder
            .read_info()
            .map_err(|e| CoreError::InvalidImage(format!("png decode error: {e}")))?;

        let header = reader.info();
        if header.width == 0
            || header.height == 0
            || header.width > MAX_IMAGE_DIMENSION
            || header.height > MAX_IMAGE_DIMENSION
        {
            return Err(CoreError::InvalidImage(format!(
                "png dimensions {}x{} outside allowed bounds",
                header.width, header.height
            )));
        }

        // Validate final expanded RGBA8 byte size BEFORE allocating any frame buffers (e.g. 1bpp/grayscale PNG bombs).
        let final_rgba_bytes = (header.width as usize)
            .checked_mul(header.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| CoreError::InvalidImage("png RGBA dimensions overflow".into()))?;
        if final_rgba_bytes > MAX_IMAGE_BYTES {
            return Err(CoreError::InvalidImage(format!(
                "png expanded RGBA size {final_rgba_bytes} bytes exceeds limit {MAX_IMAGE_BYTES}"
            )));
        }

        let buf_size = reader.output_buffer_size();
        if buf_size > MAX_IMAGE_BYTES {
            return Err(CoreError::InvalidImage(format!(
                "png decoded frame {buf_size} bytes exceeds limit {MAX_IMAGE_BYTES}"
            )));
        }

        let mut raw = vec![0; buf_size];
        let info = reader
            .next_frame(&mut raw)
            .map_err(|e| CoreError::InvalidImage(format!("png frame error: {e}")))?;
        let frame_len = info.buffer_size();

        let rgba = match info.color_type {
            png::ColorType::Rgba => {
                raw.truncate(frame_len);
                raw
            }
            png::ColorType::Rgb => {
                let data = &raw[..frame_len];
                let mut out = vec![0u8; final_rgba_bytes];
                for (dst, chunk) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(data.as_chunks::<3>().0)
                {
                    *dst = [chunk[0], chunk[1], chunk[2], 255];
                }
                out
            }
            png::ColorType::Grayscale => {
                let data = &raw[..frame_len];
                let mut out = vec![0u8; final_rgba_bytes];
                for (dst, &g) in out.as_chunks_mut::<4>().0.iter_mut().zip(data.iter()) {
                    *dst = [g, g, g, 255];
                }
                out
            }
            png::ColorType::GrayscaleAlpha => {
                let data = &raw[..frame_len];
                let mut out = vec![0u8; final_rgba_bytes];
                for (dst, chunk) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(data.as_chunks::<2>().0)
                {
                    *dst = [chunk[0], chunk[0], chunk[0], chunk[1]];
                }
                out
            }
            other @ png::ColorType::Indexed => {
                return Err(CoreError::InvalidImage(format!(
                    "unsupported png color type: {other:?}"
                )));
            }
        };

        Self::new_rgba(info.width, info.height, rgba)
    }

    /// Encodes the bitmap as a `data:image/png;base64,...` URI (used by VLM OCR backends).
    pub fn to_png_base64_data_url(&self) -> CoreResult<String> {
        const PREFIX: &str = "data:image/png;base64,";
        let png_bytes = self.to_png_bytes()?;
        let encoded_len = png_bytes.len().div_ceil(3).saturating_mul(4);
        let mut out = String::with_capacity(PREFIX.len() + encoded_len);
        out.push_str(PREFIX);
        base64::engine::general_purpose::STANDARD.encode_string(&png_bytes, &mut out);
        Ok(out)
    }
}

/// Optional recognized text block with bounding box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrBlock {
    pub text: String,
    pub bounds: Option<Rect>,
}

/// Unified output of any OCR engine (system native or VLM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrResult {
    pub text: String,
    pub blocks: Vec<OcrBlock>,
    pub detected_language: Option<String>,
    pub latency_ms: u64,
}

/// Action taken once OCR completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OcrMode {
    /// Fill the main translation window with recognized text and immediately translate.
    #[default]
    TranslateAndShow,
    /// Silently copy recognized text to clipboard without triggering translation.
    SilentCopyToClipboard,
}

/// Symbology of a locally decoded QR code or 1D/2D barcode.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarcodeFormat {
    QrCode,
    MicroQrCode,
    DataMatrix,
    Aztec,
    Pdf417,
    Ean13,
    Ean8,
    UpcA,
    UpcE,
    Code128,
    Code39,
    Code93,
    Codabar,
    Itf,
    Other(String),
}

impl BarcodeFormat {
    /// Compact uppercase badge label for UI display.
    pub const fn label(&self) -> &str {
        match self {
            Self::QrCode => "QR",
            Self::MicroQrCode => "MICRO QR",
            Self::DataMatrix => "DATA MATRIX",
            Self::Aztec => "AZTEC",
            Self::Pdf417 => "PDF417",
            Self::Ean13 => "EAN-13",
            Self::Ean8 => "EAN-8",
            Self::UpcA => "UPC-A",
            Self::UpcE => "UPC-E",
            Self::Code128 => "CODE 128",
            Self::Code39 => "CODE 39",
            Self::Code93 => "CODE 93",
            Self::Codabar => "CODABAR",
            Self::Itf => "ITF",
            Self::Other(name) => name.as_str(),
        }
    }

    /// Returns `true` for 2D matrix symbologies (QR, Data Matrix, Aztec, PDF417).
    pub const fn is_2d(&self) -> bool {
        matches!(
            self,
            Self::QrCode | Self::MicroQrCode | Self::DataMatrix | Self::Aztec | Self::Pdf417
        )
    }
}

/// Parsed fields of a standard `WIFI:T:...;S:...;P:...;;` QR code payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiPayload {
    pub ssid: String,
    pub password: Option<String>,
    pub auth_type: Option<String>,
    pub hidden: bool,
}

/// A single QR code or barcode decoded from an OCR image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedCode {
    pub format: BarcodeFormat,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

/// Validates that `raw` is a single safe `http://` or `https://` URL and returns its canonical form.
///
/// Requires an explicit `://` authority delimiter and valid host while rejecting backslashes,
/// embedded credentials, whitespace, and control characters.
pub fn validate_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let has_explicit_scheme = trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if !has_explicit_scheme {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    parsed.host()?;
    Some(parsed.into())
}

impl DetectedCode {
    /// Returns a validated, canonical `http://` or `https://` URL if the payload is a single safe
    /// web URL.
    ///
    /// Rejects non-HTTP(S) schemes (e.g. `file://`, `javascript:`), missing `://` delimiters,
    /// backslashes, invalid authorities/ports, embedded credentials (`user:pass@host`),
    /// whitespace, and control characters so callers can safely hand the URL to the OS browser
    /// launcher.
    pub fn url(&self) -> Option<String> {
        validate_http_url(&self.content)
    }

    /// Parses standard `WIFI:` QR code payloads (e.g. `WIFI:T:WPA;S:MyNet;P:secret;;`).
    pub fn parse_wifi(&self) -> Option<WifiPayload> {
        let trimmed = self.content.trim();
        let prefix = trimmed.get(..5)?;
        if !prefix.eq_ignore_ascii_case("wifi:") {
            return None;
        }
        let rest = &trimmed[5..];

        let mut ssid: Option<String> = None;
        let mut password: Option<String> = None;
        let mut auth_type: Option<String> = None;
        let mut hidden = false;

        let mut token = String::new();
        let mut chars = rest.chars();
        let mut fields = Vec::new();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some(escaped @ ('\\' | ';' | ',' | ':' | '"')) => token.push(escaped),
                    Some(other) => {
                        // Preserve unrecognized escape sequences verbatim so credentials are never silently altered.
                        token.push('\\');
                        token.push(other);
                    }
                    None => {
                        token.push('\\');
                    }
                }
            } else if ch == ';' {
                fields.push(std::mem::take(&mut token));
            } else {
                token.push(ch);
            }
        }
        if !token.is_empty() {
            fields.push(token);
        }

        for field in fields {
            if field.is_empty() {
                continue;
            }
            let Some((key, val)) = field.split_once(':') else {
                continue;
            };
            match key {
                "S" | "s" if ssid.is_none() && !val.is_empty() => {
                    ssid = Some(val.to_string());
                }
                "P" | "p" if password.is_none() && !val.is_empty() => {
                    password = Some(val.to_string());
                }
                "T" | "t" if auth_type.is_none() && !val.is_empty() => {
                    auth_type = Some(val.to_string());
                }
                "H" | "h" => {
                    hidden = val.eq_ignore_ascii_case("true");
                }
                _ => {}
            }
        }

        Some(WifiPayload {
            ssid: ssid?,
            password,
            auth_type,
            hidden,
        })
    }
}
