mod autostart_helpers;
pub mod error;
pub mod mock;
pub mod stub;
pub mod traits;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows;

#[cfg(target_os = "windows")]
pub use windows::disable_autostart_for_exe;

pub use error::{PlatformError, PlatformResult};
pub use mock::MockPlatform;
pub use traits::{
    AutoStart, ClipboardAndSelection, FullscreenDetector, NativeOcr, NativeOcrAdapter,
    PlatformServices, ScreenCapture, ScreenFrame,
};

/// Returns the native `PlatformServices` for the current operating system,
/// or a clean unsupported stub on non-Windows / non-macOS targets.
pub fn native_services() -> PlatformServices {
    #[cfg(target_os = "windows")]
    {
        windows::windows_services()
    }
    #[cfg(target_os = "macos")]
    {
        return macos::macos_services();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        stub::stub_services()
    }
}
