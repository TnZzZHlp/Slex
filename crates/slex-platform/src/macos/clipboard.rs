use std::thread;
use std::time::{Duration, Instant};

use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString};
use objc2_foundation::NSString;
use slex_core::ImageData;

use crate::error::{PlatformError, PlatformResult};
use crate::traits::ClipboardAndSelection;

const KEYCODE_C: u16 = 8;

pub struct MacClipboard;

impl MacClipboard {
    fn send_cmd_c() -> PlatformResult<()> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| PlatformError::SelectionFailed("failed to create CGEventSource".into()))?;
        let key_down =
            CGEvent::new_keyboard_event(source.clone(), KEYCODE_C, true).map_err(|_| {
                PlatformError::SelectionFailed("failed to create key_down event".into())
            })?;
        key_down.set_flags(CGEventFlags::CGEventFlagCommand);

        let key_up = CGEvent::new_keyboard_event(source, KEYCODE_C, false)
            .map_err(|_| PlatformError::SelectionFailed("failed to create key_up event".into()))?;
        key_up.set_flags(CGEventFlags::CGEventFlagCommand);

        key_down.post(CGEventTapLocation::HID);
        key_up.post(CGEventTapLocation::HID);
        Ok(())
    }
}

impl ClipboardAndSelection for MacClipboard {
    fn read_text(&self) -> PlatformResult<Option<String>> {
        unsafe {
            let pb = NSPasteboard::generalPasteboard();
            Ok(pb
                .stringForType(NSPasteboardTypeString)
                .map(|s| s.to_string()))
        }
    }

    fn write_text(&self, text: &str) -> PlatformResult<()> {
        unsafe {
            let pb = NSPasteboard::generalPasteboard();
            pb.clearContents();
            let ns_text = NSString::from_str(text);
            if !pb.setString_forType(&ns_text, NSPasteboardTypeString) {
                return Err(PlatformError::ClipboardFailed(
                    "NSPasteboard setString failed".into(),
                ));
            }
            Ok(())
        }
    }

    fn read_image(&self) -> PlatformResult<Option<ImageData>> {
        unsafe {
            let pb = NSPasteboard::generalPasteboard();
            let Some(data) = pb.dataForType(NSPasteboardTypePNG) else {
                return Ok(None);
            };
            let bytes = data.to_vec();
            let img = ImageData::from_png_bytes(&bytes)?;
            Ok(Some(img))
        }
    }

    fn capture_selection(&self) -> PlatformResult<Option<String>> {
        let previous = self.read_text().ok().flatten();
        let change_before = unsafe { NSPasteboard::generalPasteboard().changeCount() };

        Self::send_cmd_c()?;

        let deadline = Instant::now() + Duration::from_millis(250);
        let mut change_after_copy = change_before;
        while Instant::now() < deadline {
            let now = unsafe { NSPasteboard::generalPasteboard().changeCount() };
            if now != change_before {
                change_after_copy = now;
                break;
            }
            thread::sleep(Duration::from_millis(12));
        }

        if change_after_copy == change_before {
            return Ok(None);
        }

        let captured = self.read_text()?;
        // Only restore previous clipboard if nothing else modified it since our Cmd+C.
        if let Some(prev) = previous
            && unsafe { NSPasteboard::generalPasteboard().changeCount() } == change_after_copy
        {
            let _ = self.write_text(&prev);
        }
        Ok(captured)
    }
}
