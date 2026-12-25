use std::collections::HashSet;
use std::sync::LazyLock;

use rxing::common::HybridBinarizer;
use rxing::multi::{GenericMultipleBarcodeReader, MultipleBarcodeReader};
use rxing::{
    BarcodeFormat as RxingFormat, BinaryBitmap, DecodeHints, Luma8LuminanceSource,
    MultiFormatReader, RXingResult,
};

use crate::types::{BarcodeFormat, DetectedCode, ImageData, Rect};

/// Minimum box extent (in image pixels) when expanding collinear 1D barcode result points.
const MIN_1D_EXTENT_PX: f32 = 28.0;
/// Minimum padding added around decoded result points so the overlay box frames finder patterns.
const BOUNDS_PADDING_PX: f32 = 6.0;

/// Locally scans an RGBA8 image for QR codes and 1D/2D barcodes using pure-Rust `rxing`.
///
/// Convenience wrapper around [`detect_codes_cancellable`] without cancellation checks.
pub fn detect_codes(image: &ImageData) -> Vec<DetectedCode> {
    detect_codes_cancellable(image, || false)
}

/// Locally scans an RGBA8 image for QR codes and 1D/2D barcodes using pure-Rust `rxing`,
/// checking `is_cancelled` cooperatively between decode passes so superseded OCR requests
/// exit promptly.
///
/// Runs multi-code detection on both normal and inverted luminance polarities so images
/// containing mixed light/dark codes or multiple inverted codes are reliably decoded.
pub fn detect_codes_cancellable<F>(image: &ImageData, is_cancelled: F) -> Vec<DetectedCode>
where
    F: Fn() -> bool,
{
    let width = image.width();
    let height = image.height();
    if width < 8 || height < 8 || is_cancelled() {
        return Vec::new();
    }

    let luma = rgba_to_luma8(image.rgba());
    if is_cancelled() {
        return Vec::new();
    }

    let hints = decode_hints();
    let inverted_luma: Vec<u8> = luma.iter().map(|&v| v ^ 255).collect();
    if is_cancelled() {
        return Vec::new();
    }

    let (mut raw_results, inv_results) = std::thread::scope(|s| {
        let inv_handle = s.spawn(|| decode_multi_luma(inverted_luma, width, height, hints));
        let normal = decode_multi_luma(luma, width, height, hints);
        let inv = inv_handle.join().unwrap_or_default();
        (normal, inv)
    });
    raw_results.extend(inv_results);

    let mut codes: Vec<DetectedCode> = raw_results
        .into_iter()
        .filter_map(|res| convert_result(&res, width, height))
        .collect();

    dedup_and_sort(&mut codes);
    codes
}

fn decode_multi_luma(
    luma: Vec<u8>,
    width: u32,
    height: u32,
    hints: &DecodeHints,
) -> Vec<RXingResult> {
    let source = Luma8LuminanceSource::new(luma, width, height);
    let mut bitmap = BinaryBitmap::new(HybridBinarizer::new(source));
    let mut multi_reader = GenericMultipleBarcodeReader::new(MultiFormatReader::default());
    multi_reader
        .decode_multiple_with_hints(&mut bitmap, hints)
        .unwrap_or_default()
}

