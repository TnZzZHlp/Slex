#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::hint::black_box;
use std::time::{Duration, Instant};

use rxing::{BarcodeFormat as RxingFormat, MultiFormatWriter, Writer};

use crate::cache::{CacheStore, ocr_cache_key};
use crate::ocr::barcode::{bench_rgba_to_luma8, detect_codes};
use crate::ocr::paddle_local::bench_hooks;
use crate::text::{TextCleanOptions, clean_text};
use crate::translator::openai::SseDecoder;
use crate::types::{ImageData, Rect};

fn bench<F: FnMut()>(name: &str, warmup: usize, iters: usize, mut f: F) {
    for _ in 0..warmup {
        f();
    }
    let mut times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        times.push(t0.elapsed());
    }
    times.sort();
    let min = times[0];
    let med = times[iters / 2];
    let total: Duration = times.iter().sum();
    let mean = total / u32::try_from(iters).unwrap_or(1);
    eprintln!(
        "{name:<42} | median: {:>9.3} ms | min: {:>9.3} ms | mean: {:>9.3} ms",
        med.as_secs_f64() * 1000.0,
        min.as_secs_f64() * 1000.0,
        mean.as_secs_f64() * 1000.0,
    );
}

fn make_synthetic_screenshot(w: u32, h: u32, alpha: u8) -> ImageData {
    let mut rgba = vec![245u8; (w as usize) * (h as usize) * 4];
    for y in 0..h {
        let is_text_row = (y % 32) >= 8 && (y % 32) < 22;
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            if is_text_row && ((x / 4 + y / 3) % 5 == 0) {
                rgba[idx] = 28;
                rgba[idx + 1] = 32;
                rgba[idx + 2] = 38;
            } else {
                rgba[idx] = ((x * 7 + y * 3) & 0x1f) as u8 + 220;
                rgba[idx + 1] = ((x * 5 + y * 11) & 0x1f) as u8 + 220;
                rgba[idx + 2] = ((x * 13 + y * 2) & 0x1f) as u8 + 220;
            }
            rgba[idx + 3] = alpha;
        }
    }
    ImageData::new_rgba(w, h, rgba).expect("synthetic screenshot")
}

fn make_qr_screenshot(w: u32, h: u32) -> ImageData {
    let mut img = make_synthetic_screenshot(w, h, 255).into_rgba();
    let writer = MultiFormatWriter;
    for (idx, (content, invert, ox, oy)) in [
        ("https://github.com/TnZzZHlp/Slex", false, 80u32, 80u32),
        ("https://inverted.slex.example/qr", true, 420u32, 80u32),
    ]
    .into_iter()
    .enumerate()
    {
        let _ = idx;
        let mat = writer
            .encode(content, &RxingFormat::QR_CODE, 200, 200)
            .expect("encode qr");
        for y in 0..mat.getHeight() {
            for x in 0..mat.getWidth() {
                let dark = mat.get(x, y) ^ invert;
                let c = if dark { 0u8 } else { 255u8 };
                let di = (((oy + y) * w + (ox + x)) * 4) as usize;
                img[di] = c;
                img[di + 1] = c;
                img[di + 2] = c;
                img[di + 3] = 255;
            }
        }
    }
    ImageData::new_rgba(w, h, img).expect("qr screenshot")
}

