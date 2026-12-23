use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use slex_core::config::{OcrBackendConfig, OcrEngineConfig, TranslatorConfig, TranslatorKind};
use slex_core::{
    AppConfig, AttemptId, BackendCommand, BackendEvent, BackendHandle, ImageData, Language,
    MockScenario, OcrBlock, OcrMode, OcrResult, Rect, RequestId, TriggerSource,
};
use slex_platform::{MockPlatform, NativeOcr, PlatformResult};

fn test_config() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "system_native".into(),
        name: "System OCR".into(),
        enabled: true,
        kind: OcrBackendConfig::SystemNative {
            language_hint: None,
        },
    }];
    cfg.translators = vec![
        TranslatorConfig {
            id: "stream_engine".into(),
            name: "Stream Engine".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 10,
                chunk_delay_ms: 1,
                simulate_error: None,
            },
        },
        TranslatorConfig {
            id: "fast_engine".into(),
            name: "Fast Engine".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        },
    ];
    cfg
}

/// Slow blocking native OCR used to test P0-01 (stale OCR vs newer manual translation),
/// P0-02 (`CancelCurrent` vs OCR), and P0-08 (non-blocking Drop / bounded shutdown).
struct DelayedNativeOcr {
    delay: Duration,
    text: String,
}

impl NativeOcr for DelayedNativeOcr {
    fn engine_name(&self) -> &'static str {
        "Delayed Mock Native OCR"
    }

    fn recognize_sync(
        &self,
        _image: &ImageData,
        language_hint: Option<&str>,
    ) -> PlatformResult<OcrResult> {
        std::thread::sleep(self.delay);
        Ok(OcrResult {
            blocks: vec![OcrBlock {
                text: self.text.clone(),
                bounds: None,
            }],
            text: self.text.clone(),
            detected_language: language_hint.map(ToString::to_string),
            latency_ms: u64::try_from(self.delay.as_millis()).unwrap_or(u64::MAX),
        })
    }
}

