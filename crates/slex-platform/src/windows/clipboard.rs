use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use slex_core::ImageData;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_CONTROL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

use crate::error::{PlatformError, PlatformResult};
use crate::traits::ClipboardAndSelection;

const CF_UNICODETEXT_ID: u32 = 13;
const VK_C: VIRTUAL_KEY = VIRTUAL_KEY(0x43);
/// Maximum clipboard UTF-16 byte size we are willing to read (16 MiB).
const MAX_CLIPBOARD_TEXT_BYTES: usize = 16 * 1024 * 1024;

pub struct WindowsClipboard;

/// Message-only hidden HWND used as clipboard owner during writes so `EmptyClipboard`
/// + `SetClipboardData` satisfies the Win32 ownership contract without creating any visible window.
struct MessageWindowGuard {
    hwnd: HWND,
}

impl MessageWindowGuard {
    fn create() -> PlatformResult<Self> {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("SlexClipboardOwner"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                None,
                None,
            )
        }
        .map_err(|e| PlatformError::ClipboardFailed(format!("CreateWindowExW failed: {e}")))?;

        Ok(Self { hwnd })
    }
}

impl Drop for MessageWindowGuard {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open_with_retry(owner: Option<HWND>) -> PlatformResult<Self> {
        let hwnd = owner.unwrap_or_default();
        for _ in 0..10 {
            if unsafe { OpenClipboard(hwnd) }.is_ok() {
                return Ok(Self);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(PlatformError::ClipboardFailed(
            "failed to open Win32 clipboard after retries".into(),
        ))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// RAII guard for `GlobalLock` / `GlobalUnlock`.
struct GlobalLockGuard {
    hglobal: HGLOBAL,
    ptr: *mut c_void,
}

impl GlobalLockGuard {
    fn lock(hglobal: HGLOBAL) -> PlatformResult<Self> {
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return Err(PlatformError::ClipboardFailed(
                "GlobalLock returned null".into(),
            ));
        }
        Ok(Self { hglobal, ptr })
    }
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        let _ = unsafe { GlobalUnlock(self.hglobal) };
    }
}

/// RAII guard for an allocated `HGLOBAL` that has NOT yet been transferred to `SetClipboardData`.
/// Automatically calls `GlobalFree` on any error path; call `disarm()` only after `SetClipboardData` succeeds.
struct OwnedHGlobal {
    hglobal: Option<HGLOBAL>,
}

impl OwnedHGlobal {
    fn alloc_utf16(wide: &[u16]) -> PlatformResult<Self> {
        let byte_len = wide
            .len()
            .checked_mul(size_of::<u16>())
            .ok_or_else(|| PlatformError::ClipboardFailed("clipboard text size overflow".into()))?;
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
            .map_err(|e| PlatformError::ClipboardFailed(format!("GlobalAlloc: {e}")))?;
        let owned = Self {
            hglobal: Some(hglobal),
        };
        {
            let lock = GlobalLockGuard::lock(hglobal)?;
            unsafe {
                ptr::copy_nonoverlapping(wide.as_ptr(), lock.ptr.cast::<u16>(), wide.len());
            }
        }
        Ok(owned)
    }

    fn handle(&self) -> HGLOBAL {
        self.hglobal.expect("HGLOBAL already disarmed")
    }

    fn disarm(&mut self) {
        self.hglobal = None;
    }
}

impl Drop for OwnedHGlobal {
    fn drop(&mut self) {
        if let Some(hg) = self.hglobal.take() {
            let _ = unsafe { GlobalFree(hg) };
        }
    }
}

impl WindowsClipboard {
    fn send_ctrl_c() -> PlatformResult<()> {
        let make_key = |vk: VIRTUAL_KEY, key_up: bool| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if key_up {
                        KEYEVENTF_KEYUP
                    } else {
                        Default::default()
                    },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };

