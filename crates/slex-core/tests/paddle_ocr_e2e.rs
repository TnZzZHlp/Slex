use std::sync::Arc;

use reqwest::Client;
use slex_core::config::{ModelDownloadSource, PaddleOcrModelVariant};
use slex_core::ocr::paddle_local::{PaddleOcrLocalEngine, PaddleOcrModelRegistry};
use slex_core::ocr::paddle_models::{delete_variant_models, download_variant_and_runtime};
use slex_core::ocr::OcrEngine;
use slex_core::types::ImageData;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

/// Renders crisp black-on-white uppercase bitmap text (`HELLO 2026`) into an RGBA8 image.
fn render_test_text_image() -> ImageData {
    // 5x7 glyphs for H, E, L, O, space, 2, 0, 6
    const GLYPHS: &[(char, [u8; 7])] = &[
        ('H', [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001]),
        ('E', [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111]),
        ('L', [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111]),
        ('O', [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110]),
        (' ', [0, 0, 0, 0, 0, 0, 0]),
        ('2', [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111]),
        ('0', [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110]),
        ('6', [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110]),
    ];

    let text = "HELLO 2026";
    let scale = 6u32;
    let char_w = 5 * scale;
    let gap = 2 * scale;
    let margin_x = 40u32;
    let margin_y = 40u32;
    let width = margin_x * 2 + u32::try_from(text.len()).unwrap() * (char_w + gap);
    let height = margin_y * 2 + 7 * scale;
    let mut rgba = vec![255u8; (width * height * 4) as usize];

    for (i, ch) in text.chars().enumerate() {
        let Some((_, rows)) = GLYPHS.iter().find(|(c, _)| *c == ch) else {
            continue;
        };
        let ox = margin_x + u32::try_from(i).unwrap() * (char_w + gap);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = ox + rx * scale + sx;
                            let py = margin_y + u32::try_from(ry).unwrap() * scale + sy;
                            let idx = ((py * width + px) * 4) as usize;
                            rgba[idx] = 10;
                            rgba[idx + 1] = 10;
                            rgba[idx + 2] = 10;
                            rgba[idx + 3] = 255;
                        }
                    }
                }
            }
        }
    }

    ImageData::new_rgba(width, height, rgba).unwrap()
}

/// Real end-to-end test: downloads verified ONNX Runtime + PP-OCRv6_tiny, runs real ONNX
/// detection & recognition on a rendered image, and verifies session invalidation after delete.
#[tokio::test]
#[ignore = "requires network access to download ONNX Runtime and PP-OCRv6_tiny models"]
async fn real_pp_ocrv6_tiny_download_infer_and_invalidate() {
    let dir = tempdir().unwrap();
    let http = Client::builder().build().unwrap();
    let cancel = CancellationToken::new();

    let snap = download_variant_and_runtime(
        &http,
        dir.path(),
        PaddleOcrModelVariant::Tiny,
        ModelDownloadSource::ModelScope,
        &cancel,
        |upd| {
            eprintln!(
                "[download] {} {}/{:?}",
                upd.stage, upd.downloaded_bytes, upd.total_bytes
            );
        },
    )
    .await
    .expect("download runtime + tiny model");
    assert!(snap.is_variant_runnable(PaddleOcrModelVariant::Tiny));

    let registry = Arc::new(PaddleOcrModelRegistry::new());
    let engine = PaddleOcrLocalEngine::new(
        "e2e_tiny".into(),
        "PP-OCRv6 Tiny E2E".into(),
        PaddleOcrModelVariant::Tiny,
        Some(dir.path().to_path_buf()),
        Arc::clone(&registry),
    );

    let img = render_test_text_image();
    let res = engine
        .recognize(&img, None, CancellationToken::new())
        .await
        .expect("real PP-OCRv6_tiny inference");
    eprintln!(
        "[e2e] recognized={:?}, blocks={}, latency={}ms",
        res.text,
        res.blocks.len(),
        res.latency_ms
    );

    let upper = res.text.to_ascii_uppercase();
    assert!(
        upper.contains("HELLO") && upper.contains("2026"),
        "expected recognized text to contain HELLO and 2026, got: {:?}",
        res.text
    );

    // Deleting model + invalidating registry must immediately evict the cached ONNX session.
    delete_variant_models(dir.path(), PaddleOcrModelVariant::Tiny).unwrap();
    registry.invalidate(PaddleOcrModelVariant::Tiny).await;
    let err = engine
        .recognize(&img, None, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("尚未下载或完整性校验未通过"),
        "expected missing model error after delete+invalidate, got: {err}"
    );
}
