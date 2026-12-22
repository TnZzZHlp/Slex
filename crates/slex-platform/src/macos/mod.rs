mod autostart;
mod capture;
mod clipboard;
mod fullscreen;
mod ocr;

use std::sync::Arc;

use crate::traits::{
    AutoStart, ClipboardAndSelection, FullscreenDetector, NativeOcr, PlatformServices,
    ScreenCapture,
};

pub fn macos_services() -> PlatformServices {
    PlatformServices {
        capture: Arc::new(capture::MacScreenCapture) as Arc<dyn ScreenCapture>,
        ocr: Arc::new(ocr::MacNativeOcr) as Arc<dyn NativeOcr>,
        clipboard: Arc::new(clipboard::MacClipboard) as Arc<dyn ClipboardAndSelection>,
        fullscreen: Arc::new(fullscreen::MacFullscreenDetector) as Arc<dyn FullscreenDetector>,
        autostart: Arc::new(autostart::MacAutoStart) as Arc<dyn AutoStart>,
    }
}