        let inputs = [
            make_key(VK_CONTROL, false),
            make_key(VK_C, false),
            make_key(VK_C, true),
            make_key(VK_CONTROL, true),
        ];

        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if sent != inputs.len() as u32 {
            return Err(PlatformError::SelectionFailed(
                "SendInput(Ctrl+C) did not inject all events".into(),
            ));
        }
        Ok(())
    }
}

impl ClipboardAndSelection for WindowsClipboard {
    fn read_text(&self) -> PlatformResult<Option<String>> {
        let _guard = ClipboardGuard::open_with_retry(None)?;
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT_ID).is_err() {
                return Ok(None);
            }
            let handle = GetClipboardData(CF_UNICODETEXT_ID)
                .map_err(|e| PlatformError::ClipboardFailed(format!("GetClipboardData: {e}")))?;
            let hglobal = HGLOBAL(handle.0);
            let byte_len = GlobalSize(hglobal);
            if byte_len == 0 {
                return Ok(None);
            }
            if byte_len > MAX_CLIPBOARD_TEXT_BYTES {
                return Err(PlatformError::ClipboardFailed(format!(
                    "clipboard text size {byte_len} exceeds limit {MAX_CLIPBOARD_TEXT_BYTES}"
                )));
            }

            let lock = GlobalLockGuard::lock(hglobal)?;
            let ptr = lock.ptr as *const u16;
            if !ptr.is_aligned() {
                return Err(PlatformError::ClipboardFailed(
                    "clipboard UTF-16 pointer is not 2-byte aligned".into(),
                ));
            }
            let unit_len = byte_len / size_of::<u16>();
            let units = std::slice::from_raw_parts(ptr, unit_len);
            let end = units.iter().position(|&u| u == 0).ok_or_else(|| {
                PlatformError::ClipboardFailed("unterminated UTF-16 clipboard data".into())
            })?;

            Ok(Some(String::from_utf16_lossy(&units[..end])))
        }
    }

    fn write_text(&self, text: &str) -> PlatformResult<()> {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        // Allocate & populate HGLOBAL BEFORE opening/emptying the clipboard so allocation failures
        // never wipe the user's existing clipboard contents.
        let mut owned = OwnedHGlobal::alloc_utf16(&wide)?;

        let owner = MessageWindowGuard::create()?;
        let _guard = ClipboardGuard::open_with_retry(Some(owner.hwnd))?;

        unsafe {
            EmptyClipboard()
                .map_err(|e| PlatformError::ClipboardFailed(format!("EmptyClipboard: {e}")))?;
            SetClipboardData(CF_UNICODETEXT_ID, HANDLE(owned.handle().0))
                .map_err(|e| PlatformError::ClipboardFailed(format!("SetClipboardData: {e}")))?;
        }
        // Ownership transferred to the OS only after `SetClipboardData` succeeds.
        owned.disarm();
        Ok(())
    }

    fn read_image(&self) -> PlatformResult<Option<ImageData>> {
        // Phase-1 baseline: CF_DIB / PNG clipboard bitmap decoding can be expanded when App integrates clipboard image hotkey.
        Ok(None)
    }

    fn capture_selection(&self) -> PlatformResult<Option<String>> {
        let previous = self.read_text().ok().flatten();
        let seq_before = unsafe { GetClipboardSequenceNumber() };

        Self::send_ctrl_c()?;

        let deadline = Instant::now() + Duration::from_millis(250);
        let mut seq_after_copy = seq_before;
        while Instant::now() < deadline {
            let now_seq = unsafe { GetClipboardSequenceNumber() };
            if now_seq != seq_before {
                seq_after_copy = now_seq;
                break;
            }
            thread::sleep(Duration::from_millis(12));
        }

        if seq_after_copy == seq_before {
            return Ok(None);
        }

        let captured = self.read_text()?;

        // Only restore previous clipboard if no external app/user modified it since our Ctrl+C.
        if let Some(prev) = previous
            && unsafe { GetClipboardSequenceNumber() } == seq_after_copy
        {
            let _ = self.write_text(&prev);
        }
        Ok(captured)
    }
}
