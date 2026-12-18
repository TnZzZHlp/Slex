mod capture;
mod clipboard;
mod fullscreen;
mod ocr;

use std::sync::Arc;

use crate::traits::{
    ClipboardAndSelection, FullscreenDetector, NativeOcr, PlatformServices, ScreenCapture,
};

pub fn windows_services() -> PlatformServices {
    PlatformServices {
        capture: Arc::new(capture::WindowsScreenCapture) as Arc<dyn ScreenCapture>,
        ocr: Arc::new(ocr::WindowsNativeOcr) as Arc<dyn NativeOcr>,
        clipboard: Arc::new(clipboard::WindowsClipboard) as Arc<dyn ClipboardAndSelection>,
        fullscreen: Arc::new(fullscreen::WindowsFullscreenDetector) as Arc<dyn FullscreenDetector>,
    }
}
