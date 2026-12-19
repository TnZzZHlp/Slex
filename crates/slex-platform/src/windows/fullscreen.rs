use std::mem::size_of;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::{
    QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    WS_CAPTION,
};

use crate::traits::FullscreenDetector;

pub struct WindowsFullscreenDetector;

impl FullscreenDetector for WindowsFullscreenDetector {
    fn is_foreground_fullscreen(&self) -> bool {
        // SAFETY: All Win32 queries operate on valid stack buffers and handle null/error returns.
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return false;
            }

            // Never suppress hotkeys when Slex's own windows (e.g. capture overlay) are foreground.
            let mut fg_pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&raw mut fg_pid));
            if fg_pid != 0 && fg_pid == GetCurrentProcessId() {
                return false;
            }

            // Ignore the desktop and shell taskbar windows.
            if hwnd == GetDesktopWindow() || hwnd == GetShellWindow() {
                return false;
            }
            let mut class_buf = [0u16; 128];
            let class_len = GetClassNameW(hwnd, &mut class_buf);
            if class_len > 0 {
                let class_name =
                    String::from_utf16_lossy(&class_buf[..usize::try_from(class_len).unwrap_or(0)]);
                if matches!(
                    class_name.as_str(),
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
                ) {
                    return false;
                }
            }

            // Fast path: Windows Shell notification state catches exclusive D3D fullscreen and
            // explicit Windows presentation mode. Avoid `QUNS_BUSY` because it is system-wide and
            // can false-positive on multi-monitor setups when a normal window on another display
            // is focused; borderless/windowed fullscreen is handled per-foreground-window below.
            if let Ok(state) = SHQueryUserNotificationState()
                && matches!(state, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
            {
                return true;
            }

            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return false;
            }

            // Guard against normal maximized windows with a title bar (e.g. when taskbar auto-hides).
            let style = GetWindowLongW(hwnd, GWL_STYLE).cast_unsigned();
            let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
            if IsZoomed(hwnd).as_bool() && has_caption {
                return false;
            }

            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &raw mut rect).is_err() {
                return false;
            }

            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if monitor.is_invalid() {
                return false;
            }

            let mut mi = MONITORINFO {
                cbSize: u32::try_from(size_of::<MONITORINFO>())
                    .expect("MONITORINFO size fits in u32"),
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &raw mut mi).as_bool() {
                return false;
            }

            let mon = mi.rcMonitor;
            rect.left <= mon.left
                && rect.top <= mon.top
                && rect.right >= mon.right
                && rect.bottom >= mon.bottom
        }
    }
}
