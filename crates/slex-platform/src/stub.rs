use slex_core::{ImageData, OcrResult};

use crate::error::{PlatformError, PlatformResult};
use crate::traits::{
    AutoStart, ClipboardAndSelection, FullscreenDetector, NativeOcr, PlatformServices,
    ScreenCapture, ScreenFrame,
};
use std::sync::Arc;

/// Fallback stub implementation for platforms without native glue (e.g. Linux CI).
pub struct StubPlatform;

impl ScreenCapture for StubPlatform {
    fn capture_primary_screen(&self) -> PlatformResult<ScreenFrame> {
        Err(PlatformError::Unsupported("screen capture"))
    }

    fn capture_virtual_desktop(&self) -> PlatformResult<ScreenFrame> {
        Err(PlatformError::Unsupported("screen capture"))
    }
}

impl NativeOcr for StubPlatform {
    fn engine_name(&self) -> &'static str {
        "Stub Native OCR (Unsupported)"
    }

    fn recognize_sync(
        &self,
        _image: &ImageData,
        _language_hint: Option<&str>,
    ) -> PlatformResult<OcrResult> {
        Err(PlatformError::Unsupported("native OCR"))
    }
}

impl ClipboardAndSelection for StubPlatform {
    fn read_text(&self) -> PlatformResult<Option<String>> {
        Err(PlatformError::Unsupported("clipboard read"))
    }

    fn write_text(&self, _text: &str) -> PlatformResult<()> {
        Err(PlatformError::Unsupported("clipboard write"))
    }

    fn read_image(&self) -> PlatformResult<Option<ImageData>> {
        Err(PlatformError::Unsupported("clipboard image read"))
    }

    fn capture_selection(&self) -> PlatformResult<Option<String>> {
        Err(PlatformError::Unsupported("selection capture"))
    }
}

impl FullscreenDetector for StubPlatform {
    fn is_foreground_fullscreen(&self) -> bool {
        false
    }
}

impl AutoStart for StubPlatform {
    fn is_supported(&self) -> bool {
        false
    }

    fn is_enabled(&self) -> PlatformResult<bool> {
        Ok(false)
    }

    fn set_enabled(&self, _enabled: bool) -> PlatformResult<()> {
        Err(PlatformError::Unsupported("auto-start"))
    }
}

pub fn stub_services() -> PlatformServices {
    let stub = Arc::new(StubPlatform);
    PlatformServices {
        capture: Arc::clone(&stub) as Arc<dyn ScreenCapture>,
        ocr: Arc::clone(&stub) as Arc<dyn NativeOcr>,
        clipboard: Arc::clone(&stub) as Arc<dyn ClipboardAndSelection>,
        fullscreen: Arc::clone(&stub) as Arc<dyn FullscreenDetector>,
        autostart: stub as Arc<dyn AutoStart>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockPlatform;

    #[test]
    fn stub_autostart_reports_unsupported() {
        let services = stub_services();
        assert!(!services.autostart.is_supported());
        assert!(!services.autostart.is_enabled().unwrap());
        assert!(matches!(
            services.autostart.set_enabled(true),
            Err(PlatformError::Unsupported("auto-start"))
        ));
    }

    #[test]
    fn mock_autostart_tracks_state_and_errors() {
        let mock = MockPlatform::new();
        let services = mock.clone().into_services();
        assert!(services.autostart.is_supported());
        assert!(!services.autostart.is_enabled().unwrap());

        services.autostart.set_enabled(true).unwrap();
        assert!(services.autostart.is_enabled().unwrap());
        assert!(mock.autostart_enabled());

        mock.set_autostart_error(Some("boom".into()));
        assert!(matches!(
            services.autostart.set_enabled(false),
            Err(PlatformError::AutoStartFailed(_))
        ));
        assert!(services.autostart.is_enabled().unwrap());

        mock.set_autostart_error(None);
        mock.set_autostart_supported(false);
        assert!(!services.autostart.is_supported());
        assert!(!services.autostart.is_enabled().unwrap());
        assert!(matches!(
            services.autostart.set_enabled(true),
            Err(PlatformError::Unsupported("auto-start"))
        ));
    }
}