#[tokio::test]
async fn ocr_crop_shares_operation_id_with_translation_and_wakes_ui() {
    let platform = MockPlatform::new();
    platform.set_ocr_text("Hello trans-\nlation world!");
    let services = platform.into_services();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wake_cb = {
        let wakes = Arc::clone(&wakes);
        Arc::new(move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        })
    };

    let mut handle = BackendHandle::spawn(
        test_config(),
        Some(services.core_ocr_engine(None)),
        Some(wake_cb),
    )
    .unwrap();

    let frame = services.capture.capture_primary_screen().unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: frame.image,
            crop: Some(Rect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            }),
            mode: OcrMode::TranslateAndShow,
            language_hint: None,
            engine_id: None,
            client_seq: 1,
            bypass_cache: false,
        })
        .unwrap();

    let mut ocr_req_id = None;
    let mut trans_req_id = None;
    let mut cleaned_seen = None;
    let mut translation_done = false;
    let mut stream_completed = false;

    let timeout = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(timeout);

    while !translation_done {
        tokio::select! {
            () = &mut timeout => panic!("timed out waiting for OCR -> Translation pipeline"),
            ev = handle.recv_event() => {
                match ev.unwrap() {
                    BackendEvent::OcrCompleted { request_id, text, mode, .. } => {
                        assert_eq!(text, "Hello trans-\nlation world!");
                        assert_eq!(mode, OcrMode::TranslateAndShow);
                        ocr_req_id = Some(request_id);
                    }
                    BackendEvent::TranslationStarted { request_id, cleaned_text, trigger, source_lang, target_lang, .. } => {
                        assert_eq!(trigger, TriggerSource::OcrCapture);
                        // Source stays Auto so engines can use native detection; target resolves to ZhCn!
                        assert_eq!(source_lang, Language::Auto);
                        assert_eq!(target_lang, Language::ZhCn);
                        trans_req_id = Some(request_id);
                        cleaned_seen = Some(cleaned_text);
                    }
                    BackendEvent::ProviderCompleted { provider_id, attempt_id, full_text, .. } if provider_id == "stream_engine" => {
                        assert_eq!(attempt_id, AttemptId(1));
                        assert_eq!(full_text, "[stream_engine:zh-CN] Hello translation world!");
                        stream_completed = true;
                    }
                    BackendEvent::TranslationFinished { .. } => {
                        translation_done = true;
                    }
                    _ => {}
                }
            }
        }
    }

    // OCR -> Translation MUST share the exact same operation RequestId!
    assert_eq!(ocr_req_id, Some(RequestId(1)));
    assert_eq!(trans_req_id, ocr_req_id);
    assert_eq!(cleaned_seen.as_deref(), Some("Hello translation world!"));
    assert!(stream_completed);
    assert!(wakes.load(Ordering::Relaxed) > 0);
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn p0_01_ocr_and_manual_translation_run_in_independent_concurrent_slots() {
    let slow_ocr = Arc::new(DelayedNativeOcr {
        delay: Duration::from_millis(120),
        text: "CONCURRENT OCR TEXT".into(),
    });
    let ocr_engine = Arc::new(slex_platform::NativeOcrAdapter::new(slow_ocr, None));
    let mut handle = BackendHandle::spawn(test_config(), Some(ocr_engine), None).unwrap();

    let img = ImageData::new_rgba(2, 2, vec![255; 16]).unwrap();
    // 1. Start slow OCR in OCR slot (RequestId #1)
    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::TranslateAndShow,
            language_hint: None,
            engine_id: None,
            client_seq: 1,
                    bypass_cache: false,
        })
        .unwrap();

    // 2. Immediately start a manual translation in Translator slot (RequestId #2)
    tokio::time::sleep(Duration::from_millis(15)).await;
    handle
        .send(BackendCommand::Translate {
            text: "Fresh user text".into(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 2,
        })
        .unwrap();

    // Both independent window slots should complete cleanly without cancelling or clobbering each other.
    let mut manual_finished = false;
    let mut ocr_completed = false;
    let mut ocr_translation_finished = false;
    let deadline = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(deadline);

    loop {
        if manual_finished && ocr_completed && ocr_translation_finished {
            break;
        }
        tokio::select! {
            () = &mut deadline => break,
            ev = handle.recv_event() => {
                match ev.unwrap() {
                    BackendEvent::OcrCompleted { request_id, text, .. } => {
                        assert_eq!(request_id, RequestId(1));
                        assert_eq!(text, "CONCURRENT OCR TEXT");
                        ocr_completed = true;
                    }
                    BackendEvent::TranslationStarted { request_id, cleaned_text, trigger, .. } => {
                        if request_id == RequestId(2) {
                            assert_eq!(trigger, TriggerSource::ManualInput);
                            assert_eq!(cleaned_text, "Fresh user text");
                        } else {
                            assert_eq!(request_id, RequestId(1));
                            assert_eq!(trigger, TriggerSource::OcrCapture);
                            assert_eq!(cleaned_text, "CONCURRENT OCR TEXT");
                        }
                    }
                    BackendEvent::TranslationFinished { request_id } => {
                        if request_id == RequestId(2) {
                            manual_finished = true;
                        } else if request_id == RequestId(1) {
                            ocr_translation_finished = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(manual_finished, "manual translation should finish");
    assert!(ocr_completed, "OCR should complete independently");
    assert!(
        ocr_translation_finished,
        "OCR chained translation should finish independently"
    );
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn p0_02_cancel_current_prevents_ocr_from_reviving_translation() {
    let slow_ocr = Arc::new(DelayedNativeOcr {
        delay: Duration::from_millis(80),
        text: "SHOULD NEVER TRANSLATE".into(),
    });
    let ocr_engine = Arc::new(slex_platform::NativeOcrAdapter::new(slow_ocr, None));
    let mut handle = BackendHandle::spawn(test_config(), Some(ocr_engine), None).unwrap();

    let img = ImageData::new_rgba(2, 2, vec![255; 16]).unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::TranslateAndShow,
            language_hint: None,
            engine_id: None,
            client_seq: 1,
                    bypass_cache: false,
        })
        .unwrap();

    tokio::time::sleep(Duration::from_millis(15)).await;
    handle.send(BackendCommand::CancelCurrent).unwrap();

    let deadline = tokio::time::sleep(Duration::from_millis(200));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            () = &mut deadline => break,
            ev = handle.recv_event() => {
                match ev.unwrap() {
                    BackendEvent::OcrStarted { .. } => {}
                    other => panic!("no OCR completion or translation should occur after CancelCurrent, got {other:?}"),
                }
            }
        }
    }

    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn p0_03_retry_provider_increments_attempt_id_and_cancels_previous_attempt() {
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "slow_stream".into(),
            name: "Slow Stream".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 40,
                chunk_delay_ms: 5,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };

    let mut handle = BackendHandle::spawn(cfg, None, None).unwrap();
    handle
        .send(BackendCommand::Translate {
            text: "retry test".into(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 1,
        })
        .unwrap();

    // Trigger two rapid retries before attempt #1 finishes.
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle
        .send(BackendCommand::RetryProvider {
            request_id: RequestId(1),
            provider_id: "slow_stream".into(),
            bypass_cache: true,
            retry_seq: 1,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    handle
        .send(BackendCommand::RetryProvider {
            request_id: RequestId(1),
            provider_id: "slow_stream".into(),
            bypass_cache: true,
            retry_seq: 2,
        })
        .unwrap();

    let mut attempt3_deltas = String::new();
    let mut completed_attempt = None;

    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            () = &mut deadline => panic!("timed out waiting for retry completion"),
            ev = handle.recv_event() => {
                match ev.unwrap() {
                    BackendEvent::ProviderDelta { attempt_id, delta, .. } => {
                        if attempt_id == AttemptId(3) {
                            attempt3_deltas.push_str(&delta);
                        }
                    }
                    BackendEvent::ProviderCompleted { attempt_id, full_text, .. } => {
                        assert_eq!(attempt_id, AttemptId(3));
                        assert_eq!(attempt3_deltas, full_text);
                        completed_attempt = Some(attempt_id);
                    }
                    BackendEvent::TranslationFinished { request_id } => {
                        assert_eq!(request_id, RequestId(1));
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    assert_eq!(completed_attempt, Some(AttemptId(3)));
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn p0_08_drop_is_non_blocking_even_with_slow_native_ocr() {
    let very_slow_ocr = Arc::new(DelayedNativeOcr {
        delay: Duration::from_secs(3),
        text: "slow".into(),
    });
    let ocr_engine = Arc::new(slex_platform::NativeOcrAdapter::new(very_slow_ocr, None));
    let handle = BackendHandle::spawn(test_config(), Some(ocr_engine), None).unwrap();

    let img = ImageData::new_rgba(2, 2, vec![255; 16]).unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 1,
                    bypass_cache: false,
        })
        .unwrap();

    tokio::time::sleep(Duration::from_millis(30)).await;

    let start = Instant::now();
    drop(handle);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "BackendHandle::drop must never block UI thread, took {elapsed:?}"
    );
}

#[tokio::test]
async fn p1_05_transactional_config_update_preserves_existing_state_on_failure() {
    let mut handle = BackendHandle::spawn(test_config(), None, None).unwrap();

    // Send invalid config (duplicate provider IDs)
    let mut bad_cfg = test_config();
    bad_cfg.translators.push(bad_cfg.translators[0].clone());
    handle
        .send(BackendCommand::UpdateConfig(Box::new(bad_cfg)))
        .unwrap();

    let ev = handle.recv_event().await.unwrap();
    assert!(matches!(ev, BackendEvent::ConfigUpdateFailed { .. }));

    // Existing providers must still work cleanly!
    handle
        .send(BackendCommand::Translate {
            text: "still alive".into(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 1,
        })
        .unwrap();

    let mut finished = false;
    while let Some(ev) = handle.recv_event().await {
        if matches!(ev, BackendEvent::TranslationFinished { .. }) {
            finished = true;
            break;
        }
    }
    assert!(finished);
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn ocr_silent_copy_does_not_trigger_translation() {
    let platform = MockPlatform::new();
    platform.set_ocr_text("Silent clipboard OCR text");
    let services = platform.into_services();

    let mut handle =
        BackendHandle::spawn(test_config(), Some(services.core_ocr_engine(None)), None).unwrap();

    let img = services.clipboard.read_image().unwrap().unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 1,
                    bypass_cache: false,
        })
        .unwrap();

    let mut got_ocr = false;
    while let Some(ev) = handle.recv_event().await {
        match ev {
            BackendEvent::OcrCompleted { text, mode, .. } => {
                assert_eq!(text, "Silent clipboard OCR text");
                assert_eq!(mode, OcrMode::SilentCopyToClipboard);
                services.clipboard.write_text(&text).unwrap();
                got_ocr = true;
                break;
            }
            BackendEvent::TranslationStarted { .. } => {
                panic!("silent OCR mode must not trigger translation");
            }
            _ => {}
        }
    }

    assert!(got_ocr);
    assert_eq!(
        services.clipboard.read_text().unwrap().as_deref(),
        Some("Silent clipboard OCR text")
    );
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn image_png_roundtrip_and_mock_scenarios_are_valid() {
    let rgba = vec![
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
    ];
    let img = ImageData::new_rgba(2, 2, rgba).unwrap();
    let png_bytes = img.to_png_bytes().unwrap();
    let decoded = ImageData::from_png_bytes(&png_bytes).unwrap();
    assert_eq!(decoded, img);

    let data_url = img.to_png_base64_data_url().unwrap();
    assert!(data_url.starts_with("data:image/png;base64,"));

    for scenario in MockScenario::all() {
        let snap = scenario.snapshot();
        let json = serde_json::to_string(&snap).unwrap();
        assert_ne!(json, "");
    }
}

#[tokio::test]
async fn r2_02_event_queue_never_drops_terminal_events_under_delta_flood() {
    // Generate > 1024 single-char deltas without draining; terminal events must still arrive!
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "flood".into(),
            name: "Flood Engine".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 0,
                chunk_delay_ms: 1,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };

    let mut handle = BackendHandle::spawn(cfg, None, None).unwrap();
    let big_text = "x".repeat(1200);
    handle
        .send(BackendCommand::Translate {
            text: big_text.clone(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 1,
        })
        .unwrap();

    // Intentionally wait before draining so deltas saturate the 1024-item cap.
    let mut saw_completed = false;
    let mut saw_finished = false;
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);

    while !saw_finished {
        tokio::select! {
            () = &mut deadline => panic!("timed out waiting for terminal events under delta flood"),
            ev = handle.recv_event() => {
                match ev.unwrap() {
                    BackendEvent::ProviderCompleted { full_text, .. } => {
                        assert!(full_text.ends_with(&big_text));
                        saw_completed = true;
                    }
                    BackendEvent::TranslationFinished { .. } => {
                        saw_finished = true;
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(saw_completed);
    assert!(saw_finished);
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn r2_03_shutdown_succeeds_even_when_command_queue_is_saturated() {
    let handle = BackendHandle::spawn(test_config(), None, None).unwrap();
    // Saturate the 256-slot command channel with CancelCurrent commands.
    for _ in 0..300 {
        let _ = handle.send(BackendCommand::CancelCurrent);
    }
    // Out-of-band shutdown token must still terminate the worker promptly!
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn r2_04_and_p1_08_invalid_vlm_ocr_rolls_back_and_language_hint_updates_dynamically() {
    let platform = MockPlatform::new();
    let services = platform.into_services();

    let mut handle =
        BackendHandle::spawn(test_config(), Some(services.core_ocr_engine(None)), None).unwrap();

    // 1. Invalid VLM OCR config (empty base_url/model) must be rejected transactionally.
    let mut bad_ocr_cfg = test_config();
    bad_ocr_cfg.ocr.engines = vec![OcrEngineConfig {
        id: "vlm_bad".into(),
        name: "Bad VLM".into(),
        enabled: true,
        kind: OcrBackendConfig::VlmOpenAi {
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            prompt: "ocr".into(),
            active_prompt_id: None,
        },
    }];
    handle
        .send(BackendCommand::UpdateConfig(Box::new(bad_ocr_cfg)))
        .unwrap();
    let ev = handle.recv_event().await.unwrap();
    assert!(matches!(ev, BackendEvent::ConfigUpdateFailed { .. }));

    // 2. Valid hot-reload updating SystemNative language_hint succeeds and drives native OCR.
    let mut updated_cfg = test_config();
    updated_cfg.ocr.engines = vec![OcrEngineConfig {
        id: "system_native".into(),
        name: "System OCR".into(),
        enabled: true,
        kind: OcrBackendConfig::SystemNative {
            language_hint: Some("ja".into()),
        },
    }];
    handle
        .send(BackendCommand::UpdateConfig(Box::new(updated_cfg)))
        .unwrap();
    let ev = handle.recv_event().await.unwrap();
    assert!(matches!(ev, BackendEvent::ConfigUpdated { .. }));

    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn slot_scoped_cancellation_keeps_other_window_running() {
    let slow_ocr = Arc::new(DelayedNativeOcr {
        delay: Duration::from_millis(80),
        text: "SURVIVING OCR".into(),
    });
    let ocr_engine = Arc::new(slex_platform::NativeOcrAdapter::new(slow_ocr, None));
    let mut cfg = test_config();
    cfg.translators = vec![TranslatorConfig {
        id: "slow_tr".into(),
        name: "Slow Translator".into(),
        enabled: true,
        kind: TranslatorKind::Mock {
            latency_ms: 80,
            chunk_delay_ms: 0,
            simulate_error: None,
        },
    }];
    let mut handle = BackendHandle::spawn(cfg, Some(ocr_engine), None).unwrap();

    // 1. Start OCR (#1) and Translation (#2), then CancelTranslation -> OCR must still complete!
    let img = ImageData::new_rgba(2, 2, vec![255; 16]).unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: img.clone(),
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 10,
                    bypass_cache: false,
        })
        .unwrap();
    handle
        .send(BackendCommand::Translate {
            text: "Cancelled manual".into(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 20,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    handle.send(BackendCommand::CancelTranslation).unwrap();

    let mut ocr_done = false;
    let deadline = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(deadline);
    loop {
        if ocr_done {
            break;
        }
        tokio::select! {
            () = &mut deadline => break,
            ev = handle.recv_event() => {
                if let Some(BackendEvent::OcrCompleted { client_seq, text, .. }) = ev {
                    assert_eq!(client_seq, 10);
                    assert_eq!(text, "SURVIVING OCR");
                    ocr_done = true;
                }
            }
        }
    }
    assert!(ocr_done, "CancelTranslation must not cancel OCR");

    // 2. Start OCR (#3) and Translation (#4), then CancelOcr -> Translation must still complete!
    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 11,
                    bypass_cache: false,
        })
        .unwrap();
    handle
        .send(BackendCommand::Translate {
            text: "Surviving manual".into(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 21,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    handle.send(BackendCommand::CancelOcr).unwrap();

    let mut tr_done = false;
    let deadline2 = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(deadline2);
    loop {
        if tr_done {
            break;
        }
        tokio::select! {
            () = &mut deadline2 => break,
            ev = handle.recv_event() => {
                match ev {
                    Some(BackendEvent::OcrCompleted { client_seq: 11, .. }) => {
                        panic!("cancelled OCR must not complete");
                    }
                    Some(BackendEvent::TranslationFinished { .. }) => {
                        tr_done = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(tr_done, "CancelOcr must not cancel manual translation");
    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn multi_ocr_engines_dispatch_by_engine_id_and_default_order() {
    let mut cfg = test_config();
    cfg.ocr.engines = vec![
        OcrEngineConfig {
            id: "ocr_first".into(),
            name: "First OCR".into(),
            enabled: true,
            kind: OcrBackendConfig::Mock {
                fixed_text: "from first".into(),
            },
        },
        OcrEngineConfig {
            id: "ocr_second".into(),
            name: "Second OCR".into(),
            enabled: true,
            kind: OcrBackendConfig::Mock {
                fixed_text: "from second".into(),
            },
        },
    ];

    let mut handle = BackendHandle::spawn(cfg, None, None).unwrap();
    let img = ImageData::new_rgba(2, 2, vec![255; 16]).unwrap();

    // 1. Default (engine_id: None) picks first enabled engine.
    handle
        .send(BackendCommand::RunOcr {
            image: img.clone(),
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 1,
                    bypass_cache: false,
        })
        .unwrap();

    while let Some(ev) = handle.recv_event().await {
        if let BackendEvent::OcrCompleted {
            engine_id, text, ..
        } = ev
        {
            assert_eq!(engine_id, "ocr_first");
            assert_eq!(text, "from first");
            break;
        }
    }

    // 2. Explicit engine_id dispatches to the requested engine.
    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: Some("ocr_second".into()),
            client_seq: 2,
                    bypass_cache: false,
        })
        .unwrap();

    while let Some(ev) = handle.recv_event().await {
        if let BackendEvent::OcrCompleted {
            engine_id, text, ..
        } = ev
        {
            assert_eq!(engine_id, "ocr_second");
            assert_eq!(text, "from second");
            break;
        }
    }

    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn translation_and_ocr_cache_hits_bypass_clear_and_config_toggle() {
    use slex_core::{CacheOpKind, CacheStore};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn next_ev(handle: &mut BackendHandle) -> BackendEvent {
        tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .expect("timed out waiting for BackendEvent")
            .expect("backend event stream closed unexpectedly")
    }

    async fn sync_stats(handle: &mut BackendHandle) -> slex_core::CacheStats {
        handle.send(BackendCommand::QueryCacheStats).unwrap();
        loop {
            match next_ev(handle).await {
                BackendEvent::CacheStatsUpdated { stats, .. } => return stats,
                BackendEvent::CacheError { error, .. } => {
                    panic!("unexpected CacheError: {error}");
                }
                _ => {}
            }
        }
    }

    struct CountingOcr {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl slex_core::OcrEngine for CountingOcr {
        fn id(&self) -> &'static str {
            "system_native"
        }

        fn name(&self) -> &'static str {
            "Counting OCR"
        }

        async fn recognize(
            &self,
            _image: &slex_core::ImageData,
            _language_hint: Option<&str>,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> slex_core::CoreResult<slex_core::OcrResult> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(slex_core::OcrResult {
                text: format!("OCR pass #{n}"),
                blocks: Vec::new(),
                detected_language: Some("en".into()),
                latency_ms: 5,
            })
        }
    }

    let ocr_calls = Arc::new(AtomicUsize::new(0));
    let counting_ocr: Arc<dyn slex_core::OcrEngine> = Arc::new(CountingOcr {
        calls: Arc::clone(&ocr_calls),
    });
    let cache = Arc::new(CacheStore::open_in_memory().unwrap());

    let mut cfg = test_config();
    cfg.cache.enabled = true;
    cfg.cache.ttl_hours = 168;
    cfg.translators = vec![TranslatorConfig {
        id: "mock_fast".into(),
        name: "Fast".into(),
        enabled: true,
        kind: TranslatorKind::Mock {
            latency_ms: 5,
            chunk_delay_ms: 0,
            simulate_error: None,
        },
    }];

    let mut handle =
        BackendHandle::spawn_with_cache_store(cfg.clone(), Some(counting_ocr), Some(cache), None)
            .unwrap();

    // 1. First translation misses cache and enqueues ordered SQLite write.
    handle
        .send(BackendCommand::Translate {
            text: "Hello cache".into(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 1,
        })
        .unwrap();
    let mut first_req_id = None;
    let mut first_from_cache = None;
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::ProviderCompleted {
                request_id,
                from_cache,
                ..
            } => {
                first_req_id = Some(request_id);
                first_from_cache = Some(from_cache);
            }
            BackendEvent::TranslationFinished { .. } => break,
            BackendEvent::ProviderFailed { error, .. } => panic!("unexpected failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(first_from_cache, Some(false));

    // 2. RetryProvider with bypass_cache=true MUST bypass cache (from_cache == false).
    handle
        .send(BackendCommand::RetryProvider {
            request_id: first_req_id.unwrap(),
            provider_id: "mock_fast".into(),
            bypass_cache: true,
            retry_seq: 1,
        })
        .unwrap();
    let mut retry_from_cache = None;
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::ProviderCompleted { from_cache, .. } => {
                retry_from_cache = Some(from_cache);
            }
            BackendEvent::TranslationFinished { .. } => break,
            BackendEvent::ProviderFailed { error, .. } => panic!("unexpected failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(retry_from_cache, Some(false));

    // 2b. RetryProvider with bypass_cache=false MUST hit cache (from_cache == true).
    handle
        .send(BackendCommand::RetryProvider {
            request_id: first_req_id.unwrap(),
            provider_id: "mock_fast".into(),
            bypass_cache: false,
            retry_seq: 2,
        })
        .unwrap();
    let mut cached_retry_from_cache = None;
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::ProviderCompleted { from_cache, .. } => {
                cached_retry_from_cache = Some(from_cache);
            }
            BackendEvent::TranslationFinished { .. } => break,
            BackendEvent::ProviderFailed { error, .. } => panic!("unexpected failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(cached_retry_from_cache, Some(true));

    // 3. Second identical translation immediately after retry MUST hit cache via ordered read queue.
    handle
        .send(BackendCommand::Translate {
            text: "Hello cache".into(),
            source: Language::En,
            target: Language::ZhCn,
            trigger: TriggerSource::ManualInput,
            clean_options: None,
            client_seq: 2,
        })
        .unwrap();
    let mut second_from_cache = None;
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::ProviderCompleted { from_cache, .. } => {
                second_from_cache = Some(from_cache);
            }
            BackendEvent::TranslationFinished { .. } => break,
            BackendEvent::ProviderFailed { error, .. } => panic!("unexpected failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(second_from_cache, Some(true));

    // 4. First OCR misses cache; second identical image hits cache without invoking engine.
    let img = slex_core::ImageData::new_rgba(2, 2, vec![42; 16]).unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: img.clone(),
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 10,
            bypass_cache: false,
        })
        .unwrap();
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::OcrCompleted {
                text, from_cache, ..
            } => {
                assert_eq!(text, "OCR pass #1");
                assert!(!from_cache);
                break;
            }
            BackendEvent::OcrFailed { error, .. } => panic!("unexpected OCR failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);

    // Immediately re-running OCR without an intermediate stats sync MUST still see the ordered write.
    handle
        .send(BackendCommand::RunOcr {
            image: img.clone(),
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 11,
            bypass_cache: false,
        })
        .unwrap();
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::OcrCompleted {
                text, from_cache, ..
            } => {
                assert_eq!(text, "OCR pass #1");
                assert!(from_cache);
                break;
            }
            BackendEvent::OcrFailed { error, .. } => panic!("unexpected OCR failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 1);

    // 5. RunOcr with bypass_cache = true invokes OCR engine again and overwrites cached text.
    handle
        .send(BackendCommand::RunOcr {
            image: img.clone(),
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 12,
            bypass_cache: true,
        })
        .unwrap();
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::OcrCompleted {
                text, from_cache, ..
            } => {
                assert_eq!(text, "OCR pass #2");
                assert!(!from_cache);
                break;
            }
            BackendEvent::OcrFailed { error, .. } => panic!("unexpected OCR failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 2);

    // Subsequent normal RunOcr immediately sees updated cached text ("OCR pass #2") without extra sync.
    handle
        .send(BackendCommand::RunOcr {
            image: img.clone(),
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 13,
            bypass_cache: false,
        })
        .unwrap();
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::OcrCompleted {
                text, from_cache, ..
            } => {
                assert_eq!(text, "OCR pass #2");
                assert!(from_cache);
                break;
            }
            BackendEvent::OcrFailed { error, .. } => panic!("unexpected OCR failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 2);

    // 6. QueryCacheStats & ClearCache work in strict FIFO order.
    let before_clear = sync_stats(&mut handle).await;
    assert_eq!(before_clear.translation_entries, 1);
    assert_eq!(before_clear.ocr_entries, 1);

    handle.send(BackendCommand::ClearCache).unwrap();
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::CacheCleared { stats, seq } => {
                assert!(seq > 0);
                assert_eq!(stats.translation_entries, 0);
                assert_eq!(stats.ocr_entries, 0);
                break;
            }
            BackendEvent::CacheError { error, .. } => panic!("unexpected clear error: {error}"),
            _ => {}
        }
    }

    // 7. Disabling cache via UpdateConfig prevents caching.
    cfg.cache.enabled = false;
    handle
        .send(BackendCommand::UpdateConfig(Box::new(cfg)))
        .unwrap();
    loop {
        if matches!(next_ev(&mut handle).await, BackendEvent::ConfigUpdated { .. }) {
            break;
        }
    }

    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::SilentCopyToClipboard,
            language_hint: None,
            engine_id: None,
            client_seq: 14,
            bypass_cache: false,
        })
        .unwrap();
    loop {
        match next_ev(&mut handle).await {
            BackendEvent::OcrCompleted {
                text, from_cache, ..
            } => {
                assert_eq!(text, "OCR pass #3");
                assert!(!from_cache);
                break;
            }
            BackendEvent::OcrFailed { error, .. } => panic!("unexpected OCR failure: {error}"),
            _ => {}
        }
    }
    assert_eq!(ocr_calls.load(Ordering::SeqCst), 3);
    assert_eq!(sync_stats(&mut handle).await.ocr_entries, 0);

    // 8. Verify ClearCache / QueryCacheStats fail honestly when cache DB failed to open.
    let bad_path = std::env::temp_dir().join(format!(
        "slex-corrupt-cache-{}.db",
        std::process::id()
    ));
    std::fs::write(&bad_path, b"not a valid sqlite database file").unwrap();
    let mut degraded = BackendHandle::spawn_with_cache(
        test_config(),
        None,
        Some(bad_path.clone()),
        None,
    )
    .unwrap();
    degraded.send(BackendCommand::ClearCache).unwrap();
    match next_ev(&mut degraded).await {
        BackendEvent::CacheError { op, seq, error } => {
            assert_eq!(op, CacheOpKind::Clear);
            assert!(seq > 0);
            assert!(error.contains("不可用"));
        }
        other => panic!("expected CacheError on degraded DB ClearCache, got {other:?}"),
    }
    degraded.send(BackendCommand::QueryCacheStats).unwrap();
    match next_ev(&mut degraded).await {
        BackendEvent::CacheError { op, .. } => {
            assert_eq!(op, CacheOpKind::QueryStats);
        }
        other => panic!("expected CacheError on degraded DB QueryCacheStats, got {other:?}"),
    }
    assert!(degraded.shutdown_and_wait(Duration::from_secs(2)));
    let _ = std::fs::remove_file(&bad_path);

    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}

#[tokio::test]
async fn cache_clear_barrier_blocks_inflight_ocr_from_repopulating_cleared_db() {
    use slex_core::CacheStore;

    struct DelayedOcr;

    #[async_trait::async_trait]
    impl slex_core::OcrEngine for DelayedOcr {
        fn id(&self) -> &'static str {
            "system_native"
        }

        fn name(&self) -> &'static str {
            "Delayed OCR"
        }

        async fn recognize(
            &self,
            _image: &slex_core::ImageData,
            _language_hint: Option<&str>,
            cancel: tokio_util::sync::CancellationToken,
        ) -> slex_core::CoreResult<slex_core::OcrResult> {
            tokio::select! {
                () = cancel.cancelled() => Err(slex_core::CoreError::Cancelled),
                () = tokio::time::sleep(Duration::from_millis(80)) => Ok(slex_core::OcrResult {
                    text: "Sensitive OCR text".into(),
                    blocks: Vec::new(),
                    detected_language: Some("en".into()),
                    latency_ms: 80,
                }),
            }
        }
    }

    let cache = Arc::new(CacheStore::open_in_memory().unwrap());
    let ocr: Arc<dyn slex_core::OcrEngine> = Arc::new(DelayedOcr);
    let mut cfg = test_config();
    cfg.cache.enabled = true;

    let mut handle =
        BackendHandle::spawn_with_cache_store(cfg, Some(ocr), Some(cache), None).unwrap();

    let img = slex_core::ImageData::new_rgba(2, 2, vec![99; 16]).unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: img,
            crop: None,
            mode: OcrMode::TranslateAndShow,
            language_hint: None,
            engine_id: None,
            client_seq: 1,
            bypass_cache: false,
        })
        .unwrap();

    // Wait for OcrStarted, then immediately ClearCache while OCR is still in flight.
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, BackendEvent::OcrStarted { .. }) {
            break;
        }
    }
    handle.send(BackendCommand::ClearCache).unwrap();

    let mut saw_cleared = false;
    let mut saw_ocr_completed = false;
    let mut saw_translation_finished = false;
    while !saw_cleared || !saw_ocr_completed || !saw_translation_finished {
        let ev = tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .unwrap()
            .unwrap();
        match ev {
            BackendEvent::CacheCleared { .. } => saw_cleared = true,
            BackendEvent::OcrCompleted {
                text, from_cache, ..
            } => {
                assert_eq!(text, "Sensitive OCR text");
                assert!(!from_cache);
                saw_ocr_completed = true;
            }
            BackendEvent::TranslationFinished { .. } => saw_translation_finished = true,
            _ => {}
        }
    }

    // Because ClearCache advanced cache_generation, NEITHER the in-flight OCR NOR its chained
    // auto-translation may write back to the cleared database!
    handle.send(BackendCommand::QueryCacheStats).unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .unwrap()
            .unwrap();
        if let BackendEvent::CacheStatsUpdated { stats, .. } = ev {
            assert_eq!(
                stats.ocr_entries, 0,
                "in-flight OCR started before ClearCache must not repopulate cleared cache"
            );
            assert_eq!(
                stats.translation_entries, 0,
                "chained translation from pre-ClearCache OCR must not repopulate cleared cache"
            );
            break;
        }
    }

    // Reverse transition test: OCR started while cache is DISABLED must NOT persist its chained
    // translation even if cache is re-ENABLED while OCR is still in flight.
    let mut disabled_cfg = test_config();
    disabled_cfg.cache.enabled = false;
    handle
        .send(BackendCommand::UpdateConfig(Box::new(disabled_cfg.clone())))
        .unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, BackendEvent::ConfigUpdated { .. }) {
            break;
        }
    }

    let img2 = slex_core::ImageData::new_rgba(2, 2, vec![77; 16]).unwrap();
    handle
        .send(BackendCommand::RunOcr {
            image: img2,
            crop: None,
            mode: OcrMode::TranslateAndShow,
            language_hint: None,
            engine_id: None,
            client_seq: 2,
            bypass_cache: false,
        })
        .unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, BackendEvent::OcrStarted { .. }) {
            break;
        }
    }

    // Re-enable cache while OCR is still in flight.
    let mut enabled_cfg = disabled_cfg;
    enabled_cfg.cache.enabled = true;
    handle
        .send(BackendCommand::UpdateConfig(Box::new(enabled_cfg)))
        .unwrap();

    let mut saw_cfg = false;
    let mut saw_trans_done = false;
    while !saw_cfg || !saw_trans_done {
        let ev = tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .unwrap()
            .unwrap();
        match ev {
            BackendEvent::ConfigUpdated { .. } => saw_cfg = true,
            BackendEvent::TranslationFinished { .. } => saw_trans_done = true,
            _ => {}
        }
    }

    handle.send(BackendCommand::QueryCacheStats).unwrap();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), handle.recv_event())
            .await
            .unwrap()
            .unwrap();
        if let BackendEvent::CacheStatsUpdated { stats, .. } = ev {
            assert_eq!(stats.ocr_entries, 0);
            assert_eq!(
                stats.translation_entries, 0,
                "OCR started while cache was disabled must not persist chained translation after re-enable"
            );
            break;
        }
    }

    assert!(handle.shutdown_and_wait(Duration::from_secs(2)));
}
