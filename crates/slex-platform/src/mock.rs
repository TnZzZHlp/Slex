use std::sync::{Arc, Mutex};

use slex_core::{ImageData, OcrBlock, OcrResult};

use crate::error::{PlatformError, PlatformResult};
use crate::traits::{
    AutoStart, ClipboardAndSelection, FullscreenDetector, NativeOcr, PlatformServices,
    ScreenCapture, ScreenFrame,
};

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Default)]
struct MockPlatformState {
    clipboard_text: Option<String>,
    clipboard_image: Option<ImageData>,
    selection_text: Option<String>,
    ocr_text: String,
    screen_frame: Option<ScreenFrame>,
    foreground_fullscreen: bool,
    autostart_supported: bool,
    autostart_enabled: bool,
    autostart_error: Option<String>,
    autostart_query_error: Option<String>,
    autostart_query_error_once: Option<String>,
    autostart_stale_after_write: bool,
}

/// Cross-platform in-memory mock implementation of all three OS capabilities.
/// Ideal for automated integration tests and Phase-2 Rune headless UI verification.
#[derive(Clone)]
pub struct MockPlatform {
    state: Arc<Mutex<MockPlatformState>>,
}

impl MockPlatform {
    /// Creates a new `MockPlatform` pre-populated with default test fixtures.
    ///
    /// # Panics
    ///
    /// Panics if constructing the default 4x4 RGBA image fixture fails.
    pub fn new() -> Self {
        let default_img = ImageData::new_rgba(4, 4, vec![255; 4 * 4 * 4]).expect("valid 4x4 rgba");
        Self {
            state: Arc::new(Mutex::new(MockPlatformState {
                clipboard_text: None,
                clipboard_image: Some(default_img.clone()),
                selection_text: Some("Mock selected text".into()),
                ocr_text: "Mock native OCR output".into(),
                screen_frame: Some(ScreenFrame {
                    image: default_img,
                    origin_x: 0,
                    origin_y: 0,
                    scale_factor: 1.0,
                }),
                foreground_fullscreen: false,
                autostart_supported: true,
                autostart_enabled: false,
                autostart_error: None,
                autostart_query_error: None,
                autostart_query_error_once: None,
                autostart_stale_after_write: false,
            })),
        }
    }

    /// Sets the mock selection text returned by `capture_selection`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_selection_text(&self, text: Option<String>) {
        self.state.lock().unwrap().selection_text = text;
    }

    /// Sets the mock OCR text returned by `recognize`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_ocr_text(&self, text: impl Into<String>) {
        self.state.lock().unwrap().ocr_text = text.into();
    }

    /// Sets the mock screen frame returned by `capture_primary_screen`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_screen_frame(&self, frame: ScreenFrame) {
        self.state.lock().unwrap().screen_frame = Some(frame);
    }

    /// Sets the mock clipboard image returned by `read_clipboard_image`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_clipboard_image(&self, img: Option<ImageData>) {
        self.state.lock().unwrap().clipboard_image = img;
    }

    /// Sets whether the mock foreground window is reported as fullscreen.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_foreground_fullscreen(&self, fullscreen: bool) {
        self.state.lock().unwrap().foreground_fullscreen = fullscreen;
    }

    /// Sets whether mock auto-start is reported as supported.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_autostart_supported(&self, supported: bool) {
        self.state.lock().unwrap().autostart_supported = supported;
    }

    /// Sets the mock auto-start enabled state (simulating external OS changes).
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_autostart_enabled(&self, enabled: bool) {
        self.state.lock().unwrap().autostart_enabled = enabled;
    }

    /// Reads the current mock auto-start enabled state.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn autostart_enabled(&self) -> bool {
        self.state.lock().unwrap().autostart_enabled
    }

    /// Configures an optional error returned by `AutoStart::set_enabled`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_autostart_error(&self, err: Option<String>) {
        self.state.lock().unwrap().autostart_error = err;
    }

    /// Configures an optional error returned by `AutoStart::is_enabled`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_autostart_query_error(&self, err: Option<String>) {
        self.state.lock().unwrap().autostart_query_error = err;
    }

    /// Configures a one-shot error returned by the next `AutoStart::is_enabled` call.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_autostart_query_error_once(&self, err: Option<String>) {
        self.state.lock().unwrap().autostart_query_error_once = err;
    }

    /// When `true`, `AutoStart::set_enabled` returns `Ok(())` without mutating stored state,
    /// simulating an OS-level override (e.g. `StartupApproved`) that keeps the effective state unchanged.
    ///
    /// # Panics
    ///
    /// Panics if the internal mock state mutex is poisoned.
    pub fn set_autostart_stale_after_write(&self, stale: bool) {
        self.state.lock().unwrap().autostart_stale_after_write = stale;
    }

    pub fn into_services(self) -> PlatformServices {
        let shared = Arc::new(self);
        PlatformServices {
            capture: Arc::clone(&shared) as Arc<dyn ScreenCapture>,
            ocr: Arc::clone(&shared) as Arc<dyn NativeOcr>,
            clipboard: Arc::clone(&shared) as Arc<dyn ClipboardAndSelection>,
            fullscreen: Arc::clone(&shared) as Arc<dyn FullscreenDetector>,
            autostart: shared as Arc<dyn AutoStart>,
        }
    }
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCapture for MockPlatform {
    fn capture_primary_screen(&self) -> PlatformResult<ScreenFrame> {
        let guard = self.state.lock().unwrap();
        Ok(guard.screen_frame.clone().unwrap())
    }

    fn capture_virtual_desktop(&self) -> PlatformResult<ScreenFrame> {
        self.capture_primary_screen()
    }
}

