use core_graphics::display::CGDisplay;
use slex_core::ImageData;

use crate::error::{PlatformError, PlatformResult};
use crate::traits::{ScreenCapture, ScreenFrame};

pub struct MacScreenCapture;

impl ScreenCapture for MacScreenCapture {
    fn capture_primary_screen(&self) -> PlatformResult<ScreenFrame> {
        let display = CGDisplay::main();
        let cg_image = display.image().ok_or_else(|| {
            PlatformError::PermissionDenied(
                "CGDisplay::image returned null (check macOS Screen Recording permission)".into(),
            )
        })?;

        let bits_per_pixel = cg_image.bits_per_pixel();
        let bits_per_component = cg_image.bits_per_component();
        if bits_per_pixel != 32 || bits_per_component != 8 {
            return Err(PlatformError::CaptureFailed(format!(
                "unsupported CGImage pixel format: {bits_per_pixel} bpp / {bits_per_component} bpc"
            )));
        }

        let width = cg_image.width() as u32;
        let height = cg_image.height() as u32;
        let bytes_per_row = cg_image.bytes_per_row();
        let min_row_bytes = (width as usize) * 4;
        if bytes_per_row < min_row_bytes {
            return Err(PlatformError::CaptureFailed(format!(
                "invalid CGImage bytes_per_row ({bytes_per_row}) < {min_row_bytes}"
            )));
        }

        let data = cg_image.data();
        let src = data.bytes();
        let required_len = bytes_per_row
            .checked_mul(height as usize)
            .ok_or_else(|| PlatformError::CaptureFailed("CGImage buffer size overflow".into()))?;
        if src.len() < required_len {
            return Err(PlatformError::CaptureFailed(format!(
                "truncated CGImage buffer: {} < {required_len}",
                src.len()
            )));
        }

        let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
        // CoreGraphics kCGBitmapByteOrder32Little (0x2000) means BGRA in memory;
        // kCGBitmapByteOrder32Big (0x4000) means ARGB/RGBA.
        let bitmap_info = cg_image.bitmap_info();
        let byte_order = bitmap_info & 0x7000;
        let is_bgra_little = byte_order == 0x2000 || byte_order == 0;

        if is_bgra_little {
            for (row, dst_row) in rgba.chunks_exact_mut(min_row_bytes).enumerate() {
                let row_start = row * bytes_per_row;
                let row_slice = &src[row_start..row_start + min_row_bytes];
                for (dst, px) in dst_row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(row_slice.as_chunks::<4>().0)
                {
                    *dst = [px[2], px[1], px[0], 255];
                }
            }
        } else {
            for (row, dst_row) in rgba.chunks_exact_mut(min_row_bytes).enumerate() {
                let row_start = row * bytes_per_row;
                let row_slice = &src[row_start..row_start + min_row_bytes];
                for (dst, px) in dst_row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(row_slice.as_chunks::<4>().0)
                {
                    *dst = [px[0], px[1], px[2], 255];
                }
            }
        }

        let image = ImageData::new_rgba(width, height, rgba)?;
        let bounds = display.bounds();
        let scale_factor = if bounds.size.width > 0.0 {
            (width as f64 / bounds.size.width) as f32
        } else {
            1.0
        };

        Ok(ScreenFrame {
            image,
            origin_x: bounds.origin.x as i32,
            origin_y: bounds.origin.y as i32,
            scale_factor,
        })
    }

    fn capture_virtual_desktop(&self) -> PlatformResult<ScreenFrame> {
        self.capture_primary_screen()
    }
}
