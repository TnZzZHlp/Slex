mod capture;
mod clipboard;
mod ocr;

use std::sync::Arc;

use crate::traits::{ClipboardAndSelection, NativeOcr, PlatformServices, ScreenCapture};

pub fn windows_services() -> PlatformServices {
    PlatformServices {
        capture: Arc::new(capture::WindowsScreenCapture) as Arc<dyn ScreenCapture>,
        ocr: Arc::new(ocr::WindowsNativeOcr) as Arc<dyn NativeOcr>,
        clipboard: Arc::new(clipboard::WindowsClipboard) as Arc<dyn ClipboardAndSelection>,
    }
}
