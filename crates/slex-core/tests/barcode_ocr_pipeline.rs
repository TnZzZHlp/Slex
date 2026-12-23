use std::time::Duration;

use rxing::{BarcodeFormat as RxingFormat, MultiFormatWriter, Writer};
use slex_core::config::{OcrBackendConfig, OcrEngineConfig};
use slex_core::{
    AppConfig, BackendCommand, BackendEvent, BackendHandle, BarcodeFormat, ImageData, OcrMode,
};

fn render_qr_rgba(content: &str, size: i32) -> ImageData {
    let writer = MultiFormatWriter;
    let matrix = writer
        .encode(content, &RxingFormat::QR_CODE, size, size)
        .expect("encode qr");
    let w = matrix.getWidth();
    let h = matrix.getHeight();
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for y in 0..h {
        for x in 0..w {
            let px = if matrix.get(x, y) { 0u8 } else { 255u8 };
            rgba.extend_from_slice(&[px, px, px, 255]);
        }
    }
    ImageData::new_rgba(w, h, rgba).expect("valid rgba")
}

#[tokio::test]
async fn run_ocr_detects_qr_in_parallel_even_when_ocr_text_is_empty() {
    let mut cfg = AppConfig::default();
    cfg.cache.enabled = false;
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "mock_empty".into(),
        name: "Mock Empty OCR".into(),
        enabled: true,
        kind: OcrBackendConfig::Mock {
            fixed_text: String::new(),
        },
    }];

    let mut backend = BackendHandle::spawn(cfg, None, None).expect("spawn backend");
    let qr_img = render_qr_rgba("https://slex.example/qr-only", 240);

    backend
        .send(BackendCommand::RunOcr {
            image: qr_img,
            crop: None,
            mode: OcrMode::TranslateAndShow,
            language_hint: None,
            engine_id: Some("mock_empty".into()),
            client_seq: 1,
            bypass_cache: false,
        })
        .expect("send RunOcr");

    let mut got_completed = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
        .await
        .expect("timeout waiting for event")
    {
        if let BackendEvent::OcrCompleted {
            text,
            codes,
            from_cache,
            ..
        } = ev
        {
            assert_eq!(text, "");
            assert!(!from_cache);
            assert_eq!(codes.len(), 1);
            assert_eq!(codes[0].format, BarcodeFormat::QrCode);
            assert_eq!(codes[0].content, "https://slex.example/qr-only");
            assert!(codes[0].bounds.is_some());
            got_completed = true;
            break;
        }
    }
    assert!(got_completed, "expected OcrCompleted event with QR code");
    assert!(backend.shutdown_and_wait(Duration::from_secs(2)));
}

struct FailingOcrEngine;

#[async_trait::async_trait]
impl slex_core::OcrEngine for FailingOcrEngine {
    fn id(&self) -> &'static str {
        "failing_native"
    }

    fn name(&self) -> &'static str {
        "Failing Native OCR"
    }

    async fn recognize(
        &self,
        _image: &ImageData,
        _language_hint: Option<&str>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> slex_core::CoreResult<slex_core::OcrResult> {
        Err(slex_core::CoreError::Ocr(
            "simulated remote OCR outage".into(),
        ))
    }
}

