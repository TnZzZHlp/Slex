use std::sync::Arc;

use async_trait::async_trait;
use slex_core::{CoreError, CoreResult, ImageData, OcrEngine, OcrResult, Rect};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::error::PlatformResult;

/// Captured screen frame in RGBA8 format with virtual desktop coordinates.
#[derive(Debug, Clone)]
pub struct ScreenFrame {
    pub image: ImageData,
    pub origin_x: i32,
    pub origin_y: i32,
    pub scale_factor: f32,
}

/// Capability 1: OS-native screen frame capture.
pub trait ScreenCapture: Send + Sync {
    /// Captures the primary display.
    fn capture_primary_screen(&self) -> PlatformResult<ScreenFrame>;

    /// Captures the full virtual desktop (all displays).
    fn capture_virtual_desktop(&self) -> PlatformResult<ScreenFrame>;

    /// Captures and crops a specific region relative to the virtual desktop.
    fn capture_region(&self, rect: Rect) -> PlatformResult<ImageData> {
        let frame = self.capture_virtual_desktop()?;
        Ok(frame.image.crop(rect)?)
    }
}

/// Capability 2: OS-native OCR (Windows `WinRT` / macOS Vision, zero embedded models).
pub trait NativeOcr: Send + Sync {
    fn engine_name(&self) -> &'static str;

    fn recognize_sync(
        &self,
        image: &ImageData,
        language_hint: Option<&str>,
    ) -> PlatformResult<OcrResult>;
}

/// Capability 3: Clipboard read/write & selection text capture (划词取词).
pub trait ClipboardAndSelection: Send + Sync {
    fn read_text(&self) -> PlatformResult<Option<String>>;
    fn write_text(&self, text: &str) -> PlatformResult<()>;
    fn read_image(&self) -> PlatformResult<Option<ImageData>>;

    /// Captures the currently selected text from the active foreground application
    /// (save-clipboard -> Ctrl+C/Cmd+C -> poll sequence -> guarded restore-clipboard).
    fn capture_selection(&self) -> PlatformResult<Option<String>>;
}

/// Capability 4: Foreground fullscreen application detection.
pub trait FullscreenDetector: Send + Sync {
    /// Returns `true` when another application currently occupies the foreground in fullscreen
    /// (e.g. exclusive fullscreen game, borderless fullscreen video/game, or presentation mode).
    /// Implementations should return `false` for the desktop shell itself and for Slex's own windows.
    fn is_foreground_fullscreen(&self) -> bool;
}

/// Capability 5: OS-native per-user auto-start on login.
pub trait AutoStart: Send + Sync {
    /// Returns `true` when the current platform supports managing auto-start.
    fn is_supported(&self) -> bool;

    /// Queries the live OS state to determine whether auto-start is currently enabled.
    fn is_enabled(&self) -> PlatformResult<bool>;

    /// Enables or disables per-user auto-start pointing to the current executable.
    fn set_enabled(&self, enabled: bool) -> PlatformResult<()>;
}

/// Bridges a synchronous `NativeOcr` implementation into `slex_core::OcrEngine`
/// by offloading recognition onto Tokio's blocking thread pool with bounded concurrency (1).
pub struct NativeOcrAdapter {
    inner: Arc<dyn NativeOcr>,
    default_language_hint: Option<String>,
    concurrency_limit: Arc<Semaphore>,
}

impl NativeOcrAdapter {
    pub fn new(inner: Arc<dyn NativeOcr>, default_language_hint: Option<String>) -> Self {
        Self {
            inner,
            default_language_hint,
            concurrency_limit: Arc::new(Semaphore::new(1)),
        }
    }
}

#[async_trait]
impl OcrEngine for NativeOcrAdapter {
    fn id(&self) -> &'static str {
        "system_native_ocr"
    }

    fn name(&self) -> &str {
        self.inner.engine_name()
    }

    async fn recognize(
        &self,
        image: &ImageData,
        language_hint: Option<&str>,
        cancel: CancellationToken,
    ) -> CoreResult<OcrResult> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        // Serialize native OS OCR calls to avoid piling up unbounded blocking threads.
        let permit = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = Arc::clone(&self.concurrency_limit).acquire_owned() => {
                res.map_err(|_| CoreError::Ocr("native OCR semaphore closed".into()))?
            }
        };

        let inner = Arc::clone(&self.inner);
        let img = image.clone();
        let hint = language_hint
            .map(ToString::to_string)
            .or_else(|| self.default_language_hint.clone());

        let handle = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            inner.recognize_sync(&img, hint.as_deref())
        });

        tokio::select! {
            () = cancel.cancelled() => Err(CoreError::Cancelled),
            joined = handle => {
                let res = joined.map_err(|e| CoreError::Ocr(format!("ocr task join error: {e}")))?;
                res.map_err(|e| CoreError::Ocr(e.to_string()))
            }
        }
    }
}

/// Bundled platform capabilities passed to the App / backend bootstrapper.
#[derive(Clone)]
pub struct PlatformServices {
    pub capture: Arc<dyn ScreenCapture>,
    pub ocr: Arc<dyn NativeOcr>,
    pub clipboard: Arc<dyn ClipboardAndSelection>,
    pub fullscreen: Arc<dyn FullscreenDetector>,
    pub autostart: Arc<dyn AutoStart>,
}

impl PlatformServices {
    /// Adapts this platform's native OCR into a `slex_core::OcrEngine` ready for `BackendHandle::spawn`.
    pub fn core_ocr_engine(&self, default_language_hint: Option<String>) -> Arc<dyn OcrEngine> {
        Arc::new(NativeOcrAdapter::new(
            Arc::clone(&self.ocr),
            default_language_hint,
        ))
    }
}
