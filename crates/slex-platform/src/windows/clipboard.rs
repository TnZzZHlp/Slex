use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use slex_core::ImageData;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationTextPattern, UIA_TextPatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RMENU, VK_RSHIFT, VK_RWIN,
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

    const fn handle(&self) -> HGLOBAL {
        self.hglobal.expect("HGLOBAL already disarmed")
    }

    const fn disarm(&mut self) {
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

/// RAII guard for COM initialization on the selection-capture worker thread.
struct ComInitGuard {
    should_uninit: bool,
}

impl ComInitGuard {
    fn init() -> Option<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Some(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized COM in another apartment (e.g. STA); usable without uninit.
            Some(Self {
                should_uninit: false,
            })
        } else {
            None
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

impl WindowsClipboard {
    fn is_key_down(vk: VIRTUAL_KEY) -> bool {
        (unsafe { GetAsyncKeyState(i32::from(vk.0)) }.cast_unsigned() & 0x8000) != 0
    }

    fn make_key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
        let scan =
            u16::try_from(unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } & 0xFFFF)
                .unwrap_or(0);
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if matches!(vk, VK_RMENU | VK_LWIN | VK_RWIN) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if key_up {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn send_inputs(inputs: &[INPUT]) -> PlatformResult<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let cb_size = i32::try_from(size_of::<INPUT>()).expect("INPUT size fits in i32");
        let sent = unsafe { SendInput(inputs, cb_size) };
        if u32::try_from(inputs.len()).ok() != Some(sent) {
            return Err(PlatformError::SelectionFailed(
                "SendInput(Ctrl+C) did not inject all events".into(),
            ));
        }
        Ok(())
    }

    /// Best-effort read of the currently selected text via Windows UI Automation (`TextPattern`).
    /// Works even while hotkey modifiers (e.g. `Alt+D`) are still physically held and does not
    /// touch the system clipboard. Returns `None` when the focused control does not expose a
    /// non-empty UIA text selection (so the caller falls back to `Ctrl+C`).
    fn try_read_selection_uia() -> Option<String> {
        let _com = ComInitGuard::init()?;
        unsafe {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            let focused = automation.GetFocusedElement().ok()?;
            if focused
                .CurrentIsPassword()
                .is_ok_and(windows::Win32::Foundation::BOOL::as_bool)
            {
                return None;
            }
            let pattern: IUIAutomationTextPattern =
                focused.GetCurrentPatternAs(UIA_TextPatternId).ok()?;
            let ranges = pattern.GetSelection().ok()?;
            let len = ranges.Length().ok()?;
            if len <= 0 {
                return None;
            }

            let mut parts = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
            for idx in 0..len {
                if let Ok(range) = ranges.GetElement(idx)
                    && let Ok(bstr) = range.GetText(-1)
                {
                    let s = bstr.to_string();
                    if !s.is_empty() {
                        parts.push(s);
                    }
                }
            }
            let joined = parts.join("\n");
            if joined.trim().is_empty() {
                None
            } else {
                Some(joined)
            }
        }
    }

    /// Injects a clean `Ctrl+C` even when the triggering global hotkey's modifier keys (such as
    /// `Alt` in `Alt+D`, `Shift`, or `Win`) are still physically held down.
    fn send_ctrl_c() -> PlatformResult<()> {
        // Ensure Left Ctrl is always released even if an intermediate SendInput fails.
        struct CtrlReleaseGuard;
        impl Drop for CtrlReleaseGuard {
            fn drop(&mut self) {
                let _ = WindowsClipboard::send_inputs(&[WindowsClipboard::make_key_input(
                    VK_LCONTROL,
                    true,
                )]);
            }
        }

        // Press Left Ctrl *before* releasing any held Alt/Shift/Win modifiers so releasing Alt
        // cannot trigger a lone-Alt menu-bar activation (`SC_KEYMENU`) in Win32 apps like Notepad.
        let mut setup = Vec::with_capacity(7);
        setup.push(Self::make_key_input(VK_LCONTROL, false));
        for vk in [VK_LMENU, VK_RMENU, VK_LSHIFT, VK_RSHIFT, VK_LWIN, VK_RWIN] {
            if Self::is_key_down(vk) {
                setup.push(Self::make_key_input(vk, true));
            }
        }
        Self::send_inputs(&setup)?;
        let _release_ctrl = CtrlReleaseGuard;

        thread::sleep(Duration::from_millis(15));

        Self::send_inputs(&[Self::make_key_input(VK_C, false)])?;
        thread::sleep(Duration::from_millis(15));

        Self::send_inputs(&[Self::make_key_input(VK_C, true)])?;
        thread::sleep(Duration::from_millis(10));
        Ok(())
    }

    fn capture_selection_via_ctrl_c(&self) -> PlatformResult<Option<String>> {
        let previous = self.read_text().ok().flatten();
        let seq_before = unsafe { GetClipboardSequenceNumber() };

        Self::send_ctrl_c()?;

        // Some apps bump the clipboard sequence twice (`EmptyClipboard` then `SetClipboardData`),
        // so keep polling until `CF_UNICODETEXT` is actually readable or the deadline elapses.
        let deadline = Instant::now() + Duration::from_millis(400);
        let mut captured: Option<String> = None;
        let mut seq_after_copy = seq_before;

        while Instant::now() < deadline {
            let now_seq = unsafe { GetClipboardSequenceNumber() };
            if now_seq != seq_before
                && let Ok(Some(text)) = self.read_text()
                && !text.is_empty()
            {
                seq_after_copy = unsafe { GetClipboardSequenceNumber() };
                captured = Some(text);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let Some(captured_text) = captured else {
            tracing::debug!(
                seq_before,
                seq_now = unsafe { GetClipboardSequenceNumber() },
                "Windows Ctrl+C selection capture timed out with no text"
            );
            return Ok(None);
        };

        tracing::debug!(
            chars = captured_text.chars().count(),
            "captured Windows selection via Ctrl+C fallback"
        );

        // Only restore previous clipboard if no external app/user modified it since our Ctrl+C.
        if let Some(prev) = previous
            && unsafe { GetClipboardSequenceNumber() } == seq_after_copy
        {
            let _ = self.write_text(&prev);
        }
        Ok(Some(captured_text))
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
        if text.contains('\0') {
            return Err(PlatformError::ClipboardFailed(
                "clipboard text contains embedded NUL character".into(),
            ));
        }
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
        if let Some(uia_text) = Self::try_read_selection_uia() {
            tracing::debug!(
                chars = uia_text.chars().count(),
                "captured Windows selection via UI Automation"
            );
            return Ok(Some(uia_text));
        }

        self.capture_selection_via_ctrl_c()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live interactive Session 1 smoke test: requires a focused window with selected text
    /// (e.g. Notepad) and simulates `Alt` still being held down from the `Alt+D` global hotkey.
    #[test]
    #[ignore = "requires interactive Windows desktop session with focused text selection"]
    fn live_windows_selection_capture_while_alt_held() {
        let cb = WindowsClipboard;
        let sentinel = "SLEX_ORIGINAL_CLIPBOARD_SENTINEL";
        cb.write_text(sentinel).expect("seed clipboard");

        // Simulate user still holding Left Alt (as when Alt+D WM_HOTKEY fires).
        WindowsClipboard::send_inputs(&[WindowsClipboard::make_key_input(VK_LMENU, false)])
            .expect("press Alt");
        thread::sleep(Duration::from_millis(20));

        let uia = WindowsClipboard::try_read_selection_uia();
        println!("UIA_RESULT={uia:?}");

        let ctrl_c = cb.capture_selection_via_ctrl_c().expect("ctrl+c capture");
        println!("CTRL_C_RESULT={ctrl_c:?}");

        // Release Alt in case the test harness needs a clean keyboard state.
        let _ = WindowsClipboard::send_inputs(&[WindowsClipboard::make_key_input(VK_LMENU, true)]);

        let after_cb = cb.read_text().expect("read restored clipboard");
        println!("RESTORED_CLIPBOARD={after_cb:?}");

        assert!(
            uia.as_deref().is_some_and(|s| !s.trim().is_empty())
                || ctrl_c.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "expected non-empty selection from UIA or Ctrl+C"
        );
        assert_eq!(after_cb.as_deref(), Some(sentinel));
    }
}