#[allow(clippy::cast_possible_truncation)]
fn rgba_to_luma8_slice(pixels: &[[u8; 4]], out: &mut [u8]) {
    let (px_blocks, px_rem) = pixels.as_chunks::<64>();
    let (out_blocks, out_rem) = out.as_chunks_mut::<64>();

    for (block, dst_block) in px_blocks.iter().zip(out_blocks.iter_mut()) {
        if block.iter().all(|px| px[3] == 255) {
            // Opaque fast path (100% of screen captures): u16 arithmetic doubles SIMD lane width
            // (`77*255 + 150*255 + 29*255 = 65280 <= u16::MAX`).
            for (dst, px) in dst_block.iter_mut().zip(block.iter()) {
                let gray =
                    (77 * u16::from(px[0]) + 150 * u16::from(px[1]) + 29 * u16::from(px[2])) >> 8;
                *dst = gray as u8;
            }
        } else {
            // Alpha-composited over white using exact integer `/ 255` identity in u16:
            // `max(num) = 255*255 = 65025`, `max(num + 1 + (num >> 8)) = 65280 <= u16::MAX`.
            for (dst, px) in dst_block.iter_mut().zip(block.iter()) {
                let gray =
                    (77 * u16::from(px[0]) + 150 * u16::from(px[1]) + 29 * u16::from(px[2])) >> 8;
                let a = u16::from(px[3]);
                let num = gray * a + 255 * (255 - a);
                *dst = ((num + 1 + (num >> 8)) >> 8) as u8;
            }
        }
    }

    for (dst, px) in out_rem.iter_mut().zip(px_rem.iter()) {
        let gray = (77 * u16::from(px[0]) + 150 * u16::from(px[1]) + 29 * u16::from(px[2])) >> 8;
        let a = u16::from(px[3]);
        let composited = if a == 255 {
            gray
        } else {
            let num = gray * a + 255 * (255 - a);
            (num + 1 + (num >> 8)) >> 8
        };
        *dst = composited as u8;
    }
}

fn rgba_to_luma8(rgba: &[u8]) -> Vec<u8> {
    let pixels = rgba.as_chunks::<4>().0;
    let mut luma = vec![0u8; pixels.len()];

    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .clamp(1, 6);
    if threads > 1 && pixels.len() >= 262_144 {
        let chunk_len = pixels.len().div_ceil(threads);
        std::thread::scope(|s| {
            for (px_chunk, out_chunk) in pixels
                .chunks(chunk_len)
                .zip(luma.chunks_mut(chunk_len))
            {
                s.spawn(move || rgba_to_luma8_slice(px_chunk, out_chunk));
            }
        });
    } else {
        rgba_to_luma8_slice(pixels, &mut luma);
    }

    luma
}

static DECODE_HINTS: LazyLock<DecodeHints> = LazyLock::new(|| {
    let formats = HashSet::from([
        RxingFormat::QR_CODE,
        RxingFormat::MICRO_QR_CODE,
        RxingFormat::DATA_MATRIX,
        RxingFormat::AZTEC,
        RxingFormat::PDF_417,
        RxingFormat::EAN_13,
        RxingFormat::EAN_8,
        RxingFormat::UPC_A,
        RxingFormat::UPC_E,
        RxingFormat::CODE_128,
        RxingFormat::CODE_39,
        RxingFormat::CODE_93,
        RxingFormat::CODABAR,
        RxingFormat::ITF,
    ]);
    DecodeHints {
        TryHarder: Some(true),
        PossibleFormats: Some(formats),
        ..DecodeHints::default()
    }
});

fn decode_hints() -> &'static DecodeHints {
    &DECODE_HINTS
}

fn map_format(fmt: RxingFormat) -> BarcodeFormat {
    match fmt {
        RxingFormat::QR_CODE => BarcodeFormat::QrCode,
        RxingFormat::MICRO_QR_CODE => BarcodeFormat::MicroQrCode,
        RxingFormat::DATA_MATRIX => BarcodeFormat::DataMatrix,
        RxingFormat::AZTEC => BarcodeFormat::Aztec,
        RxingFormat::PDF_417 => BarcodeFormat::Pdf417,
        RxingFormat::EAN_13 => BarcodeFormat::Ean13,
        RxingFormat::EAN_8 => BarcodeFormat::Ean8,
        RxingFormat::UPC_A => BarcodeFormat::UpcA,
        RxingFormat::UPC_E => BarcodeFormat::UpcE,
        RxingFormat::CODE_128 => BarcodeFormat::Code128,
        RxingFormat::CODE_39 => BarcodeFormat::Code39,
        RxingFormat::CODE_93 => BarcodeFormat::Code93,
        RxingFormat::CODABAR => BarcodeFormat::Codabar,
        RxingFormat::ITF => BarcodeFormat::Itf,
        other => BarcodeFormat::Other(format!("{other:?}")),
    }
}

