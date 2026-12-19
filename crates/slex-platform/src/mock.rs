use std::sync::{Arc, Mutex};

use slex_core::{ImageData, OcrBlock, OcrResult};

use crate::error::PlatformResult;
use crate::traits::{
    ClipboardAndSelection, FullscreenDetector, NativeOcr, PlatformServices, ScreenCapture,
    ScreenFrame,
};

#[derive(Debug, Default)]
struct MockPlatformState {
    clipboard_text: Option<String>,
    clipboard_image: Option<ImageData>,
    selection_text: Option<String>,
    ocr_text: String,
    screen_frame: Option<ScreenFrame>,
    foreground_fullscreen: bool,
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

    pub fn into_services(self) -> PlatformServices {
        let shared = Arc::new(self);
        PlatformServices {
            capture: Arc::clone(&shared) as Arc<dyn ScreenCapture>,
            ocr: Arc::clone(&shared) as Arc<dyn NativeOcr>,
            clipboard: Arc::clone(&shared) as Arc<dyn ClipboardAndSelection>,
            fullscreen: shared as Arc<dyn FullscreenDetector>,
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