#[tokio::test]
async fn run_ocr_failure_still_preserves_locally_decoded_codes() {
    let mut cfg = AppConfig::default();
    cfg.cache.enabled = false;
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "system_native".into(),
        name: "System Native".into(),
        enabled: true,
        kind: OcrBackendConfig::SystemNative {
            language_hint: None,
        },
    }];

    let failing_engine: std::sync::Arc<dyn slex_core::OcrEngine> =
        std::sync::Arc::new(FailingOcrEngine);
    let mut backend = BackendHandle::spawn(cfg, Some(failing_engine), None).expect("spawn backend");
    let qr_img = render_qr_rgba("https://slex.example/survives-ocr-error", 240);

    backend
        .send(BackendCommand::RunOcr {
            image: qr_img,
            crop: None,
            mode: OcrMode::TranslateAndShow,
            language_hint: None,
            engine_id: Some("system_native".into()),
            client_seq: 1,
            bypass_cache: false,
        })
        .expect("send RunOcr");

    let mut saw_failed_with_codes = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
        .await
        .expect("timeout")
    {
        if let BackendEvent::OcrFailed { codes, error, .. } = ev {
            assert!(error.contains("simulated remote OCR outage"));
            assert_eq!(codes.len(), 1);
            assert_eq!(codes[0].format, BarcodeFormat::QrCode);
            assert_eq!(codes[0].content, "https://slex.example/survives-ocr-error");
            saw_failed_with_codes = true;
            break;
        }
    }
    assert!(
        saw_failed_with_codes,
        "expected OcrFailed carrying decoded QR code"
    );
    assert!(backend.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn rapid_superseded_ocr_requests_cancel_cleanly_and_shutdown_promptly() {
    let mut cfg = AppConfig::default();
    cfg.cache.enabled = false;
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "mock_empty".into(),
        name: "Mock Empty".into(),
        enabled: true,
        kind: OcrBackendConfig::Mock {
            fixed_text: String::new(),
        },
    }];

    let mut backend = BackendHandle::spawn(cfg, None, None).expect("spawn backend");
    let qr_img = render_qr_rgba("https://slex.example/rapid-final", 240);

    for seq in 1..=8u64 {
        backend
            .send(BackendCommand::RunOcr {
                image: qr_img.clone(),
                crop: None,
                mode: OcrMode::SilentCopyToClipboard,
                language_hint: None,
                engine_id: Some("mock_empty".into()),
                client_seq: seq,
                bypass_cache: true,
            })
            .expect("send RunOcr");
    }

    let mut saw_latest = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
        .await
        .expect("timeout")
    {
        if let BackendEvent::OcrCompleted {
            client_seq, codes, ..
        } = ev
            && client_seq == 8
        {
            assert_eq!(codes.len(), 1);
            assert_eq!(codes[0].content, "https://slex.example/rapid-final");
            saw_latest = true;
            break;
        }
    }
    assert!(
        saw_latest,
        "expected latest superseded OCR request to complete"
    );
    assert!(backend.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn run_ocr_cache_hit_still_returns_detected_codes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache_path = tmp.path().join("cache.db");

    let mut cfg = AppConfig::default();
    cfg.cache.enabled = true;
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "mock_text".into(),
        name: "Mock Text OCR".into(),
        enabled: true,
        kind: OcrBackendConfig::Mock {
            fixed_text: "Invoice #42".into(),
        },
    }];
    cfg.translators.clear();

    let mut backend =
        BackendHandle::spawn_with_cache(cfg, None, Some(cache_path), None).expect("spawn backend");
    let qr_img = render_qr_rgba("https://slex.example/cached", 240);

    // First run populates OCR cache.
    backend
        .send(BackendCommand::RunOcr {
            image: qr_img.clone(),
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: Some("mock_text".into()),
            client_seq: 1,
            bypass_cache: false,
        })
        .expect("send first RunOcr");

    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
            .await
            .expect("timeout")
            .expect("event");
        if let BackendEvent::OcrCompleted {
            text,
            codes,
            from_cache,
            ..
        } = ev
        {
            assert_eq!(text, "Invoice #42");
            assert!(!from_cache);
            assert_eq!(codes.len(), 1);
            assert_eq!(codes[0].content, "https://slex.example/cached");
            break;
        }
    }

    // Second run hits SQLite OCR cache and MUST still include the locally decoded QR code.
    backend
        .send(BackendCommand::RunOcr {
            image: qr_img,
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: Some("mock_text".into()),
            client_seq: 2,
            bypass_cache: false,
        })
        .expect("send second RunOcr");

    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
            .await
            .expect("timeout")
            .expect("event");
        if let BackendEvent::OcrCompleted {
            text,
            codes,
            from_cache,
            ..
        } = ev
        {
            assert_eq!(text, "Invoice #42");
            assert!(from_cache, "expected second OCR call to hit cache");
            assert_eq!(codes.len(), 1);
            assert_eq!(codes[0].content, "https://slex.example/cached");
            break;
        }
    }

    assert!(backend.shutdown_and_wait(Duration::from_secs(2)));
}

