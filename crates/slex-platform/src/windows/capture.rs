use std::mem::size_of;

use slex_core::ImageData;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, GetDeviceCaps, LOGPIXELSX, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::error::{PlatformError, PlatformResult};
use crate::traits::{ScreenCapture, ScreenFrame};

pub struct WindowsScreenCapture;

impl WindowsScreenCapture {
    fn capture_rect_gdi(x: i32, y: i32, width: i32, height: i32) -> PlatformResult<ScreenFrame> {
        if width <= 0 || height <= 0 {
            return Err(PlatformError::CaptureFailed(format!(
                "invalid screen dimensions: {width}x{height}"
            )));
        }

        // SAFETY: All Win32 GDI handles are checked and released on every exit path.
        // Per MSDN GetDIBits contract, `bitmap` is deselected from `mem_dc` before calling `GetDIBits`.
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err(PlatformError::CaptureFailed("GetDC(NULL) failed".into()));
            }

            let dpi_x = GetDeviceCaps(screen_dc, LOGPIXELSX);
            #[allow(clippy::cast_precision_loss)]
            let scale_factor = if dpi_x > 0 {
                (dpi_x as f32 / 96.0).max(1.0)
            } else {
                1.0
            };

            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return Err(PlatformError::CaptureFailed(
                    "CreateCompatibleDC failed".into(),
                ));
            }

            let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
            if bitmap.is_invalid() {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return Err(PlatformError::CaptureFailed(
                    "CreateCompatibleBitmap failed".into(),
                ));
            }

            let old_obj = SelectObject(mem_dc, bitmap);
            if old_obj.is_invalid() {
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return Err(PlatformError::CaptureFailed(
                    "SelectObject(mem_dc, bitmap) failed".into(),
                ));
            }

            let blt_res = BitBlt(mem_dc, 0, 0, width, height, screen_dc, x, y, SRCCOPY);
            // Deselect `bitmap` BEFORE calling `GetDIBits` (Win32 GDI requirement).
            let _ = SelectObject(mem_dc, old_obj);

            let width_u32 = width.cast_unsigned();
            let height_u32 = height.cast_unsigned();
            let mut bgra = vec![0u8; (width_u32 as usize) * (height_u32 as usize) * 4];
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: u32::try_from(size_of::<BITMAPINFOHEADER>())
                        .expect("BITMAPINFOHEADER size fits in u32"),
                    biWidth: width,
                    biHeight: -height, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let scanlines = if blt_res.is_ok() {
                GetDIBits(
                    mem_dc,
                    bitmap,
                    0,
                    height_u32,
                    Some(bgra.as_mut_ptr().cast()),
                    &raw mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };

            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);

            if blt_res.is_err() || scanlines != height {
                return Err(PlatformError::CaptureFailed(format!(
                    "BitBlt / GetDIBits failed (scanlines={scanlines}, expected={height})"
                )));
            }

            // Convert BGRA -> RGBA and force opaque alpha.
            for px in bgra.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
                px[3] = 255;
            }

            let image = ImageData::new_rgba(width_u32, height_u32, bgra)?;
            Ok(ScreenFrame {
                image,
                origin_x: x,
                origin_y: y,
                scale_factor,
            })
        }
    }
}

impl ScreenCapture for WindowsScreenCapture {
    fn capture_primary_screen(&self) -> PlatformResult<ScreenFrame> {
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        Self::capture_rect_gdi(0, 0, w, h)
    }

    fn capture_virtual_desktop(&self) -> PlatformResult<ScreenFrame> {
        let (x, y, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        Self::capture_rect_gdi(x, y, w, h)
    }
}