impl NativeOcr for MockPlatform {
    fn engine_name(&self) -> &'static str {
        "Mock Native OCR"
    }

    fn recognize_sync(
        &self,
        _image: &ImageData,
        _language_hint: Option<&str>,
    ) -> PlatformResult<OcrResult> {
        let text = self.state.lock().unwrap().ocr_text.clone();
        Ok(OcrResult {
            blocks: vec![OcrBlock {
                text: text.clone(),
                bounds: None,
            }],
            text,
            detected_language: Some("en".into()),
            latency_ms: 1,
        })
    }
}

impl ClipboardAndSelection for MockPlatform {
    fn read_text(&self) -> PlatformResult<Option<String>> {
        Ok(self.state.lock().unwrap().clipboard_text.clone())
    }

    fn write_text(&self, text: &str) -> PlatformResult<()> {
        self.state.lock().unwrap().clipboard_text = Some(text.to_string());
        Ok(())
    }

    fn read_image(&self) -> PlatformResult<Option<ImageData>> {
        Ok(self.state.lock().unwrap().clipboard_image.clone())
    }

    fn capture_selection(&self) -> PlatformResult<Option<String>> {
        Ok(self.state.lock().unwrap().selection_text.clone())
    }
}

impl FullscreenDetector for MockPlatform {
    fn is_foreground_fullscreen(&self) -> bool {
        self.state.lock().unwrap().foreground_fullscreen
    }
}

impl AutoStart for MockPlatform {
    fn is_supported(&self) -> bool {
        self.state.lock().unwrap().autostart_supported
    }

    fn is_enabled(&self) -> PlatformResult<bool> {
        let mut guard = self.state.lock().unwrap();
        if !guard.autostart_supported {
            return Ok(false);
        }
        if let Some(err) = guard.autostart_query_error_once.take() {
            return Err(PlatformError::AutoStartFailed(err));
        }
        if let Some(err) = &guard.autostart_query_error {
            return Err(PlatformError::AutoStartFailed(err.clone()));
        }
        let enabled = guard.autostart_enabled;
        drop(guard);
        Ok(enabled)
    }

    fn set_enabled(&self, enabled: bool) -> PlatformResult<()> {
        let mut guard = self.state.lock().unwrap();
        if !guard.autostart_supported {
            return Err(PlatformError::Unsupported("auto-start"));
        }
        if let Some(err) = &guard.autostart_error {
            return Err(PlatformError::AutoStartFailed(err.clone()));
        }
        if !guard.autostart_stale_after_write {
            guard.autostart_enabled = enabled;
        }
        drop(guard);
        Ok(())
    }
}
