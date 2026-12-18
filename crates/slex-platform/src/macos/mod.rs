mod capture;
mod clipboard;
mod ocr;

use std::sync::Arc;

use crate::traits::{ClipboardAndSelection, NativeOcr, PlatformServices, ScreenCapture};

pub fn macos_services() -> PlatformServices {
    PlatformServices {
        capture: Arc::new(capture::MacScreenCapture) as Arc<dyn ScreenCapture>,
        ocr: Arc::new(ocr::MacNativeOcr) as Arc<dyn NativeOcr>,
        clipboard: Arc::new(clipboard::MacClipboard) as Arc<dyn ClipboardAndSelection>,
    }
}