#[test]
#[ignore = "manual performance benchmark suite"]
fn run_all_perf_benchmarks() {
    eprintln!("\n==================== SLEX PERFORMANCE BENCHMARKS ====================");

    let img_1080p = make_synthetic_screenshot(1920, 1080, 255);
    let img_1080p_alpha = make_synthetic_screenshot(1920, 1080, 200);
    let img_4k = make_synthetic_screenshot(3840, 2160, 255);
    let img_qr = make_qr_screenshot(1280, 720);

    // 1. PP-OCRv6 Local Pipeline
    bench("paddle::preprocess_det (1080p)", 2, 15, || {
        black_box(bench_hooks::bench_preprocess_det(black_box(&img_1080p)));
    });
    bench("paddle::preprocess_det (4K)", 1, 10, || {
        black_box(bench_hooks::bench_preprocess_det(black_box(&img_4k)));
    });

    // Synthetic DB probability map: 960x544 with 30 text lines
    let (pw, ph) = (960usize, 544usize);
    let mut prob = vec![0.02f32; pw * ph];
    for line in 0..30usize {
        let y0 = 12 + line * 17;
        let y1 = (y0 + 10).min(ph - 2);
        let x0 = 24 + (line % 3) * 15;
        let x1 = (x0 + 380 + (line % 5) * 80).min(pw - 10);
        for y in y0..y1 {
            let slant = (y - y0) / 3;
            for x in (x0 + slant)..(x1 + slant).min(pw) {
                prob[y * pw + x] = 0.88;
            }
        }
    }
    bench("paddle::db_postprocess (960x544, 30L)", 2, 15, || {
        black_box(bench_hooks::bench_db_postprocess(
            black_box(&prob),
            pw,
            ph,
            1920,
            1080,
        ));
    });

    bench("paddle::fill_rotated_crop (6x 48x480)", 2, 20, || {
        black_box(bench_hooks::bench_fill_crops(black_box(&img_1080p), 6));
    });

    let num_classes = 18_385usize;
    let time_steps = 80usize;
    let dict: Vec<String> = (0..(num_classes - 1)).map(|i| format!("c{i}")).collect();
    let mut logits = vec![-2.0f32; time_steps * num_classes];
    for t in 0..time_steps {
        let winner = if t % 3 == 0 { 0 } else { (t * 137) % num_classes };
        logits[t * num_classes + winner] = 0.95;
    }
    bench("paddle::ctc_decode (20 lines x 80x18385)", 2, 10, || {
        let mut acc = 0usize;
        for _ in 0..20 {
            let (len, _) = bench_hooks::bench_ctc_decode(
                black_box(&logits),
                time_steps,
                num_classes,
                &dict,
            );
            acc += len;
        }
        black_box(acc);
    });

    // 2. Barcode / QR
    bench("barcode::rgba_to_luma8 (1080p opaque)", 2, 20, || {
        black_box(bench_rgba_to_luma8(black_box(img_1080p.rgba())));
    });
    bench("barcode::rgba_to_luma8 (1080p alpha)", 2, 20, || {
        black_box(bench_rgba_to_luma8(black_box(img_1080p_alpha.rgba())));
    });
    bench("barcode::detect_codes (720p 2 QRs)", 1, 7, || {
        let res = detect_codes(black_box(&img_qr));
        assert_eq!(res.len(), 2);
        black_box(res);
    });
    bench("barcode::detect_codes (1080p no code)", 1, 5, || {
        let res = detect_codes(black_box(&img_1080p));
        black_box(res);
    });

    // 3. ImageData & PNG
    bench("image::clone (1080p)", 5, 50, || {
        black_box(black_box(&img_1080p).clone());
    });
    bench("image::crop (1080p -> 960x540)", 3, 30, || {
        black_box(
            img_1080p
                .crop(Rect {
                    x: 200,
                    y: 200,
                    width: 960,
                    height: 540,
                })
                .unwrap(),
        );
    });
    let png_bytes = img_1080p.to_png_bytes().unwrap();
    bench("image::to_png_bytes (1080p)", 1, 7, || {
        black_box(img_1080p.to_png_bytes().unwrap());
    });
    bench("image::from_png_bytes (1080p)", 1, 7, || {
        black_box(ImageData::from_png_bytes(black_box(&png_bytes)).unwrap());
    });
    bench("image::to_png_base64_data_url (1080p)", 1, 5, || {
        black_box(img_1080p.to_png_base64_data_url().unwrap());
    });

    // 4. SQLite Cache
    let tmp = tempfile::tempdir().unwrap();
    let store = CacheStore::open(&tmp.path().join("bench-cache.db")).unwrap();
    for i in 0..500u32 {
        store
            .put_translation(
                &format!("key-{i:04}"),
                "openai",
                "en",
                "zh-CN",
                "这是一段缓存的翻译结果文本。",
                168,
                2000,
            )
            .unwrap();
    }
    bench("cache::get_translation (hit, 500 rows)", 10, 200, || {
        black_box(store.get_translation("key-0250", 168).unwrap());
    });
    bench("cache::touch_translation (500 rows)", 5, 50, || {
        store.touch_translation("key-0250").unwrap();
    });
    let mut put_idx = 500u32;
    bench("cache::put_translation (500 rows)", 5, 50, || {
        put_idx += 1;
        store
            .put_translation(
                &format!("key-{put_idx:04}"),
                "openai",
                "en",
                "zh-CN",
                "新写入的翻译结果。",
                168,
                2000,
            )
            .unwrap();
    });
    bench("cache::ocr_cache_key (1080p)", 2, 20, || {
        black_box(ocr_cache_key("fp-small-v2", Some("zh-Hans"), &img_1080p));
    });

    // 5. Text cleaning
    let sample_doc = "# Slex Performance Architecture\r\n\r\n\
        This is a trans-\r\nlation tool built\r\nfor extreme speed and zero-latency\r\nfeedback across multiple engines.\r\n\r\n\
        - First bullet item with   extra   spaces\r\n\
        - Second bullet item\r\n\r\n\
        ```rust\r\nfn parseHTTPResponse_with_retry(x: i32) -> i32 { x + 1 }\r\n```\r\n\r\n\
        这是一段被\r\n强制换行的中文\r\n段落内容，包含   多余空格。\r\n\r\n"
        .repeat(12);
    let opts_default = TextCleanOptions::default();
    let opts_split = TextCleanOptions {
        split_identifiers: true,
        ..Default::default()
    };
    bench("text::clean_text (4KB doc, default)", 10, 200, || {
        black_box(clean_text(black_box(&sample_doc), &opts_default));
    });
    bench("text::clean_text (4KB doc, split_id)", 10, 200, || {
        black_box(clean_text(black_box(&sample_doc), &opts_split));
    });

    // 6. SSE Decoder
    let mut sse_stream = Vec::new();
    for i in 0..500u32 {
        sse_stream.extend_from_slice(
            format!(
                "data: {{\"id\":\"chatcmpl-123\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o-mini\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"token{i} \"}},\"finish_reason\":null}}]}}\n\n"
            )
            .as_bytes(),
        );
    }
    sse_stream.extend_from_slice(b"data: [DONE]\n\n");
    bench("sse::decode (500 OpenAI chunks)", 5, 50, || {
        let mut dec = SseDecoder::new("openai");
        let mut count = 0usize;
        for chunk in sse_stream.chunks(256) {
            count += dec.push_chunk(chunk).unwrap().len();
        }
        count += dec.finish().unwrap().len();
        black_box(count);
    });

    eprintln!("=====================================================================\n");
}