struct GatedOcrEngine {
    entered: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl slex_core::OcrEngine for GatedOcrEngine {
    fn id(&self) -> &'static str {
        "gated_vlm"
    }

    fn name(&self) -> &'static str {
        "Gated VLM OCR"
    }

    async fn recognize(
        &self,
        _image: &ImageData,
        _language_hint: Option<&str>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> slex_core::CoreResult<slex_core::OcrResult> {
        self.entered.notify_one();
        tokio::select! {
            () = cancel.cancelled() => Err(slex_core::CoreError::Cancelled),
            () = self.release.notified() => Ok(slex_core::OcrResult {
                text: "Gated VLM text".into(),
                blocks: Vec::new(),
                detected_language: Some("en".into()),
                latency_ms: 5,
            }),
        }
    }
}

#[tokio::test]
async fn barcode_event_streams_immediately_before_slow_ocr_finishes() {
    let mut cfg = AppConfig::default();
    cfg.cache.enabled = false;
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "system_native".into(),
        name: "Gated VLM".into(),
        enabled: true,
        kind: OcrBackendConfig::SystemNative {
            language_hint: None,
        },
    }];

    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let gated_engine: std::sync::Arc<dyn slex_core::OcrEngine> =
        std::sync::Arc::new(GatedOcrEngine {
            entered: std::sync::Arc::clone(&entered),
            release: std::sync::Arc::clone(&release),
        });
    let mut backend = BackendHandle::spawn(cfg, Some(gated_engine), None).expect("spawn backend");
    let qr_img = render_qr_rgba("https://slex.example/fast-qr", 240);

    backend
        .send(BackendCommand::RunOcr {
            image: qr_img,
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: Some("system_native".into()),
            client_seq: 7,
            bypass_cache: false,
        })
        .expect("send RunOcr");

    // 1. OcrStarted arrives first and binds request_id & client_seq.
    let ev1 = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
        .await
        .expect("timeout waiting for OcrStarted")
        .expect("event");
    let started_req_id = match ev1 {
        BackendEvent::OcrStarted {
            request_id,
            client_seq,
            ..
        } => {
            assert_eq!(client_seq, 7);
            request_id
        }
        other => panic!("expected OcrStarted first, got {other:?}"),
    };

    // Wait until the gated OCR engine is definitely blocked inside `recognize`.
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("timeout waiting for gated OCR to enter");

    // 2. OcrCodesDetected arrives immediately while OCR is still blocked behind `release`.
    let ev2 = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
        .await
        .expect("timeout waiting for OcrCodesDetected while OCR is blocked")
        .expect("event");
    let detected_codes = match ev2 {
        BackendEvent::OcrCodesDetected {
            request_id,
            client_seq,
            codes,
        } => {
            assert_eq!(request_id, started_req_id);
            assert_eq!(client_seq, 7);
            assert_eq!(codes.len(), 1);
            assert_eq!(codes[0].format, BarcodeFormat::QrCode);
            assert_eq!(codes[0].content, "https://slex.example/fast-qr");
            codes
        }
        other => panic!("expected OcrCodesDetected while OCR blocked, got {other:?}"),
    };

    // 3. No OcrCompleted (and no duplicate OcrCodesDetected) may arrive before releasing OCR.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), backend.recv_event())
            .await
            .is_err(),
        "no further OCR event should arrive while OCR engine is still gated"
    );

    // 4. Release the OCR engine and verify OcrCompleted carries matching request_id & codes.
    release.notify_one();
    let ev3 = tokio::time::timeout(Duration::from_secs(5), backend.recv_event())
        .await
        .expect("timeout waiting for OcrCompleted")
        .expect("event");
    match ev3 {
        BackendEvent::OcrCompleted {
            request_id,
            client_seq,
            text,
            codes,
            ..
        } => {
            assert_eq!(request_id, started_req_id);
            assert_eq!(client_seq, 7);
            assert_eq!(text, "Gated VLM text");
            assert_eq!(codes, detected_codes);
        }
        other => panic!("expected OcrCompleted after releasing OCR, got {other:?}"),
    }

    assert!(backend.shutdown_and_wait(Duration::from_secs(2)));
}