fn convert_result(res: &RXingResult, img_w: u32, img_h: u32) -> Option<DetectedCode> {
    let content = res.getText().to_string();
    if content.trim().is_empty() {
        return None;
    }
    let format = map_format(*res.getBarcodeFormat());
    let bounds = extract_bounds_from_points(
        res.getRXingResultPoints().iter().map(|p| (p.x, p.y)),
        &format,
        img_w,
        img_h,
    );
    Some(DetectedCode {
        format,
        content,
        bounds,
    })
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn extract_bounds_from_points(
    points: impl IntoIterator<Item = (f32, f32)>,
    format: &BarcodeFormat,
    img_w: u32,
    img_h: u32,
) -> Option<Rect> {
    if img_w == 0 || img_h == 0 {
        return None;
    }

    let mut valid_count = 0usize;
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    for (x, y) in points {
        if x.is_finite() && y.is_finite() {
            valid_count += 1;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }

    // Require at least 2 finite points to form a meaningful geometric region.
    if valid_count < 2
        || !min_x.is_finite()
        || !min_y.is_finite()
        || !max_x.is_finite()
        || !max_y.is_finite()
        || min_x > max_x
        || min_y > max_y
    {
        return None;
    }

    let span_x = (max_x - min_x).max(0.0);
    let span_y = (max_y - min_y).max(0.0);

    // 1D barcodes report 2 endpoints along a single scanline; expand the thin axis so the
    // bounding box visibly frames the bars.
    let (pad_x, pad_y) = if format.is_2d() {
        let pad = (span_x.max(span_y) * 0.12).max(BOUNDS_PADDING_PX);
        (pad, pad)
    } else if span_x >= span_y {
        let target_h = (span_x * 0.28).max(MIN_1D_EXTENT_PX);
        let extra_y = ((target_h - span_y).max(0.0) * 0.5).max(BOUNDS_PADDING_PX);
        (BOUNDS_PADDING_PX, extra_y)
    } else {
        let target_w = (span_y * 0.28).max(MIN_1D_EXTENT_PX);
        let extra_x = ((target_w - span_x).max(0.0) * 0.5).max(BOUNDS_PADDING_PX);
        (extra_x, BOUNDS_PADDING_PX)
    };

    let max_w = img_w as f32;
    let max_h = img_h as f32;
    let x0 = (min_x - pad_x).clamp(0.0, max_w - 1.0);
    let y0 = (min_y - pad_y).clamp(0.0, max_h - 1.0);
    let x1 = (max_x + pad_x).clamp(x0 + 1.0, max_w);
    let y1 = (max_y + pad_y).clamp(y0 + 1.0, max_h);

    let x = x0.floor() as u32;
    let y = y0.floor() as u32;
    let width = (x1.ceil() as u32).saturating_sub(x).clamp(1, img_w - x);
    let height = (y1.ceil() as u32).saturating_sub(y).clamp(1, img_h - y);

    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

fn dedup_and_sort(codes: &mut Vec<DetectedCode>) {
    codes.sort_by(|a, b| {
        let ay = a.bounds.map_or(u32::MAX, |r| r.y);
        let by = b.bounds.map_or(u32::MAX, |r| r.y);
        let ax = a.bounds.map_or(u32::MAX, |r| r.x);
        let bx = b.bounds.map_or(u32::MAX, |r| r.x);
        ay.cmp(&by)
            .then_with(|| ax.cmp(&bx))
            .then_with(|| a.content.cmp(&b.content))
    });

    let mut unique: Vec<DetectedCode> = Vec::with_capacity(codes.len());
    for code in codes.drain(..) {
        let duplicate = unique.iter().any(|existing| {
            existing.format == code.format
                && existing.content == code.content
                && match (existing.bounds, code.bounds) {
                    (Some(a), Some(b)) => rects_overlap_significantly(a, b),
                    // If either copy lacks spatial bounds, collapse identical format+content.
                    _ => true,
                }
        });
        if !duplicate {
            unique.push(code);
        }
    }
    *codes = unique;
}

fn rects_overlap_significantly(a: Rect, b: Rect) -> bool {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.x.saturating_add(a.width).min(b.x.saturating_add(b.width));
    let y1 =
        a.y.saturating_add(a.height)
            .min(b.y.saturating_add(b.height));
    if x1 <= x0 || y1 <= y0 {
        return false;
    }
    let inter = u64::from(x1 - x0) * u64::from(y1 - y0);
    let area_a = u64::from(a.width) * u64::from(a.height);
    let area_b = u64::from(b.width) * u64::from(b.height);
    let min_area = area_a.min(area_b).max(1);
    inter * 2 >= min_area
}

#[cfg(test)]
pub(crate) fn bench_rgba_to_luma8(rgba: &[u8]) -> Vec<u8> {
    rgba_to_luma8(rgba)
}

#[cfg(test)]
mod tests {
    use rxing::MultiFormatWriter;
    use rxing::Writer;

    use super::*;

    fn render_code_rgba(
        content: &str,
        format: RxingFormat,
        width: i32,
        height: i32,
        invert: bool,
    ) -> ImageData {
        let writer = MultiFormatWriter;
        let matrix = writer
            .encode(content, &format, width, height)
            .expect("encode barcode");
        let w = matrix.getWidth();
        let h = matrix.getHeight();
        let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for y in 0..h {
            for x in 0..w {
                let dark = matrix.get(x, y);
                let px = if dark ^ invert { 0u8 } else { 255u8 };
                rgba.extend_from_slice(&[px, px, px, 255]);
            }
        }
        ImageData::new_rgba(w, h, rgba).expect("valid rgba")
    }

    fn blit(dst: &mut [u8], canvas_w: u32, src: &ImageData, ox: u32, oy: u32) {
        for y in 0..src.height() {
            for x in 0..src.width() {
                let si = ((y * src.width() + x) * 4) as usize;
                let di = (((oy + y) * canvas_w + (ox + x)) * 4) as usize;
                dst[di..di + 4].copy_from_slice(&src.rgba()[si..si + 4]);
            }
        }
    }

    #[test]
    fn fast_alpha_composite_is_bit_exact_for_all_inputs() {
        for gray in 0u16..=255 {
            for a in 0u16..=255 {
                let expected = (u32::from(gray) * u32::from(a) + 255 * (255 - u32::from(a))) / 255;
                let num = gray * a + 255 * (255 - a);
                let fast = u32::from((num + 1 + (num >> 8)) >> 8);
                assert_eq!(fast, expected, "mismatch at gray={gray}, a={a}");
            }
        }
    }

    #[test]
    fn detects_qr_code_and_bounds() {
        let img = render_code_rgba(
            "https://github.com/TnZzZHlp/Slex",
            RxingFormat::QR_CODE,
            240,
            240,
            false,
        );
        let codes = detect_codes(&img);
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].format, BarcodeFormat::QrCode);
        assert_eq!(codes[0].content, "https://github.com/TnZzZHlp/Slex");
        assert_eq!(
            codes[0].url().as_deref(),
            Some("https://github.com/TnZzZHlp/Slex")
        );
        let b = codes[0].bounds.expect("qr bounds");
        assert!(b.width >= 100 && b.height >= 100, "unexpected bounds {b:?}");
    }

    #[test]
    fn detects_inverted_and_mixed_polarity_qr_codes() {
        let normal = render_code_rgba(
            "https://normal.example",
            RxingFormat::QR_CODE,
            180,
            180,
            false,
        );
        let inverted = render_code_rgba(
            "https://inverted.example",
            RxingFormat::QR_CODE,
            180,
            180,
            true,
        );

        let canvas_w = 440u32;
        let canvas_h = 240u32;
        let mut rgba = vec![128u8; (canvas_w as usize) * (canvas_h as usize) * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        blit(&mut rgba, canvas_w, &normal, 20, 30);
        blit(&mut rgba, canvas_w, &inverted, 240, 30);

        let combined = ImageData::new_rgba(canvas_w, canvas_h, rgba).expect("combined");
        let codes = detect_codes(&combined);
        assert_eq!(
            codes.len(),
            2,
            "expected both normal and inverted QR codes, got {codes:?}"
        );
        assert_eq!(codes[0].content, "https://normal.example");
        assert_eq!(codes[1].content, "https://inverted.example");
    }

    #[test]
    fn detects_multiple_inverted_qr_codes() {
        let inv1 = render_code_rgba("inv-one", RxingFormat::QR_CODE, 180, 180, true);
        let inv2 = render_code_rgba("inv-two", RxingFormat::QR_CODE, 180, 180, true);

        let canvas_w = 440u32;
        let canvas_h = 240u32;
        let mut rgba = vec![0u8; (canvas_w as usize) * (canvas_h as usize) * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        blit(&mut rgba, canvas_w, &inv1, 20, 30);
        blit(&mut rgba, canvas_w, &inv2, 240, 30);

        let combined = ImageData::new_rgba(canvas_w, canvas_h, rgba).expect("combined");
        let codes = detect_codes(&combined);
        assert_eq!(
            codes.len(),
            2,
            "expected both inverted QR codes, got {codes:?}"
        );
        assert_eq!(codes[0].content, "inv-one");
        assert_eq!(codes[1].content, "inv-two");
    }

    #[test]
    fn detects_transparent_background_qr_code() {
        let writer = MultiFormatWriter;
        let matrix = writer
            .encode("transparent-qr", &RxingFormat::QR_CODE, 200, 200)
            .expect("encode qr");
        let w = matrix.getWidth();
        let h = matrix.getHeight();
        let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for y in 0..h {
            for x in 0..w {
                if matrix.get(x, y) {
                    rgba.extend_from_slice(&[0, 0, 0, 255]);
                } else {
                    // Fully transparent background pixels.
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        let img = ImageData::new_rgba(w, h, rgba).expect("rgba");
        let codes = detect_codes(&img);
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].content, "transparent-qr");
    }

    #[test]
    fn detects_1d_code128_and_ean13() {
        let code128 = render_code_rgba("SLEX-2026-001", RxingFormat::CODE_128, 360, 120, false);
        let res128 = detect_codes(&code128);
        assert_eq!(res128.len(), 1);
        assert_eq!(res128[0].format, BarcodeFormat::Code128);
        assert_eq!(res128[0].content, "SLEX-2026-001");
        let b = res128[0].bounds.expect("1D bounds");
        assert!(
            b.height >= 20,
            "1D bounds should have visible height, got {b:?}"
        );

        let ean = render_code_rgba("6901234567892", RxingFormat::EAN_13, 320, 120, false);
        let res_ean = detect_codes(&ean);
        assert_eq!(res_ean.len(), 1);
        assert_eq!(res_ean[0].format, BarcodeFormat::Ean13);
        assert_eq!(res_ean[0].content, "6901234567892");
    }

    #[test]
    fn detects_multiple_codes_in_single_image_sorted() {
        let qr1 = render_code_rgba(
            "https://first.example",
            RxingFormat::QR_CODE,
            180,
            180,
            false,
        );
        let qr2 = render_code_rgba(
            "https://second.example",
            RxingFormat::QR_CODE,
            180,
            180,
            false,
        );

        let canvas_w = 440u32;
        let canvas_h = 240u32;
        let mut rgba = vec![255u8; (canvas_w as usize) * (canvas_h as usize) * 4];
        blit(&mut rgba, canvas_w, &qr1, 20, 30);
        blit(&mut rgba, canvas_w, &qr2, 240, 30);

        let combined = ImageData::new_rgba(canvas_w, canvas_h, rgba).expect("combined");
        let codes = detect_codes(&combined);
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].content, "https://first.example");
        assert_eq!(codes[1].content, "https://second.example");
    }

    #[test]
    fn spatial_dedup_keeps_non_overlapping_identical_payloads() {
        let mut codes = vec![
            DetectedCode {
                format: BarcodeFormat::QrCode,
                content: "same".into(),
                bounds: Some(Rect {
                    x: 10,
                    y: 10,
                    width: 60,
                    height: 60,
                }),
            },
            DetectedCode {
                format: BarcodeFormat::QrCode,
                content: "same".into(),
                bounds: Some(Rect {
                    x: 12,
                    y: 12,
                    width: 60,
                    height: 60,
                }),
            },
            DetectedCode {
                format: BarcodeFormat::QrCode,
                content: "same".into(),
                bounds: Some(Rect {
                    x: 200,
                    y: 10,
                    width: 60,
                    height: 60,
                }),
            },
        ];
        dedup_and_sort(&mut codes);
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].bounds.unwrap().x, 10);
        assert_eq!(codes[1].bounds.unwrap().x, 200);
    }

    #[test]
    fn extract_bounds_rejects_non_finite_and_single_point() {
        assert!(
            extract_bounds_from_points(
                [(f32::NAN, f32::NAN), (f32::INFINITY, 10.0)],
                &BarcodeFormat::QrCode,
                200,
                200
            )
            .is_none()
        );
        assert!(
            extract_bounds_from_points([(50.0, 50.0)], &BarcodeFormat::QrCode, 200, 200).is_none()
        );
    }

    #[test]
    fn cancellable_detect_exits_early_when_cancelled() {
        let img = render_code_rgba("should-not-decode", RxingFormat::QR_CODE, 200, 200, false);
        let codes = detect_codes_cancellable(&img, || true);
        assert_eq!(codes.len(), 0);
    }

    #[test]
    fn url_validation_rejects_unsafe_and_malformed_authorities() {
        let make = |s: &str| DetectedCode {
            format: BarcodeFormat::QrCode,
            content: s.to_string(),
            bounds: None,
        };
        assert_eq!(
            make("https://example.com/a?b=1").url().as_deref(),
            Some("https://example.com/a?b=1")
        );
        assert_eq!(
            make("HTTP://EXAMPLE.COM").url().as_deref(),
            Some("http://example.com/")
        );
        assert_eq!(
            make("http://例え.jp/path").url().as_deref(),
            Some("http://xn--r8jz45g.jp/path")
        );
        assert_eq!(make("javascript:alert(1)").url(), None);
        assert_eq!(make("file:///etc/passwd").url(), None);
        assert_eq!(make("https://example.com\nmalicious").url(), None);
        assert_eq!(make("https://").url(), None);
        assert_eq!(make("https://:443").url(), None);
        assert_eq!(make("https://@").url(), None);
        assert_eq!(make("https://example.com:invalid").url(), None);
        assert_eq!(
            make("https://trusted.example@untrusted.example").url(),
            None
        );
        assert_eq!(make("https:example.com").url(), None);
        assert_eq!(make("https:/example.com").url(), None);
        assert_eq!(make(r"https:\\example.com").url(), None);
    }

    #[test]
    fn detects_two_identical_qr_codes_at_distinct_positions_end_to_end() {
        let qr = render_code_rgba(
            "identical-qr-payload",
            RxingFormat::QR_CODE,
            180,
            180,
            false,
        );
        let canvas_w = 460u32;
        let canvas_h = 240u32;
        let mut rgba = vec![255u8; (canvas_w as usize) * (canvas_h as usize) * 4];
        blit(&mut rgba, canvas_w, &qr, 20, 30);
        blit(&mut rgba, canvas_w, &qr, 260, 30);

        let combined = ImageData::new_rgba(canvas_w, canvas_h, rgba).expect("combined");
        let codes = detect_codes(&combined);
        assert_eq!(
            codes.len(),
            2,
            "expected both identical QR codes, got {codes:?}"
        );
        assert_eq!(codes[0].content, "identical-qr-payload");
        assert_eq!(codes[1].content, "identical-qr-payload");
        assert!(codes[0].bounds.unwrap().x < codes[1].bounds.unwrap().x);
    }

    #[test]
    fn wifi_payload_parses_escaped_mixed_case_and_preserves_unknown_escapes() {
        let code = DetectedCode {
            format: BarcodeFormat::QrCode,
            content: r"Wifi:T:WPA;S:Office\;5G;P:p\\ass\:123\x\;H:true;;".into(),
            bounds: None,
        };
        let wifi = code.parse_wifi().expect("wifi payload");
        assert_eq!(wifi.ssid, "Office;5G");
        assert_eq!(wifi.password.as_deref(), Some(r"p\ass:123\x;H:true"));
        assert_eq!(wifi.auth_type.as_deref(), Some("WPA"));

        let trailing = DetectedCode {
            format: BarcodeFormat::QrCode,
            content: r"WIFI:S:Net;P:abc\;;".into(),
            bounds: None,
        };
        assert_eq!(
            trailing.parse_wifi().unwrap().password.as_deref(),
            Some("abc;")
        );
    }
}
