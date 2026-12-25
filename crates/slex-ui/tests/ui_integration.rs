use std::path::PathBuf;
use std::time::{Duration, Instant};

use rune::{CloseResponse, Env, Runtime, TextEdit, Tx};
use slex_core::config::{TranslatorConfig, TranslatorKind};
use slex_core::{
    AppConfig, AttemptId, BackendEvent, BackendHandle, ConfigStore, ImageData, Language, LogLevel,
    OcrMode, OperationSlot, ProviderDescriptor, RequestId, SavedWindowPlacement, TriggerSource,
};
use slex_platform::{ClipboardAndSelection, MockPlatform, PlatformServices};
use slex_ui::state::{
    ActiveScreen, ConfigSaveState, OcrOutputMode, SettingsTab, SlexAppState, ThemeMode,
    TranslationPhase, WindowSlot,
};
use slex_ui::{on_mini_close_request, shell, state, windows};

fn tap_key(rt: &mut Runtime<SlexAppState>, key: &str) {
    let (x, y) = rt
        .find(key)
        .unwrap_or_else(|| panic!("element '{key}' not found in tree"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1.0 / 60.0);
}

fn temp_config_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("slex-ui-test-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("config.toml")
}

fn mock_platform_state(name: &str) -> (SlexAppState, MockPlatform) {
    let mock = MockPlatform::new();
    let st = SlexAppState::from_config_and_platform(
        temp_config_path(name),
        mock.clone().into_services(),
    );
    (st, mock)
}

fn pump_until<F>(st: &mut SlexAppState, predicate: F)
where
    F: Fn(&SlexAppState) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut t = 0.0;
    while Instant::now() < deadline {
        st.poll_tick(t);
        if predicate(st) {
            return;
        }
        t += 0.01;
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for backend condition");
}

#[test]
fn production_default_startup_uses_real_backend_and_no_fake_demo_text() {
    let path = temp_config_path("prod-real-backend");
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "mock_fast".into(),
            name: "Mock Fast".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    assert_eq!(st.source_input.text, "");
    assert_eq!(st.providers.len(), 1);
    assert_eq!(st.active_provider_id.as_deref(), Some("mock_fast"));
    assert_eq!(st.active_provider().unwrap().translation, "");

    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());

    st.source_input = TextEdit::new("Hello Slex");
    st.trigger_translate();
    pump_until(&mut st, |s| {
        !s.active_provider().unwrap().translation.is_empty()
            && !s.active_provider().unwrap().streaming
    });

    let translated = &st.active_provider().unwrap().translation;
    assert!(
        translated.contains("Hello Slex"),
        "expected real mock translation, got: {translated}"
    );
}

#[test]
fn config_roundtrip_preserves_existing_fields_and_blocks_overwrite_on_parse_error() {
    let path = temp_config_path("config-roundtrip");
    let mut original = AppConfig::default();
    original.language.default_source = Language::Ja;
    original.language.default_target = Language::En;
    original.text_clean.merge_line_breaks = false;
    original.network.proxy_mode = slex_core::ProxyMode::Custom;
    original.network.proxy_url = Some("http://127.0.0.1:9999".into());
    ConfigStore::save_atomic(&path, &original).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());
    assert!(st.config_load_error.is_none());
    assert_eq!(st.general_source_lang, Language::Ja);
    assert_eq!(st.general_target_lang, Language::En);
    assert!(!st.ocr_merge_lines);
    assert_eq!(st.proxy_mode_idx, 2);

    // Saving unmodified config must preserve every field identically.
    st.save_config();
    assert_eq!(st.config_save_state, ConfigSaveState::Saved);
    let reloaded = ConfigStore::load_or_default(&path).unwrap();
    assert_eq!(reloaded, original);

    // Corrupt config file must NOT be silently overwritten on save.
    let corrupt_path = temp_config_path("config-corrupt");
    std::fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
    std::fs::write(&corrupt_path, "this is = [not valid toml").unwrap();
    let mut bad_st =
        SlexAppState::from_config_and_platform(corrupt_path.clone(), mock.into_services());
    assert!(bad_st.config_load_error.is_some());
    bad_st.save_config();
    assert_eq!(bad_st.config_save_state, ConfigSaveState::Failed);
    assert_eq!(
        std::fs::read_to_string(&corrupt_path).unwrap(),
        "this is = [not valid toml"
    );
}

#[test]
fn clipboard_write_only_shows_copied_on_real_success() {
    let (mut st, mock) = mock_platform_state("clipboard-ok");
    st.load_stitch_demo_fixture();
    st.trigger_copy_mini();
    assert!(st.copied_feedback);
    assert_eq!(
        mock.read_text().unwrap().as_deref(),
        Some(st.active_provider().unwrap().translation.as_str())
    );

    // Failing clipboard (stub platform on Linux) must NOT show copied_feedback.
    let stub_platform: PlatformServices = slex_platform::stub::stub_services();
    let mut fail_st =
        SlexAppState::from_config_and_platform(temp_config_path("clipboard-fail"), stub_platform);
    fail_st.load_stitch_demo_fixture();
    fail_st.trigger_copy_mini();
    assert!(!fail_st.copied_feedback);
    assert!(fail_st.mini_notice.is_some());
}

#[test]
fn clear_source_rejects_stale_events_and_swap_never_produces_same_language() {
    let (mut st, _mock) = mock_platform_state("stale-and-swap");
    st.source_lang = Language::En;
    st.target_lang = Language::ZhCn;
    st.source_input = TextEdit::new("Hello");
    st.swap_languages();
    assert_eq!(st.source_lang, Language::ZhCn);
    assert_eq!(st.target_lang, Language::En);

    // Simulate in-flight request followed by clear_source()
    st.mini_submit_seq = 1;
    st.last_submitted_text = "Hello".into();
    st.translation_phase = slex_ui::state::TranslationPhase::Submitting;
    let req = RequestId(7);
    assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
        request_id: req,
        client_seq: 1,
        slot: OperationSlot::Translation,
        raw_text: "Hello".into(),
        cleaned_text: "Hello".into(),
        source_lang: Language::En,
        target_lang: Language::ZhCn,
        trigger: TriggerSource::ManualInput,
        providers: vec![ProviderDescriptor {
            id: "google".into(),
            name: "Google Translate".into(),
            supports_streaming: false,
        }],
    }));
    st.clear_source();
    assert!(st.active_request_id.is_none());

    // Stale completion for old request must be ignored.
    assert!(!st.apply_backend_event(BackendEvent::ProviderCompleted {
        request_id: req,
        provider_id: "google".into(),
        attempt_id: AttemptId(1),
        full_text: "过期的译文".into(),
        latency_ms: 10,
        from_cache: false,
    }));
    assert_eq!(st.active_provider().unwrap().translation, "");
}

#[test]
fn ocr_translation_does_not_clobber_mini_and_cross_cancel_clears_running() {
    let path = temp_config_path("p0-a-b-isolation");
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "mock_tr".into(),
            name: "Mock Translator".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    mock.set_ocr_text("OCR Text B");
    let img = ImageData::new_rgba(8, 8, vec![255; 8 * 8 * 4]).unwrap();
    mock.set_clipboard_image(Some(img));

    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    // P0-C: production OCR engine list matches configured backend (1 engine, not fake VLM).
    assert_eq!(st.ocr_engines.len(), 1);
    assert_eq!(st.ocr_engines[0].id, "system_native");

    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());

    // Step 1: Translate A in Mini
    st.source_input = TextEdit::new("Mini Text A");
    st.trigger_translate();
    pump_until(&mut st, |s| {
        s.active_provider()
            .is_some_and(|p| p.translation.contains("Mini Text A") && !p.streaming)
    });
    let mini_a_translation = st.active_provider().unwrap().translation.clone();

    // Step 2: Run OCR B in independent OCR window slot
    st.import_clipboard_image_for_ocr();
    pump_until(&mut st, |s| {
        let eng = s.active_ocr_engine().unwrap();
        !eng.recognized_text.is_empty() && eng.translated_text.contains("OCR Text B")
    });

    // Mini's input A and translation A must remain completely intact!
    assert_eq!(st.source_input.text, "Mini Text A");
    assert_eq!(
        st.active_provider().unwrap().translation,
        mini_a_translation
    );

    // Multi-window concurrency: starting Mini translation does NOT cancel an active OCR session!
    st.ocr_session.running = true;
    st.trigger_translate();
    assert!(st.ocr_session.running);
}

#[test]
fn default_target_auto_preserved_and_backend_rejection_never_writes_disk() {
    let path = temp_config_path("p1-config-transactional");
    let default_cfg = AppConfig::default();
    assert_eq!(default_cfg.language.default_target, Language::Auto);
    ConfigStore::save_atomic(&path, &default_cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.into_services());
    assert_eq!(st.general_target_lang, Language::Auto);

    // With active backend, save_config enters Applying and does NOT write disk if backend rejects.
    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());
    st.general_source_lang = Language::Ja;
    st.save_config();
    assert_eq!(st.config_save_state, ConfigSaveState::Applying);

    // Simulate backend rejection before ConfigUpdated -> disk still has original Auto source!
    let active_tx_id = st.pending_config_op.as_ref().unwrap().tx_id();
    // Wrong tx_id and tx_id = 0 must be ignored!
    assert!(!st.apply_backend_event(BackendEvent::ConfigUpdateFailed {
        tx_id: 0,
        error: "wrong zero".into(),
    }));
    assert!(!st.apply_backend_event(BackendEvent::ConfigUpdateFailed {
        tx_id: active_tx_id + 99,
        error: "wrong id".into(),
    }));
    assert!(st.apply_backend_event(BackendEvent::ConfigUpdateFailed {
        tx_id: active_tx_id,
        error: "rejected".into(),
    }));
    assert_eq!(st.config_save_state, ConfigSaveState::Failed);
    assert!(st.pending_config_op.is_none());
    let on_disk = ConfigStore::load_or_default(&path).unwrap();
    assert_eq!(on_disk, default_cfg);

    // Now save unmodified default config and wait for real BackendEvent::ConfigUpdated -> disk preserves Auto!
    st.general_source_lang = Language::Auto;
    st.save_config();
    pump_until(&mut st, |s| s.config_save_state == ConfigSaveState::Saved);
    let on_disk_after = ConfigStore::load_or_default(&path).unwrap();
    assert_eq!(on_disk_after.language.default_target, Language::Auto);
}

#[test]
fn ocr_pipeline_runs_real_backend_and_routes_translation_to_ocr_panel() {
    let path = temp_config_path("ocr-e2e");
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "mock_tr".into(),
            name: "Mock Translator".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    mock.set_ocr_text("Recognized from Screenshot");
    let img = ImageData::new_rgba(16, 8, vec![255; 16 * 8 * 4]).unwrap();
    mock.set_clipboard_image(Some(img));

    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());

    st.import_clipboard_image_for_ocr();
    assert_eq!(st.ocr_session.image_size, Some((16, 8)));

    pump_until(&mut st, |s| {
        let eng = s.active_ocr_engine().unwrap();
        !eng.recognized_text.is_empty() && !eng.translated_text.is_empty()
    });

    let eng = st.active_ocr_engine().unwrap();
    assert_eq!(eng.recognized_text, "Recognized from Screenshot");
    assert!(eng.translated_text.contains("Recognized from Screenshot"));
    // Output view preserves the user's last choice (default Original) instead of forcing Translated.
    assert_eq!(st.ocr_mode, OcrOutputMode::Original);
}

#[test]
fn ocr_text_transforms_skip_streaming_translation_but_apply_in_original_mode() {
    let (mut st, _mock) = mock_platform_state("ocr-transform-streaming");
    st.ocr_engines[0].recognized_text = "第一行\n第二行".into();
    st.ocr_engines[0].recognized_for_image_seq = Some(1);
    st.ocr_session.running = true;
    st.ocr_session.ocr_recognizing = false;
    st.ocr_session.translation_provider_id = Some("mock".into());
    st.ocr_engines[0].translated_text = "第 一 行\n第 二 行".into();
    st.ocr_engines[0].translations = vec![state::OcrTranslationResult {
        provider_id: "mock".into(),
        provider_name: "Mock".into(),
        text: "第 一 行\n第 二 行".into(),
        error: None,
        streaming: true,
        completed: false,
        from_cache: false,
    }];

    // Translated view with an active streaming translation: transforms must be no-ops.
    st.set_ocr_output_mode(OcrOutputMode::Translated);
    assert_eq!(st.current_ocr_display_text(), "第 一 行\n第 二 行");
    st.apply_ocr_remove_line_breaks();
    st.apply_ocr_remove_spaces();
    assert_eq!(st.current_ocr_display_text(), "第 一 行\n第 二 行");

    // Original view (recognition already done, background translation still streaming):
    // transforms apply to the recognized text.
    st.set_ocr_output_mode(OcrOutputMode::Original);
    st.apply_ocr_remove_line_breaks();
    assert_eq!(st.ocr_engines[0].recognized_text, "第一行第二行");

    st.ocr_engines[0].recognized_text = "第一 行".into();
    st.set_ocr_output_mode(OcrOutputMode::Original);
    st.apply_ocr_remove_spaces();
    assert_eq!(st.ocr_engines[0].recognized_text, "第一行");
}

#[test]
fn background_translation_events_do_not_clobber_original_mode_edit() {
    let (mut st, _mock) = mock_platform_state("ocr-original-edit-guard");
    st.ocr_engines[0].recognized_text = "Recognized original".into();
    st.ocr_engines[0].recognized_for_image_seq = Some(1);
    st.ocr_session.running = true;
    st.ocr_session.request_id = Some(RequestId(1));
    st.ocr_session.target_engine_id = Some("system_native".into());
    st.ocr_session.translation_provider_id = Some("mock".into());
    st.ocr_engines[0].translations = vec![state::OcrTranslationResult {
        provider_id: "mock".into(),
        provider_name: "Mock".into(),
        text: String::new(),
        error: None,
        streaming: true,
        completed: false,
        from_cache: false,
    }];

    st.set_ocr_output_mode(OcrOutputMode::Original);
    st.ocr_result_edit = TextEdit::new("User edited original");

    assert!(st.apply_backend_event(BackendEvent::ProviderDelta {
        request_id: RequestId(1),
        provider_id: "mock".into(),
        attempt_id: AttemptId(1),
        delta: "partial translation".into(),
    }));
    assert_eq!(st.ocr_result_edit.text, "User edited original");

    assert!(st.apply_backend_event(BackendEvent::ProviderCompleted {
        request_id: RequestId(1),
        provider_id: "mock".into(),
        attempt_id: AttemptId(1),
        full_text: "full translation".into(),
        latency_ms: 5,
        from_cache: false,
    }));
    assert_eq!(st.ocr_result_edit.text, "User edited original");
    assert_eq!(st.ocr_engines[0].translations[0].text, "full translation");
}

#[test]
fn independent_windows_render_borderless_translucent_views_and_separate_pins() {
    let env = Env {
        system_dark: false,
        scale: 2.0,
    };

    // 1. Mini window renders its frameless titlebar & triggers independent OCR/Settings windows
    let (st, _mock) = mock_platform_state("multi-win-mini");
    let mut mini_rt = Runtime::new(st, windows::view_mini_window, (600.0, 420.0), env);
    mini_rt.frame(0.0);
    assert!(mini_rt.find("mini-titlebar").is_some());
    assert!(mini_rt.find("mini-open-ocr").is_some());
    assert!(mini_rt.find("mini-open-settings").is_some());
    assert!(mini_rt.find("mini-close").is_some());

    // Pin toggles are independent per window
    assert!(mini_rt.state.mini_pinned);
    assert!(!mini_rt.state.ocr_pinned);
    tap_key(&mut mini_rt, "mini-pin");
    assert!(!mini_rt.state.mini_pinned);
    assert!(!mini_rt.state.ocr_pinned);

    // 2. Independent OCR window renders its own frameless titlebar & handles silent OCR copy
    let (st_ocr, _mock2) = mock_platform_state("multi-win-ocr");
    let mut ocr_rt = Runtime::new(st_ocr, windows::view_ocr_window, (840.0, 460.0), env);
    ocr_rt.frame(0.0);
    assert!(ocr_rt.find("ocr-titlebar").is_some());
    assert!(ocr_rt.find("ocr-close").is_some());
    tap_key(&mut ocr_rt, "ocr-pin");
    assert!(ocr_rt.state.ocr_pinned);
    ocr_rt.state.ocr_submit_seq = 5;
    ocr_rt.state.ocr_session.running = true;
    ocr_rt
        .state
        .apply_backend_event(BackendEvent::OcrCompleted {
            request_id: RequestId(99),
            client_seq: 5,
            engine_id: "system_native".into(),
            text: "Silent OCR".into(),
            codes: vec![],
            latency_ms: 12,
            mode: OcrMode::SilentCopyToClipboard,
            from_cache: false,
        });
    assert!(ocr_rt.state.ocr_copied_feedback);

    // 3. Independent Settings window renders tabs & close button without navigating away from Mini
    let (st_set, _mock3) = mock_platform_state("multi-win-settings");
    let mut set_rt = Runtime::new(st_set, windows::view_settings_window, (920.0, 620.0), env);
    set_rt.frame(0.0);
    assert!(set_rt.find("settings-close").is_some());
    assert!(set_rt.find("settings-back").is_none());
    assert_eq!(set_rt.state.settings_tab, SettingsTab::General);
    tap_key(&mut set_rt, "settings-tab-sources");
    assert_eq!(set_rt.state.settings_tab, SettingsTab::Sources);

    // 4. WindowOptions helper produces borderless + transparent windows
    let opts = windows::borderless_window_options(true, windows::MINI_MIN_SIZE);
    assert!(opts.borderless);
    assert!(opts.transparent);
    assert!(opts.always_on_top);
}

#[test]
fn round3_edge_cases_trigger_isolation_late_ocr_reset_privacy_and_cancelled_partial() {
    use slex_core::config::{OcrBackendConfig, OcrEngineConfig};

    // 1. P0-C privacy: cloud VLM config + editing OCR drafts must NOT prematurely alter live ocr_engines.
    let path = temp_config_path("round3-vlm-privacy");
    let mut vlm_cfg = AppConfig::default();
    vlm_cfg.ocr.engines = vec![OcrEngineConfig {
        id: "vlm_openai".into(),
        name: "VLM · gpt-4o-mini".into(),
        enabled: true,
        kind: OcrBackendConfig::VlmOpenAi {
            base_url: "https://api.openai.com/v1".into(),
            api_key: "sk-test".into(),
            model: "gpt-4o-mini".into(),
            prompt: "extract".into(),
            active_prompt_id: None,
        },
    }];
    ConfigStore::save_atomic(&path, &vlm_cfg).unwrap();
    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    assert_eq!(st.ocr_engines.len(), 1);
    assert_eq!(st.ocr_engines[0].id, "vlm_openai");
    st.add_ocr_from_preset(slex_ui::state::OcrPreset::SystemNative);
    // Still shows only vlm_openai until Save + ConfigUpdated confirms backend switch!
    assert_eq!(st.ocr_engines.len(), 1);
    assert_eq!(st.ocr_engines[0].id, "vlm_openai");

    // 2. P0-A: late OcrCapture TranslationStarted with same text as Mini Submitting MUST be rejected.
    st.cancel_pending_ocr();
    st.mini_submit_seq = 10;
    st.last_submitted_text = "Hello".into();
    st.translation_phase = slex_ui::state::TranslationPhase::Submitting;
    assert!(!st.apply_backend_event(BackendEvent::TranslationStarted {
        request_id: RequestId(50),
        client_seq: 1,
        slot: OperationSlot::Ocr,
        raw_text: "Hello".into(),
        cleaned_text: "Hello".into(),
        source_lang: Language::En,
        target_lang: Language::ZhCn,
        trigger: TriggerSource::OcrCapture,
        providers: vec![ProviderDescriptor {
            id: "google".into(),
            name: "Google Translate".into(),
            supports_streaming: false,
        }],
    }));
    assert_eq!(
        st.translation_phase,
        slex_ui::state::TranslationPhase::Submitting
    );
    assert!(st.active_request_id.is_none());

    // 3. P1-02: stale OCR A events after OCR close + new OCR B submit MUST be rejected by client_seq.
    st.ocr_submit_seq = 20;
    st.ocr_session.running = true;
    st.ocr_session.request_id = None;
    st.ocr_copied_feedback = false;
    assert!(!st.apply_backend_event(BackendEvent::OcrStarted {
        request_id: RequestId(51),
        client_seq: 19,
        engine_id: "vlm_openai".into(),
        mode: OcrMode::SilentCopyToClipboard,
    }));
    assert!(!st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(51),
        client_seq: 19,
        engine_id: "vlm_openai".into(),
        text: "Late OCR".into(),
        codes: vec![],
        latency_ms: 10,
        mode: OcrMode::SilentCopyToClipboard,
        from_cache: false,
    }));
    assert!(!st.ocr_copied_feedback);
    assert!(st.ocr_session.running);
    assert!(st.ocr_session.request_id.is_none());

    // 4. P1: cancelled partial streaming text cannot be copied or promoted by swap_languages.
    assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
        request_id: RequestId(60),
        client_seq: 10,
        slot: OperationSlot::Translation,
        raw_text: "Hello".into(),
        cleaned_text: "Hello".into(),
        source_lang: Language::En,
        target_lang: Language::ZhCn,
        trigger: TriggerSource::ManualInput,
        providers: vec![ProviderDescriptor {
            id: "google".into(),
            name: "Google Translate".into(),
            supports_streaming: true,
        }],
    }));
    assert!(st.apply_backend_event(BackendEvent::ProviderDelta {
        request_id: RequestId(60),
        provider_id: "google".into(),
        attempt_id: AttemptId(1),
        delta: "半成品".into(),
    }));
    st.cancel_pending_mini_translation();
    assert!(st.copyable_mini_text().is_none());
    assert_eq!(st.active_provider().unwrap().translation, "");

    // 5. P1-04: same-text rapid resubmit (#62, seq=12) rejects stale earlier (#61, seq=11).
    st.mini_submit_seq = 12;
    st.last_submitted_text = "SameText".into();
    st.translation_phase = slex_ui::state::TranslationPhase::Submitting;
    assert!(!st.apply_backend_event(BackendEvent::TranslationStarted {
        request_id: RequestId(61),
        client_seq: 11,
        slot: OperationSlot::Translation,
        raw_text: "SameText".into(),
        cleaned_text: "SameText".into(),
        source_lang: Language::En,
        target_lang: Language::ZhCn,
        trigger: TriggerSource::ManualInput,
        providers: vec![ProviderDescriptor {
            id: "google".into(),
            name: "Google Translate".into(),
            supports_streaming: false,
        }],
    }));
    assert!(st.active_request_id.is_none());
    assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
        request_id: RequestId(62),
        client_seq: 12,
        slot: OperationSlot::Translation,
        raw_text: "SameText".into(),
        cleaned_text: "SameText".into(),
        source_lang: Language::En,
        target_lang: Language::ZhCn,
        trigger: TriggerSource::ManualInput,
        providers: vec![ProviderDescriptor {
            id: "google".into(),
            name: "Google Translate".into(),
            supports_streaming: false,
        }],
    }));
    assert_eq!(st.active_request_id, Some(RequestId(62)));

    // 6. Round-4 P0-B: TranslateAndShow keeps ocr_session.running = true even if user toggles ocr_auto_translate off mid-flight.
    st.ocr_auto_translate = false;
    st.ocr_submit_seq = 30;
    st.ocr_session.running = true;
    st.ocr_session.request_id = Some(RequestId(70));
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(70),
        client_seq: 30,
        engine_id: "vlm_openai".into(),
        text: "Midflight OCR".into(),
        codes: vec![],
        latency_ms: 10,
        mode: OcrMode::TranslateAndShow,
        from_cache: false,
    }));
    assert!(st.ocr_session.running);
}

#[test]
fn config_save_preserves_live_translations_and_per_window_state_is_isolated() {
    let (mut st, _mock) = mock_platform_state("p1-03-and-p2-isolation");
    // Seed a completed Mini translation
    st.providers[0].translation = "保留的译文".into();
    st.providers[0].completed = true;
    st.mini_dropdown = Some("mini-source-lang");
    st.ocr_dropdown = Some("ocr-lang-select");
    st.settings_dropdown = Some("set-proxy-mode");
    st.mini_notice = Some("Mini 提示".into());
    st.ocr_notice = Some("OCR 提示".into());
    st.settings_notice = Some("Settings 提示".into());

    // Saving config without backend writes disk and merges providers without clobbering translation
    st.save_config();
    assert_eq!(st.providers[0].translation, "保留的译文");
    assert!(st.providers[0].completed);

    // Dismissing notice in one window does not affect other windows
    st.dismiss_ocr_notice();
    assert!(st.ocr_notice.is_none());
    assert_eq!(st.mini_notice.as_deref(), Some("Mini 提示"));
    assert!(st.settings_notice.is_some());

    // Each window owns its own dropdown independently
    st.settings_dropdown = None;
    assert_eq!(st.mini_dropdown, Some("mini-source-lang"));
    assert_eq!(st.ocr_dropdown, Some("ocr-lang-select"));
}

#[test]
fn selection_capture_triggers_translation_and_shell_helpers_work() {
    let path = temp_config_path("step2-selection");
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "mock_sel".into(),
            name: "Mock Sel".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    mock.set_selection_text(Some("Selected from desktop".into()));

    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());

    let mut tx = Tx::default();
    shell::trigger_selection_capture_async(&mut st, &mut tx);
    assert_eq!(st.source_input.text, "Selected from desktop");

    pump_until(&mut st, |s| {
        s.active_provider()
            .is_some_and(|p| p.translation.contains("Selected from desktop") && !p.streaming)
    });

    // Tray menu must contain all core actions including Quit
    let menu = shell::build_tray_menu();
    let ids: Vec<&str> = menu
        .iter()
        .filter_map(|item| match item {
            rune::TrayItem::Action { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert!(ids.contains(&shell::TRAY_MENU_OPEN_MINI));
    assert!(ids.contains(&shell::TRAY_MENU_SELECTION));
    assert!(ids.contains(&shell::TRAY_MENU_OCR));
    assert!(ids.contains(&shell::TRAY_MENU_SETTINGS));
    assert!(ids.contains(&shell::TRAY_MENU_QUIT));

    // Platform-aware hotkey display formatting
    let formatted = shell::format_hotkey_display("Alt+Shift+S");
    if cfg!(target_os = "macos") {
        assert_eq!(formatted, "⌥ + ⇧ + S");
    } else {
        assert_eq!(formatted, "Alt + Shift + S");
    }
    assert_eq!(shell::format_hotkey_display(""), "未设置");

    // Re-entry guard prevents concurrent selection capture
    st.selection_capture_in_flight = true;
    st.source_input = TextEdit::new("Keep existing");
    shell::trigger_selection_capture_async(&mut st, &mut tx);
    assert_eq!(st.source_input.text, "Keep existing");
    st.selection_capture_in_flight = false;

    // Recovery entry invariant: only toggle_mini (not ocr_silent) qualifies as Mini recovery
    st.registered_hotkeys = shell::RegisteredHotkeys::default();
    st.recompute_global_recovery_entry();
    assert!(!st.has_global_recovery_entry);
    assert_eq!(
        on_mini_close_request(&mut st, &mut tx),
        CloseResponse::Close
    );

    st.has_global_recovery_entry = true;
    assert_eq!(
        on_mini_close_request(&mut st, &mut tx),
        CloseResponse::Defer
    );
}

#[test]
fn settings_editable_forms_and_ui_preferences_persist_full_roundtrip() {
    let path = temp_config_path("step3-full-settings");
    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());

    // Edit UI preferences
    st.apply_appearance_theme_idx(2); // Dark
    st.font_size_idx = 2;
    st.ui_font_dirty = true;
    st.mini_width_idx = 2;
    st.ui_width_dirty = true;
    st.window_opacity_idx = 0;
    st.ui_opacity_dirty = true;
    st.default_window_pinned = false;
    st.auto_copy_result = true;
    st.auto_hide_on_blur = false;

    // Edit custom proxy URL
    st.proxy_mode_idx = 2;
    st.proxy_url_edit = TextEdit::new("http://127.0.0.1:7890");

    // Toggling a provider only changes draft, NOT live providers until saved (P1-2)
    let live_google_before = st.providers[0].enabled;
    st.toggle_provider_enabled(&st.draft_translators[0].id.clone());
    assert_eq!(st.providers[0].enabled, live_google_before);
    st.toggle_provider_enabled(&st.draft_translators[0].id.clone());

    // Add & reorder custom provider
    let initial_len = st.draft_translators.len();
    st.add_deepl_provider();
    assert_eq!(st.draft_translators.len(), initial_len + 1);
    let added_id = st.draft_translators.last().unwrap().id.clone();
    st.move_draft_provider(&added_id, -1);
    assert_eq!(st.draft_translators[initial_len - 1].id, added_id);

    // Add & edit an OCR VLM source + Hotkeys
    let initial_ocr_len = st.draft_ocr_engines.len();
    st.add_ocr_from_preset(slex_ui::state::OcrPreset::CustomVlm);
    assert_eq!(st.draft_ocr_engines.len(), initial_ocr_len + 1);
    let added_ocr_id = st.draft_ocr_engines.last().unwrap().id.clone();
    *st.ocr_draft_edit_field_mut(&added_ocr_id, slex_ui::state::OcrDraftField::BaseUrl) =
        TextEdit::new("https://vlm.example.com/v1");
    *st.ocr_draft_edit_field_mut(&added_ocr_id, slex_ui::state::OcrDraftField::ApiKey) =
        TextEdit::new("sk-vlm-12345678");
    *st.ocr_draft_edit_field_mut(&added_ocr_id, slex_ui::state::OcrDraftField::Model) =
        TextEdit::new("qwen-vl-max");
    st.hk_input_edit = TextEdit::new("Ctrl+Alt+T");

    st.save_config();
    assert_eq!(st.config_save_state, ConfigSaveState::Saved);

    // Reload fresh state from disk and verify every single setting hydrated identically
    let mut reloaded =
        SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());
    assert_eq!(reloaded.appearance_theme_idx, 2);
    assert_eq!(reloaded.theme_mode, ThemeMode::Dark);
    assert_eq!(reloaded.font_size_idx, 2);
    assert_eq!(reloaded.mini_width_idx, 2);
    assert_eq!(reloaded.window_opacity_idx, 0);
    assert!(!reloaded.default_window_pinned);
    assert!(!reloaded.mini_pinned);
    assert!(reloaded.auto_copy_result);
    assert!(!reloaded.auto_hide_on_blur);
    assert_eq!(reloaded.proxy_mode_idx, 2);
    assert_eq!(reloaded.proxy_url_edit.text, "http://127.0.0.1:7890");
    assert_eq!(reloaded.draft_translators.len(), initial_len + 1);
    assert_eq!(reloaded.draft_translators[initial_len - 1].id, added_id);
    assert_eq!(reloaded.draft_ocr_engines.len(), initial_ocr_len + 1);
    let reloaded_vlm = reloaded
        .draft_ocr_engines
        .iter()
        .find(|e| e.id == added_ocr_id)
        .expect("reloaded VLM OCR engine");
    match &reloaded_vlm.kind {
        slex_ui::state::OcrDraftKind::VlmOpenAi { model, .. } => {
            assert_eq!(model.text, "qwen-vl-max");
        }
        other => panic!("expected VlmOpenAi draft, got {other:?}"),
    }
    assert_eq!(reloaded.hk_input_edit.text, "Ctrl+Alt+T");

    // P1-4: Direct proxy mode persists across restart
    reloaded.proxy_mode_idx = 1;
    reloaded.save_config();
    let direct_reloaded =
        SlexAppState::from_config_and_platform(path, mock.clone().into_services());
    assert_eq!(direct_reloaded.proxy_mode_idx, 1);
    assert_eq!(
        direct_reloaded.config.network.proxy_mode,
        slex_core::ProxyMode::Direct
    );

    // P1-1: Accessing deleted provider field via draft_edit_field_mut never panics
    let _ = reloaded.draft_edit_field_mut("nonexistent_id", slex_ui::state::DraftField::Name);

    // P2-1 & P2-2: Custom non-preset font_size & Mock OCR preserved when saving unrelated hotkey
    let custom_path = temp_config_path("step3-preserve-custom");
    let mut custom_cfg = AppConfig::default();
    custom_cfg.ui.font_size = 20;
    custom_cfg.ocr.engines = vec![slex_core::config::OcrEngineConfig {
        id: "mock_ocr".into(),
        name: "Mock OCR".into(),
        enabled: true,
        kind: slex_core::config::OcrBackendConfig::Mock {
            fixed_text: "custom".into(),
        },
    }];
    ConfigStore::save_atomic(&custom_path, &custom_cfg).unwrap();
    let mut custom_st =
        SlexAppState::from_config_and_platform(custom_path.clone(), mock.into_services());
    custom_st.hk_ocr_edit = TextEdit::new("Alt+K");
    custom_st.save_config();
    let preserved = ConfigStore::load_or_default(&custom_path).unwrap();
    assert_eq!(preserved.ui.font_size, 20);
    assert_eq!(preserved.ocr.engines, custom_cfg.ocr.engines);
    assert_eq!(preserved.hotkeys.ocr_translate, "Alt+K");
}

#[test]
fn region_capture_crop_math_and_ocr_live_preview_work() {
    // 1. HiDPI reversed drag (bottom-right -> top-left) maps cleanly to physical pixels
    let rect =
        windows::compute_crop_rect((300.0, 200.0), (100.0, 50.0), (960.0, 540.0), (1920, 1080))
            .unwrap();
    assert_eq!(rect.x, 200);
    assert_eq!(rect.y, 100);
    assert_eq!(rect.width, 400);
    assert_eq!(rect.height, 300);

    // 2. Non-integer 1.5x DPI (3840x2160 -> 2560x1440 logical) + out-of-bounds drag clamping
    let rect_150 = windows::compute_crop_rect(
        (-40.0, -20.0),
        (2600.0, 1500.0),
        (2560.0, 1440.0),
        (3840, 2160),
    )
    .unwrap();
    assert_eq!(rect_150.x, 0);
    assert_eq!(rect_150.y, 0);
    assert_eq!(rect_150.width, 3840);
    assert_eq!(rect_150.height, 2160);

    // 3. Tiny accidental click (< 8px) returns None
    assert!(
        windows::compute_crop_rect((50.0, 50.0), (52.0, 52.0), (960.0, 540.0), (960, 540))
            .is_none()
    );

    // 4. Region capture -> re-entry guard -> crop -> live preview_pixels & HiDPI 1:1 layout
    let (mut st, mock) = mock_platform_state("step4-region-capture");
    mock.set_ocr_text("Cropped Region Text");
    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());

    let mut tx = Tx::default();
    st.start_region_capture(OcrMode::TranslateAndShow, &mut tx);
    let first_gen = st.active_region_capture().unwrap().generation;
    assert_eq!(
        st.active_region_capture().unwrap().mode,
        OcrMode::TranslateAndShow
    );

    // Re-entrant hotkey trigger while Selecting must NOT overwrite active session or mode
    st.start_region_capture(OcrMode::SilentCopyToClipboard, &mut tx);
    assert_eq!(st.active_region_capture().unwrap().generation, first_gen);
    assert_eq!(
        st.active_region_capture().unwrap().mode,
        OcrMode::TranslateAndShow
    );

    // Stale async capture callback with old generation must be ignored
    st.finish_async_screen_capture(
        first_gen.wrapping_sub(1),
        Err("stale callback".into()),
        &mut tx,
    );
    assert!(st.active_region_capture().is_some());

    // Cancel & native-close lifecycle are idempotent and return to Idle
    st.cancel_region_capture(&mut tx);
    assert!(matches!(
        st.capture_lifecycle,
        state::CaptureLifecycle::Idle
    ));
    st.handle_capture_window_closed(&mut tx);
    assert!(matches!(
        st.capture_lifecycle,
        state::CaptureLifecycle::Idle
    ));

    // Start a fresh SilentCopy capture, then simulate external native close -> Idle
    st.start_region_capture(OcrMode::SilentCopyToClipboard, &mut tx);
    assert!(st.active_region_capture().is_some());
    st.handle_capture_window_closed(&mut tx);
    assert!(matches!(
        st.capture_lifecycle,
        state::CaptureLifecycle::Idle
    ));

    // Capture & crop a 16x32 region on a 2.0x scale display
    let frame_img = slex_core::ImageData::new_rgba(64, 64, vec![200u8; 64 * 64 * 4]).unwrap();
    st.capture_generation = 99;
    st.capture_lifecycle = state::CaptureLifecycle::Capturing {
        generation: 99,
        mode: OcrMode::SilentCopyToClipboard,
        snapshot: state::CaptureWindowSnapshot::default(),
    };
    st.finish_async_screen_capture(
        99,
        Ok(slex_platform::ScreenFrame {
            image: frame_img,
            origin_x: 0,
            origin_y: 0,
            scale_factor: 2.0,
        }),
        &mut tx,
    );

    // Verify capture overlay drag surface overlays the full window at (0, 0) instead of being pushed off-screen
    {
        let env_cap = Env {
            system_dark: false,
            scale: 1.0,
        };
        let mut cap_rt = Runtime::new(st, windows::view_capture_window, (960.0, 540.0), env_cap);
        cap_rt.frame(0.0);
        let drag_surface = cap_rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("capture-drag-surface"))
            .expect("capture-drag-surface should exist");
        assert!(
            drag_surface.rect[0].abs() < 0.5 && drag_surface.rect[1].abs() < 0.5,
            "capture-drag-surface must start at (0, 0), got {:?}",
            drag_surface.rect
        );
        assert!(
            (drag_surface.rect[2] - 960.0).abs() < 0.5
                && (drag_surface.rect[3] - 540.0).abs() < 0.5,
            "capture-drag-surface must fill window (960x540), got {:?}",
            drag_surface.rect
        );
        st = cap_rt.state;
    }

    let crop = slex_core::Rect {
        x: 0,
        y: 0,
        width: 16,
        height: 32,
    };
    st.finish_region_capture_crop(crop, &mut tx);
    assert!(st.active_region_capture().is_none());
    assert!(st.ocr_session.preview_pixels.is_some());
    assert_eq!(st.ocr_session.image_size, Some((16, 32)));
    assert!((st.ocr_session.preview_scale - 2.0).abs() < f32::EPSILON);

    // Rapid language switch: index 0 ("跟随设置") -> None, index 3 ("日语") -> Some("ja"),
    // stale OcrCompleted from older client_seq must be rejected!
    assert_eq!(state::OCR_LANG_OPTIONS[0], "跟随设置");
    assert_eq!(st.current_ocr_language_hint(), None);
    let seq_before = st.ocr_submit_seq;
    st.select_ocr_lang_and_rerun(3);
    assert_eq!(st.current_ocr_language_hint().as_deref(), Some("ja"));
    assert_eq!(st.ocr_submit_seq, seq_before + 1);
    let latest_seq = st.ocr_submit_seq;
    // Inject stale OcrCompleted for seq_before: must be ignored
    st.apply_backend_event(slex_core::BackendEvent::OcrCompleted {
        request_id: slex_core::RequestId(777),
        client_seq: seq_before,
        engine_id: "system_native".into(),
        text: "STALE_OCR_TEXT".into(),
        codes: vec![],
        mode: OcrMode::SilentCopyToClipboard,
        latency_ms: 12,
        from_cache: false,
    });
    assert_ne!(
        st.active_ocr_engine().unwrap().recognized_text,
        "STALE_OCR_TEXT"
    );
    // Inject matching OcrCompleted for latest_seq: accepted
    st.apply_backend_event(slex_core::BackendEvent::OcrCompleted {
        request_id: slex_core::RequestId(778),
        client_seq: latest_seq,
        engine_id: "system_native".into(),
        text: "FRESH_JA_TEXT".into(),
        codes: vec![],
        mode: OcrMode::SilentCopyToClipboard,
        latency_ms: 15,
        from_cache: false,
    });
    assert_eq!(
        st.active_ocr_engine().unwrap().recognized_text,
        "FRESH_JA_TEXT"
    );

    // OCR view renders real preview element, removes bottom-left image action buttons,
    // and supports Ctrl+wheel/magnify zoom + left-button drag pan.
    let env = Env {
        system_dark: false,
        scale: 2.0,
    };
    let mut rt = Runtime::new(st, windows::view_ocr_window, (840.0, 460.0), env);
    rt.frame(0.0);
    assert!(rt.find("ocr-recapture").is_none());
    assert!(rt.find("ocr-import-image").is_none());
    assert!(rt.find("ocr-zoom").is_none());
    let left_pane = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("ocr-left-pane"))
        .expect("ocr-left-pane should exist");
    let preview_fit = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("ocr-preview-fit"))
        .expect("ocr-preview-fit should exist");
    // Image fills left pane edge-to-edge (only 1px right divider border subtracted from width)
    assert!(
        (preview_fit.rect[2] - (left_pane.rect[2] - 1.0)).abs() < 1.5
            && (preview_fit.rect[3] - left_pane.rect[3]).abs() < 1.5,
        "ocr-preview-fit should fill ocr-left-pane edge-to-edge: fit={:?}, pane={:?}",
        preview_fit.rect,
        left_pane.rect
    );

    let cx = preview_fit.rect[2].mul_add(0.5, preview_fit.rect[0]);
    let cy = preview_fit.rect[3].mul_add(0.5, preview_fit.rect[1]);
    let local_cx = cx - preview_fit.rect[0];
    let local_cy = cy - preview_fit.rect[1];

    // Plain wheel without Ctrl does not zoom
    rt.wheel_event(
        rune::WheelEvent::new(0.0, 120.0)
            .ticks(Some(1.0))
            .at(cx, cy),
    );
    rt.frame(1.0 / 60.0);
    assert!(
        (rt.state.ocr_session.preview_zoom.get() - 1.0).abs() < 1e-4,
        "plain wheel without Ctrl must not zoom"
    );

    // Ctrl + wheel / magnify zooms in around cursor in viewport-local coordinates
    rt.magnify_event(rune::MagnifyEvent::new(0.5).at(cx, cy).wheel(true));
    rt.frame(1.0 / 60.0);
    assert!(
        (rt.state.ocr_session.preview_zoom.get() - 1.5).abs() < 1e-3,
        "expected zoom 1.5, got {}",
        rt.state.ocr_session.preview_zoom.get()
    );
    let pan_after_zoom = rt.state.ocr_session.preview_pan.get();
    // Verify anchor invariance: pan + local_anchor * zoom == local_anchor
    assert!(
        (local_cx.mul_add(1.5, pan_after_zoom[0]) - local_cx).abs() < 1.0
            && (local_cy.mul_add(1.5, pan_after_zoom[1]) - local_cy).abs() < 1.0,
        "zoom must keep cursor anchor fixed: pan={pan_after_zoom:?}, local=({local_cx}, {local_cy})"
    );

    // Left-button drag pans the image; zooming mid-drag does not cause a jump on next move
    rt.pointer_down(cx, cy);
    rt.frame(1.0 / 60.0);
    rt.pointer_move(cx + 20.0, cy - 10.0);
    rt.frame(1.0 / 60.0);
    let pan_mid_drag = rt.state.ocr_session.preview_pan.get();
    rt.wheel_event(
        rune::WheelEvent::new(0.0, 120.0)
            .ticks(Some(1.0))
            .mods(rune::Mods::CTRL)
            .at(cx + 20.0, cy - 10.0),
    );
    rt.frame(1.0 / 60.0);
    let pan_after_mid_zoom = rt.state.ocr_session.preview_pan.get();
    assert!(
        rt.state.ocr_session.preview_zoom.get() > 1.5,
        "Ctrl+wheel should zoom further"
    );
    rt.pointer_move(cx + 30.0, cy - 20.0);
    rt.frame(1.0 / 60.0);
    rt.pointer_up(cx + 30.0, cy - 20.0);
    rt.frame(1.0 / 60.0);
    let pan_after_drag = rt.state.ocr_session.preview_pan.get();
    assert!(
        (pan_mid_drag[0] - (pan_after_zoom[0] + 20.0)).abs() < 1.0
            && (pan_mid_drag[1] - (pan_after_zoom[1] - 10.0)).abs() < 1.0,
        "expected initial pan delta (+20, -10), got before={pan_after_zoom:?} mid={pan_mid_drag:?}"
    );
    assert!(
        (pan_after_drag[0] - (pan_after_mid_zoom[0] + 10.0)).abs() < 1.0
            && (pan_after_drag[1] - (pan_after_mid_zoom[1] - 10.0)).abs() < 1.0,
        "drag after mid-drag zoom must continue smoothly (+10, -10), got mid_zoom={pan_after_mid_zoom:?} after={pan_after_drag:?}"
    );

    // Double-click resets zoom and pan
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(0.05);
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(1.0 / 60.0);
    assert!((rt.state.ocr_session.preview_zoom.get() - 1.0).abs() < 1e-4);
    assert!(rt.state.ocr_session.preview_pan.get()[0].abs() < 1e-4);
    assert!(rt.state.ocr_session.preview_pan.get()[1].abs() < 1e-4);

    // Popover backdrop closes OCR engines popover on outside click
    tap_key(&mut rt, "ocr-more-engines");
    assert!(rt.state.ocr_popover_open);
    assert!(rt.find("ocr-engines-popover-backdrop").is_some());
    tap_key(&mut rt, "ocr-engines-popover-backdrop");
    assert!(!rt.state.ocr_popover_open);
}

#[test]
fn translator_and_ocr_scrolling_status_indicators_and_retry_work() {
    let (mut st, _mock) = mock_platform_state("step5-polish");
    // Use deterministic Mock translators so this unit test never depends on live network.
    for t in &mut st.config.translators {
        t.kind = slex_core::config::TranslatorKind::Mock {
            latency_ms: 5,
            chunk_delay_ms: 2,
            simulate_error: None,
        };
    }
    st.backend = Some(BackendHandle::spawn(st.config.clone(), None, None).unwrap());
    // 50-line long source text to stress height allocation
    st.source_input = rune::TextEdit::new("Long source paragraph line\n".repeat(50));

    // Ensure we have at least 2 enabled providers: first completed with latency, second errored
    let p0_id = st.providers[0].id.clone();
    st.providers[0].enabled = true;
    st.providers[0].completed = true;
    st.providers[0].latency_ms = Some(42);
    st.providers[0].translation = "这是一段非常长的翻译测试结果。\n".repeat(40);
    st.active_provider_id = Some(p0_id.clone());

    if st.providers.len() < 2 {
        st.providers.push(state::ProviderItem {
            id: "err-prov".into(),
            name: "ErrProv".into(),
            meta: "AI".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            group: state::SourceGroup::Ai,
            enabled: true,
            translation: String::new(),
            streaming: false,
            completed: false,
            error: Some("network timeout".into()),
            latency_ms: None,
            from_cache: false,
        });
    } else {
        st.providers[1].enabled = true;
        st.providers[1].error = Some("network timeout".into());
    }
    let p1_id = st.providers[1].id.clone();
    st.active_request_id = Some(slex_core::RequestId(101));

    let env = Env {
        system_dark: false,
        scale: 1.0,
    };
    // 1. 600x420 with 50-line source + 40-line result: non-collapsed result scroll & tabs inside window
    let mut rt = Runtime::new(st, windows::view_mini_window, (600.0, 420.0), env);
    rt.frame(0.0);

    let scroll_el = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("mini-result-scroll"))
        .expect("mini-result-scroll should exist");
    assert!(
        scroll_el.rect[3] >= 40.0,
        "mini-result-scroll collapsed: {:?}",
        scroll_el.rect
    );
    assert!(
        scroll_el.rect[1] + scroll_el.rect[3] <= 420.5,
        "mini-result-scroll overflowed 420px window: {:?}",
        scroll_el.rect
    );
    let tabs_el = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("mini-source-tabs"))
        .expect("mini-source-tabs should remain visible");
    assert!(
        tabs_el.rect[1] + tabs_el.rect[3] <= 420.5,
        "mini-source-tabs pushed off-screen at 600x420: {:?}",
        tabs_el.rect
    );

    // Latency badge + copy button sit in the middle toolbar to the left of clear button
    let elem_rect = |elems: &[rune::ElementInfo], key: &str| {
        elems
            .iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} should render"))
            .rect
    };
    let elems = rt.elements();
    let badge = elems
        .iter()
        .find(|e| e.key.as_deref() == Some("mini-latency-badge"))
        .expect("mini-latency-badge should render");
    assert_eq!(badge.text.as_deref(), Some("42 ms"));
    let copy_rect = elem_rect(&elems, "mini-copy-result");
    let clear_rect = elem_rect(&elems, "mini-clear-source");
    let dst_rect = elem_rect(&elems, "mini-target-lang");
    assert!(
        dst_rect[0] + dst_rect[2] < badge.rect[0]
            && badge.rect[0] + badge.rect[2] < copy_rect[0]
            && copy_rect[0] + copy_rect[2] < clear_rect[0]
            && clear_rect[0] + clear_rect[2] <= 600.5,
        "middle toolbar items should be ordered left-to-right without overlap: dst={:?} badge={:?} copy={:?} clear={:?}",
        dst_rect,
        badge.rect,
        copy_rect,
        clear_rect
    );
    let copy_center_y = copy_rect[3].mul_add(0.5, copy_rect[1]);
    let clear_center_y = clear_rect[3].mul_add(0.5, clear_rect[1]);
    assert!(
        (copy_center_y - clear_center_y).abs() <= 4.0
            && copy_rect[1] + copy_rect[3] <= scroll_el.rect[1] + 1.0,
        "copy button should sit in middle toolbar above result scroll: copy={:?} clear={:?} scroll={:?}",
        copy_rect,
        clear_rect,
        scroll_el.rect
    );
    let err_dot_key = format!("mini-source-tab-{p1_id}-status");
    assert!(
        rt.find(&err_dot_key).is_some(),
        "inactive errored provider tab should show error status dot"
    );

    // 2. Minimum window size 460x320: tabs stay inside window and clicking errored tab + retry works
    let mut small_rt = Runtime::new(rt.state, windows::view_mini_window, (460.0, 320.0), env);
    small_rt.frame(0.0);
    let small_elems = small_rt.elements();
    let small_dst = elem_rect(&small_elems, "mini-target-lang");
    let small_badge = elem_rect(&small_elems, "mini-latency-badge");
    let small_copy = elem_rect(&small_elems, "mini-copy-result");
    let small_clear = elem_rect(&small_elems, "mini-clear-source");
    assert!(
        small_dst[0] + small_dst[2] <= small_badge[0] + 0.5
            && small_badge[0] + small_badge[2] <= small_copy[0] + 0.5
            && small_copy[0] + small_copy[2] <= small_clear[0] + 0.5
            && small_clear[0] + small_clear[2] <= 460.5,
        "middle toolbar overflowed at 460x320: dst={small_dst:?} badge={small_badge:?} copy={small_copy:?} clear={small_clear:?}"
    );
    let small_scroll = small_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("mini-result-scroll"))
        .expect("mini-result-scroll should exist at 460x320");
    assert!(
        small_scroll.rect[3] >= 36.0 && small_scroll.rect[1] + small_scroll.rect[3] <= 320.5,
        "mini-result-scroll invalid at 460x320: {:?}",
        small_scroll.rect
    );
    let small_tabs = small_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("mini-source-tabs"))
        .expect("mini-source-tabs should exist at 460x320");
    assert!(
        small_tabs.rect[1] + small_tabs.rect[3] <= 320.5,
        "mini-source-tabs overflowed 460x320: {:?}",
        small_tabs.rect
    );

    // Click errored tab at 460x320 and click Retry -> backend rejects unknown RequestId(101)
    // and emits ProviderFailed, so UI must NOT stay stuck in Streaming!
    tap_key(&mut small_rt, &format!("mini-source-tab-{p1_id}"));
    assert!(small_rt.find("mini-retry-provider").is_some());
    tap_key(&mut small_rt, "mini-retry-provider");

    let mut rejected = false;
    for _ in 0..80 {
        small_rt.state.poll_tick(0.0);
        let p1 = small_rt
            .state
            .providers
            .iter()
            .find(|p| p.id == p1_id)
            .unwrap();
        if !p1.streaming && p1.error.is_some() {
            rejected = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        rejected,
        "backend rejection of stale RetryProvider must clear streaming and restore error"
    );
    assert_ne!(
        small_rt.state.translation_phase,
        state::TranslationPhase::Streaming
    );

    // 3. Real translation + real single-provider retry lifecycle
    let mut st_real = small_rt.state;
    st_real.source_input = rune::TextEdit::new("Hello retry");
    st_real.select_provider_by_id(&p0_id);
    st_real.trigger_translate();
    let mut completed = false;
    for _ in 0..100 {
        st_real.poll_tick(0.0);
        if st_real.active_request_id.is_some()
            && st_real
                .providers
                .iter()
                .find(|p| p.id == p0_id)
                .is_some_and(|p| p.completed)
        {
            completed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(completed, "initial real translation should complete");

    st_real.retry_active_provider();
    let mut retried_ok = false;
    for _ in 0..100 {
        st_real.poll_tick(0.0);
        if st_real
            .providers
            .iter()
            .find(|p| p.id == p0_id)
            .is_some_and(|p| p.completed && !p.streaming && !p.translation.is_empty())
        {
            retried_ok = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(retried_ok, "real single-provider retry should complete");

    // 4. OCR long text stays bounded inside OCR window with positive scroll height
    st_real.ocr_engines[0].recognized_text = "Long OCR recognized line\n".repeat(45);
    let mut ocr_rt = Runtime::new(st_real, windows::view_ocr_window, (840.0, 460.0), env);
    ocr_rt.frame(0.0);
    let ocr_scroll = ocr_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("ocr-result-scroll"))
        .expect("ocr-result-scroll should exist");
    assert!(
        ocr_scroll.rect[3] >= 40.0 && ocr_scroll.rect[1] + ocr_scroll.rect[3] <= 460.5,
        "ocr-result-scroll invalid: {:?}",
        ocr_scroll.rect
    );
    assert!(ocr_rt.find("ocr-result-markdown").is_some());

    // 5. Empty OCR result in TranslateAndShow mode must stop running and show notice
    let mut st_empty = ocr_rt.state;
    st_empty.ocr_submit_seq = st_empty.ocr_submit_seq.wrapping_add(1);
    let seq = st_empty.ocr_submit_seq;
    st_empty.ocr_session.running = true;
    st_empty.ocr_session.request_id = None;
    st_empty.ocr_notice = None;
    st_empty.apply_backend_event(slex_core::BackendEvent::OcrCompleted {
        request_id: slex_core::RequestId(909),
        client_seq: seq,
        engine_id: "system_native".into(),
        text: "   \n ".into(),
        codes: vec![],
        mode: OcrMode::TranslateAndShow,
        latency_ms: 8,
        from_cache: false,
    });
    assert!(
        !st_empty.ocr_session.running,
        "blank OCR text in TranslateAndShow must terminate ocr_session.running"
    );
    assert!(st_empty.ocr_notice.is_some());

    // 6. Hot-reloading provider config must be picked up immediately by RetryProvider
    let mut updated_cfg = st_empty.config.clone();
    let target_id = p0_id.clone();
    for t in &mut updated_cfg.translators {
        if t.id == target_id {
            t.kind = slex_core::config::TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 2,
                simulate_error: Some("reloaded-config-sentinel".into()),
            };
        }
    }
    let _ = st_empty
        .backend
        .as_ref()
        .unwrap()
        .send(slex_core::BackendCommand::UpdateConfig(Box::new(
            updated_cfg,
        )));
    for _ in 0..50 {
        st_empty.poll_tick(0.0);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    st_empty.retry_active_provider();
    let mut got_reloaded = false;
    for _ in 0..100 {
        st_empty.poll_tick(0.0);
        if st_empty
            .providers
            .iter()
            .find(|p| p.id == p0_id)
            .is_some_and(|p| {
                !p.streaming
                    && p.error
                        .as_deref()
                        .is_some_and(|e| e.contains("reloaded-config-sentinel"))
            })
        {
            got_reloaded = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        got_reloaded,
        "single-provider retry after config reload must use updated translator config"
    );
}

#[test]
fn dropdown_open_close_keeps_root_tree_stable_and_stops_repainting() {
    let (st, _mock) = mock_platform_state("dropdown-no-flicker");
    let env = Env {
        system_dark: false,
        scale: 1.0,
    };
    let mut rt = Runtime::new(st, windows::view_mini_window, (600.0, 420.0), env);
    rt.frame(0.0);

    let path_before = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("mini-window-card"))
        .expect("mini-window-card should exist before dropdown open")
        .path;

    // Open source language dropdown
    tap_key(&mut rt, "mini-source-lang");
    assert_eq!(rt.state.mini_dropdown, Some("mini-source-lang"));
    assert!(rt.find("mini-source-lang-menu").is_some());
    assert!(rt.find("mini-source-lang-backdrop").is_some());

    let path_open = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("mini-window-card"))
        .expect("mini-window-card should stay mounted when dropdown opens")
        .path;
    assert_eq!(
        path_before, path_open,
        "opening dropdown must NOT change window root path or remount mini-window-card"
    );

    // Settle transitions and verify idle frames do not continuously repaint the window or dropdown
    // (ignoring the blinking text caret inside mini-source-input).
    rt.settle_all();
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    let idle_damage = rt.frame_damage();
    assert!(
        !idle_damage
            .repainted
            .iter()
            .any(|p| p == "window-root/mini-window-card" || p.contains("mini-source-lang")),
        "idle frame with open dropdown should not repaint window card or dropdown, got: {:?}",
        idle_damage.repainted
    );

    // Clicking outside backdrop closes the dropdown cleanly
    tap_key(&mut rt, "mini-source-lang-backdrop");
    assert_eq!(rt.state.mini_dropdown, None);
    assert!(rt.find("mini-source-lang-menu").is_none());
}

#[test]
fn settings_auto_save_debounces_flushes_and_handles_concurrent_edits() {
    let (mut st, _mock) = mock_platform_state("settings-auto-save");
    st.backend = Some(BackendHandle::spawn(st.config.clone(), None, None).unwrap());

    // 1. Production settings view displays live auto-save status without manual Save button
    let env = Env {
        system_dark: false,
        scale: 1.0,
    };
    let mut rt = Runtime::new(st, windows::view_settings_window, (920.0, 620.0), env);
    rt.frame(0.0);
    assert!(rt.find("settings-autosave-status").is_some());
    assert!(rt.find("settings-save").is_none());

    // 2. Edit auto_copy_result + log_level -> debounced auto-save fires after 0.40s
    let mut st = rt.state;
    st.auto_copy_result = true;
    st.log_level_idx = 3; // Debug
    assert!(st.poll_tick(1.0));
    assert!(st.auto_save_due_at.is_some());
    assert_eq!(st.config_save_state, ConfigSaveState::Idle);

    // Before debounce expires, still Idle
    assert!(st.poll_tick(1.2));
    assert_eq!(st.config_save_state, ConfigSaveState::Idle);

    // At 1.9s (>= 1.85s), auto-save triggers automatically
    st.poll_tick(1.9);
    assert_eq!(st.config_save_state, ConfigSaveState::Applying);
    pump_until(&mut st, |s| s.config_save_state == ConfigSaveState::Saved);

    let disk = ConfigStore::load_or_default(&st.config_path).unwrap();
    assert!(disk.ui.auto_copy_result);
    assert_eq!(disk.ui.log_level, LogLevel::Debug);

    // 3. Invalid edit fails once and does NOT loop-retry on subsequent ticks
    st.proxy_mode_idx = 2;
    st.proxy_url_edit = TextEdit::new("://bad-proxy");
    st.poll_tick(2.0);
    st.poll_tick(2.9);
    pump_until(&mut st, |s| s.config_save_state == ConfigSaveState::Failed);
    assert!(st.auto_save_due_at.is_none());
    // Additional idle ticks and quit-flush must NOT re-enter Applying or write the rejected config
    st.poll_tick(3.0);
    st.poll_tick(4.0);
    assert_eq!(st.config_save_state, ConfigSaveState::Failed);
    st.flush_pending_auto_save_on_quit();
    let disk_after_bad_quit = ConfigStore::load_or_default(&st.config_path).unwrap();
    assert_ne!(
        disk_after_bad_quit.network.proxy_url.as_deref(),
        Some("://bad-proxy"),
        "flush_pending_auto_save_on_quit must never persist a rejected/invalid config"
    );

    // Fixing the invalid proxy URL automatically triggers a new save and succeeds
    st.proxy_url_edit = TextEdit::new("http://127.0.0.1:7890");
    st.poll_tick(5.0);
    assert!(st.auto_save_due_at.is_some());
    st.poll_tick(5.9);
    pump_until(&mut st, |s| s.config_save_state == ConfigSaveState::Saved);
    let disk_fixed = ConfigStore::load_or_default(&st.config_path).unwrap();
    assert_eq!(
        disk_fixed.network.proxy_url.as_deref(),
        Some("http://127.0.0.1:7890")
    );

    // 4. Flush on close persists immediately without waiting for debounce
    st.auto_hide_on_blur = false;
    st.poll_tick(6.0);
    assert!(st.auto_save_due_at.is_some());
    st.flush_pending_auto_save();
    pump_until(&mut st, |s| s.config_save_state == ConfigSaveState::Saved);
    let disk_flushed = ConfigStore::load_or_default(&st.config_path).unwrap();
    assert!(!disk_flushed.ui.auto_hide_on_blur);

    // 5. Quit flush without any user edits must NOT overwrite untouched normalized config.
    let inflight_path = temp_config_path("inflight-autosave");
    let mut custom_timeout_cfg = AppConfig::default();
    custom_timeout_cfg.network.timeout_secs = 99;
    ConfigStore::save_atomic(&inflight_path, &custom_timeout_cfg).unwrap();
    let mock3 = MockPlatform::new();
    let mut st_inf =
        SlexAppState::from_config_and_platform(inflight_path.clone(), mock3.into_services());
    st_inf.backend = Some(BackendHandle::spawn(st_inf.config.clone(), None, None).unwrap());
    st_inf.flush_pending_auto_save_on_quit();
    assert_eq!(
        ConfigStore::load_or_default(&inflight_path)
            .unwrap()
            .network
            .timeout_secs,
        99
    );

    // 6. Quitting while a valid save is in flight (PendingConfigOp::Save) still persists it.
    st_inf.auto_copy_result = true;
    st_inf.save_config();
    assert_eq!(st_inf.config_save_state, ConfigSaveState::Applying);
    st_inf.flush_pending_auto_save_on_quit();
    assert!(
        ConfigStore::load_or_default(&inflight_path)
            .unwrap()
            .ui
            .auto_copy_result,
        "quit flush must persist an in-flight valid PendingConfigOp::Save"
    );
}

#[test]
fn ocr_footer_houses_result_controls_and_lang_dropdown_opens_upward() {
    let env = rune::Env {
        scale: 1.0,
        system_dark: true,
    };
    for size in [windows::OCR_DEFAULT_SIZE, windows::OCR_MIN_SIZE] {
        let (st, _mock) = mock_platform_state("ocr-footer-layout");
        let mut rt = Runtime::new(st, windows::view_ocr_window, size, env);
        rt.frame(0.0);

        let right_pane = rt.find("ocr-right-pane").expect("right pane");
        let engine_tabs = rt.find("ocr-engine-tabs").expect("engine tabs");
        let lang = rt.find("ocr-lang-select").expect("lang select");
        let orig = rt.find("ocr-mode-original").expect("original tab");
        let trans = rt.find("ocr-mode-translated").expect("translated tab");
        let provider = rt.find("ocr-provider-select").expect("provider select");
        let copy = rt.find("ocr-copy").expect("copy button");
        let more = rt.find("ocr-more-engines").expect("more engines");

        // All moved controls sit in the bottom footer row, well below the right pane center
        // and aligned on the same horizontal centerline as the engine tabs.
        for pt in [lang, orig, trans, provider, copy, more] {
            assert!(
                pt.1 > right_pane.1 && (pt.1 - engine_tabs.1).abs() <= 4.0,
                "control should align in bottom footer (size={size:?}): {pt:?} vs engine_tabs={engine_tabs:?}"
            );
            assert!(
                pt.0 > 0.0 && pt.0 < size.0,
                "control should stay inside window width (size={size:?}): {pt:?}"
            );
        }

        // Left-to-right monotonic ordering across the footer bar.
        assert!(engine_tabs.0 < lang.0);
        assert!(lang.0 < orig.0);
        assert!(orig.0 < trans.0);
        assert!(trans.0 < provider.0);
        assert!(provider.0 < copy.0);
        assert!(copy.0 < more.0);

        // Opening language dropdown anchors upward above the footer trigger.
        tap_key(&mut rt, "ocr-lang-select");
        let menu = rt.find("ocr-lang-select-menu").expect("lang dropdown menu");
        assert!(
            menu.1 < lang.1,
            "lang menu must open upward above footer trigger: menu={menu:?}, trigger={lang:?}"
        );
        assert!(
            menu.1 > 0.0 && menu.1 < size.1,
            "lang menu must remain inside window: {menu:?}"
        );

        // Close language dropdown before opening translation provider dropdown.
        tap_key(&mut rt, "ocr-lang-select");

        // Opening translation provider dropdown also anchors upward above the footer trigger.
        tap_key(&mut rt, "ocr-provider-select");
        let prov_menu = rt
            .find("ocr-provider-select-menu")
            .expect("provider dropdown menu");
        assert!(
            prov_menu.1 < provider.1,
            "provider menu must open upward above footer trigger: menu={prov_menu:?}, trigger={provider:?}"
        );
        assert!(
            prov_menu.1 > 0.0 && prov_menu.1 < size.1,
            "provider menu must remain inside window: {prov_menu:?}"
        );
    }
}

#[test]
fn borderless_windows_expose_all_eight_drag_resize_edges() {
    use rune::ResizeEdge;

    type WindowViewFn = fn(&SlexAppState, &mut rune::Cx<SlexAppState>) -> rune::El;

    let env = rune::Env {
        scale: 1.0,
        system_dark: true,
    };
    let cases: &[(&str, WindowViewFn, (f32, f32))] = &[
        (
            "mini",
            windows::view_mini_window,
            windows::MINI_DEFAULT_SIZE,
        ),
        ("ocr", windows::view_ocr_window, windows::OCR_DEFAULT_SIZE),
        (
            "settings",
            windows::view_settings_window,
            windows::SETTINGS_DEFAULT_SIZE,
        ),
    ];

    for &(name, view_fn, (w, h)) in cases {
        let (st, _mock) = mock_platform_state(&format!("resize-edges-{name}"));
        let mut rt = Runtime::new(st, view_fn, (w, h), env);
        rt.frame(0.0);

        let probes = [
            (w * 0.5, 1.0, ResizeEdge::North),
            (w * 0.5, h - 1.0, ResizeEdge::South),
            (1.0, h * 0.5, ResizeEdge::West),
            (w - 1.0, h * 0.5, ResizeEdge::East),
            (1.0, 1.0, ResizeEdge::NorthWest),
            (w - 1.0, 1.0, ResizeEdge::NorthEast),
            (1.0, h - 1.0, ResizeEdge::SouthWest),
            (w - 1.0, h - 1.0, ResizeEdge::SouthEast),
        ];
        for (x, y, expected) in probes {
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            assert_eq!(
                rt.take_resize_action(),
                Some(expected),
                "{name} window at ({x}, {y}) should trigger {expected:?}"
            );
        }
    }
}

#[test]
fn window_placement_persists_roundtrip_and_respects_min_size_and_minimized_guard() {
    use rune::WindowPlacement;
    use slex_core::SavedWindowPlacement;

    // 1. Minimized without restore frame must not overwrite saved position.
    let minimized = WindowPlacement {
        position: (-32000, -32000),
        content_size: (0, 0),
        scale: 1.0,
        minimized: true,
        ..Default::default()
    };
    assert!(windows::from_rune_placement(&minimized).is_none());

    // 2. Normal placement converts cleanly and clamps to min_size on restore.
    let normal = WindowPlacement {
        position: (240, 160),
        content_position: (240, 160),
        content_size: (500, 300),
        scale: 1.5,
        ..Default::default()
    };
    let saved = windows::from_rune_placement(&normal).expect("valid saved placement");
    assert_eq!(
        saved,
        SavedWindowPlacement {
            x: 240,
            y: 160,
            width: 500,
            height: 300,
            scale: 1.5,
            maximized: false,
        }
    );
    let restored = windows::to_rune_placement(&saved, windows::OCR_MIN_SIZE);
    assert_eq!(restored.position, (240, 160));
    assert_eq!(restored.content_size, (1050, 540)); // 700*1.5, 360*1.5

    // 3. Debounced placement save writes config.toml without triggering settings auto-save.
    let (mut st, _mock) = mock_platform_state("placement-persist");
    let path = st.config_path.clone();
    let mut tx = rune::Tx::default();
    assert!(!windows::on_placement_ocr(&mut st, normal, &mut tx));
    assert!(st.auto_save_due_at.is_none());
    assert!(st.placement_save_due_at.is_some());

    st.poll_tick(1.0);
    assert!(st.placement_save_due_at.is_none());

    let reloaded = ConfigStore::load_or_default(&path).expect("reload saved config");
    assert_eq!(reloaded.ui.ocr_window, Some(saved));
}

#[test]
fn global_hotkeys_suppressed_when_foreground_is_fullscreen() {
    let (mut st, mock) = mock_platform_state("fullscreen-hotkey-guard");
    mock.set_selection_text(Some("Selected in fullscreen".into()));
    assert!(st.config.hotkeys.disable_in_fullscreen);
    assert!(st.disable_hotkeys_in_fullscreen);

    let mut tx = rune::Tx::default();

    // 1. Foreground fullscreen + setting enabled -> all global hotkeys are suppressed.
    mock.set_foreground_fullscreen(true);
    st.screen = ActiveScreen::Settings(state::SettingsTab::Shortcuts);
    st.source_input = TextEdit::new("Initial");

    shell::on_hotkey_toggle_mini(&mut st, &mut tx);
    assert_eq!(
        st.screen,
        ActiveScreen::Settings(state::SettingsTab::Shortcuts)
    );

    shell::on_hotkey_translate_selection(&mut st, &mut tx);
    assert_eq!(st.source_input.text, "Initial");

    shell::on_hotkey_ocr_translate(&mut st, &mut tx);
    assert!(matches!(
        st.capture_lifecycle,
        state::CaptureLifecycle::Idle
    ));

    shell::on_hotkey_ocr_silent(&mut st, &mut tx);
    assert!(matches!(
        st.capture_lifecycle,
        state::CaptureLifecycle::Idle
    ));

    // 2. Setting disabled while still fullscreen -> hotkeys fire immediately without waiting for save.
    st.disable_hotkeys_in_fullscreen = false;

    shell::on_hotkey_translate_selection(&mut st, &mut tx);
    assert_eq!(st.source_input.text, "Selected in fullscreen");

    shell::on_hotkey_ocr_translate(&mut st, &mut tx);
    assert!(st.active_region_capture().is_some());
    st.cancel_region_capture(&mut tx);

    // 3. Re-enable setting & leave fullscreen -> hotkeys fire normally.
    st.disable_hotkeys_in_fullscreen = true;
    assert!(st.disable_hotkeys_in_fullscreen);
    mock.set_foreground_fullscreen(false);
    st.source_input = TextEdit::new("Before non-fullscreen");

    shell::on_hotkey_translate_selection(&mut st, &mut tx);
    assert_eq!(st.source_input.text, "Selected in fullscreen");

    shell::on_hotkey_ocr_silent(&mut st, &mut tx);
    assert!(st.active_region_capture().is_some());
    st.cancel_region_capture(&mut tx);
}

#[test]
fn multi_openai_translators_and_on_demand_cached_ocr_engines() {
    let path = temp_config_path("multi-providers-and-ocr-cache");
    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());

    // Preset lists only keep custom OpenAI format alongside traditional / native engines.
    assert_eq!(
        state::TranslatorPreset::ALL,
        [
            state::TranslatorPreset::OpenAiCustom,
            state::TranslatorPreset::GoogleTranslate,
            state::TranslatorPreset::DeepL,
        ]
    );
    assert_eq!(
        state::OcrPreset::ALL,
        [
            state::OcrPreset::SystemNative,
            state::OcrPreset::PaddleOcrLocal,
            state::OcrPreset::PaddleOcrApi,
            state::OcrPreset::CustomVlm,
        ]
    );

    // 1. Add multiple custom OpenAI-compatible translation providers alongside default empty one.
    let initial_openai_count = st
        .draft_translators
        .iter()
        .filter(|d| matches!(d.kind, state::TranslatorDraftKind::OpenAi { .. }))
        .count();
    assert_eq!(initial_openai_count, 1);
    st.add_translator_from_preset(state::TranslatorPreset::OpenAiCustom);
    st.add_translator_from_preset(state::TranslatorPreset::OpenAiCustom);
    st.add_translator_from_preset(state::TranslatorPreset::OpenAiCustom);

    let openai_count = st
        .draft_translators
        .iter()
        .filter(|d| matches!(d.kind, state::TranslatorDraftKind::OpenAi { .. }))
        .count();
    assert_eq!(openai_count, initial_openai_count + 3);
    let first_custom = st
        .draft_translators
        .iter()
        .find(|d| d.id == "openai_custom")
        .expect("default custom translator");
    assert!(!first_custom.enabled);
    assert_eq!(first_custom.summary_meta(), "未填写模型 · 未填写 Base URL");
    assert!(
        st.draft_translators
            .iter()
            .any(|d| d.id == "openai_custom_2")
    );
    assert!(
        st.draft_translators
            .iter()
            .any(|d| d.id == "openai_custom_3")
    );
    assert!(
        st.draft_translators
            .iter()
            .any(|d| d.id == "openai_custom_4")
    );

    // 2. Add multiple custom VLM OCR sources alongside SystemNative.
    st.add_ocr_from_preset(state::OcrPreset::CustomVlm);
    let vlm_1 = st.draft_ocr_engines.last().unwrap().id.clone();
    assert!(!st.draft_ocr_engines.last().unwrap().enabled);
    assert_eq!(
        st.draft_ocr_engines.last().unwrap().summary_meta(),
        "未填写模型 · 未填写 Base URL"
    );
    // Auto-save with newly added empty disabled custom sources succeeds cleanly.
    st.save_config();
    assert_eq!(st.config_save_state, state::ConfigSaveState::Saved);

    // Fill and enable two custom VLM OCR engines.
    *st.ocr_draft_edit_field_mut(&vlm_1, state::OcrDraftField::BaseUrl) =
        TextEdit::new("https://api.openai.com/v1");
    *st.ocr_draft_edit_field_mut(&vlm_1, state::OcrDraftField::Model) =
        TextEdit::new("gpt-4o-mini");
    st.toggle_ocr_engine_enabled(&vlm_1);

    st.add_ocr_from_preset(state::OcrPreset::CustomVlm);
    let vlm_2 = st.draft_ocr_engines.last().unwrap().id.clone();
    *st.ocr_draft_edit_field_mut(&vlm_2, state::OcrDraftField::BaseUrl) =
        TextEdit::new("https://generativelanguage.googleapis.com/v1beta/openai");
    *st.ocr_draft_edit_field_mut(&vlm_2, state::OcrDraftField::Model) =
        TextEdit::new("gemini-2.5-flash");
    st.toggle_ocr_engine_enabled(&vlm_2);

    st.save_config();
    assert_eq!(st.config_save_state, state::ConfigSaveState::Saved);
    assert_eq!(st.ocr_engines.len(), 3);

    // 3. On-demand OCR execution + per-engine cache when switching tabs in OCR panel.
    let img = slex_core::ImageData::new_rgba(4, 4, vec![255; 64]).unwrap();
    st.run_ocr_with_image_mode(img, OcrMode::SilentCopyToClipboard);
    // Simulate active backend run (no live backend spawned in this unit test).
    st.ocr_session.running = true;
    let first_seq = st.ocr_submit_seq;
    let first_id = st.ocr_engines[0].id.clone();
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(101),
        client_seq: first_seq,
        engine_id: first_id,
        text: "Result from engine 0".into(),
        codes: vec![],
        latency_ms: 10,
        mode: OcrMode::SilentCopyToClipboard,
        from_cache: false,
    }));
    assert_eq!(st.current_ocr_display_text(), "Result from engine 0");

    // Switching to engine 1 (uncached for this screenshot) triggers an on-demand run.
    st.select_ocr_engine(1);
    assert_eq!(st.active_ocr_engine_idx, 1);
    assert_eq!(st.ocr_submit_seq, first_seq + 1);
    st.ocr_session.running = true;
    let second_seq = st.ocr_submit_seq;
    let second_id = st.ocr_engines[1].id.clone();
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(102),
        client_seq: second_seq,
        engine_id: second_id,
        text: "Result from engine 1".into(),
        codes: vec![],
        latency_ms: 20,
        mode: OcrMode::SilentCopyToClipboard,
        from_cache: false,
    }));
    assert_eq!(st.current_ocr_display_text(), "Result from engine 1");

    // Switching back to engine 0 and again to engine 1 hits cache without dispatching a new run.
    st.select_ocr_engine(0);
    assert_eq!(st.ocr_submit_seq, second_seq);
    assert_eq!(st.current_ocr_display_text(), "Result from engine 0");
    st.select_ocr_engine(1);
    assert_eq!(st.ocr_submit_seq, second_seq);
    assert_eq!(st.current_ocr_display_text(), "Result from engine 1");
}

#[test]
fn auto_save_preserves_text_input_focus_and_caret() {
    let path = temp_config_path("autosave-keeps-focus");
    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());

    // 1. Translator draft TextEdit keeps `focused == true` across auto-save commit.
    st.add_translator_from_preset(state::TranslatorPreset::OpenAiCustom);
    let tr_id = st.draft_translators.last().unwrap().id.clone();
    {
        let key_edit = st.draft_edit_field_mut(&tr_id, state::DraftField::ApiKey);
        key_edit.focused = true;
        key_edit.text.push_str("sk-a");
    }
    assert!(st.poll_tick(1.0));
    assert!(st.poll_tick(2.0));
    assert_eq!(st.config_save_state, state::ConfigSaveState::Saved);
    let key_edit_after = st.draft_edit_field_mut(&tr_id, state::DraftField::ApiKey);
    assert!(
        key_edit_after.focused,
        "auto-save must NEVER clear TextEdit::focused on translator inputs"
    );
    assert_eq!(key_edit_after.text, "sk-a");

    // 2. OCR draft TextEdit keeps `focused == true` across auto-save commit.
    st.add_ocr_from_preset(state::OcrPreset::CustomVlm);
    let ocr_id = st.draft_ocr_engines.last().unwrap().id.clone();
    {
        let key_edit = st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::ApiKey);
        key_edit.focused = true;
        key_edit.text.push_str("AIza-1");
    }
    assert!(st.poll_tick(3.0));
    assert!(st.poll_tick(4.0));
    assert_eq!(st.config_save_state, state::ConfigSaveState::Saved);
    let ocr_key_after = st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::ApiKey);
    assert!(
        ocr_key_after.focused,
        "auto-save must NEVER clear TextEdit::focused on OCR inputs"
    );
    assert_eq!(ocr_key_after.text, "AIza-1");
}

#[test]
fn ocr_output_mode_remembers_last_selection_across_runs_and_restarts() {
    let path = temp_config_path("ocr-output-mode-persist");
    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());

    // 1. Default is Original; completing OCR in TranslateAndShow must keep Original.
    assert_eq!(st.ocr_mode, OcrOutputMode::Original);
    let img = ImageData::new_rgba(4, 4, vec![255; 64]).unwrap();
    st.run_ocr_with_image_mode(img.clone(), OcrMode::TranslateAndShow);
    st.ocr_session.running = true;
    let seq1 = st.ocr_submit_seq;
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(201),
        client_seq: seq1,
        engine_id: "system_native".into(),
        text: "First OCR".into(),
        codes: vec![],
        latency_ms: 5,
        mode: OcrMode::TranslateAndShow,
        from_cache: false,
    }));
    assert_eq!(st.ocr_mode, OcrOutputMode::Original);

    // 2. Switch to Translated -> persists via auto-save and stays Translated on next OCR.
    st.ocr_mode = OcrOutputMode::Translated;
    assert!(st.poll_tick(1.0));
    assert!(st.poll_tick(2.0));
    assert_eq!(st.config_save_state, ConfigSaveState::Saved);

    st.run_ocr_with_image_mode(img, OcrMode::TranslateAndShow);
    st.ocr_session.running = true;
    let seq2 = st.ocr_submit_seq;
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(202),
        client_seq: seq2,
        engine_id: "system_native".into(),
        text: "Second OCR".into(),
        codes: vec![],
        latency_ms: 5,
        mode: OcrMode::TranslateAndShow,
        from_cache: false,
    }));
    assert_eq!(st.ocr_mode, OcrOutputMode::Translated);

    // 3. Reloading from disk restores Translated.
    let reloaded = SlexAppState::from_config_and_platform(path, mock.into_services());
    assert_eq!(reloaded.ocr_mode, OcrOutputMode::Translated);
}

#[test]
fn mini_target_lang_auto_display_swap_and_dispatch() {
    let path = temp_config_path("mini-target-auto");
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "mock_tr".into(),
            name: "Mock Translator".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());

    // 1. Default config initializes mini target_lang to Auto and exposes it in TARGET_LANG_CHOICES.
    assert_eq!(st.source_lang, Language::Auto);
    assert_eq!(st.target_lang, Language::Auto);
    assert_eq!(state::TARGET_LANG_CHOICES[0], (Language::Auto, "自动切换"));
    assert_eq!(
        state::choice_index_for_language(state::TARGET_LANG_CHOICES, &st.target_lang),
        0
    );
    assert_eq!(state::target_language_label(&Language::Auto), "自动切换");

    // 2. Display string tracks resolved target dynamically.
    assert_eq!(st.target_lang_display(), "自动切换");

    st.source_input = TextEdit::new("今天天气不错");
    assert_eq!(st.source_lang_display(), "自动 · 简体中文");
    assert_eq!(st.target_lang_display(), "自动 · 英语");

    st.source_input = TextEdit::new("Hello world");
    assert_eq!(st.source_lang_display(), "自动 · 英语");
    assert_eq!(st.target_lang_display(), "自动 · 简体中文");

    st.source_input = TextEdit::new("");
    st.source_lang = Language::ZhCn;
    assert_eq!(st.target_lang_display(), "自动 · 英语");

    // 3. Real backend resolves target=Auto dynamically for Chinese vs English.
    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());
    st.source_lang = Language::Auto;
    st.target_lang = Language::Auto;

    st.source_input = TextEdit::new("你好世界");
    st.trigger_translate();
    pump_until(&mut st, |s| {
        s.active_provider()
            .is_some_and(|p| p.completed && !p.streaming)
    });
    assert!(
        st.active_provider().unwrap().translation.contains(":en]"),
        "Chinese input with target=Auto must resolve to en, got: {}",
        st.active_provider().unwrap().translation
    );

    st.source_input = TextEdit::new("Hello world");
    st.trigger_translate();
    pump_until(&mut st, |s| {
        s.active_provider()
            .is_some_and(|p| p.completed && !p.streaming)
    });
    assert!(
        st.active_provider()
            .unwrap()
            .translation
            .contains(":zh-CN]"),
        "English input with target=Auto must resolve to zh-CN, got: {}",
        st.active_provider().unwrap().translation
    );

    // 4. swap_languages never leaves Auto or identical source/target.
    st.source_lang = Language::Auto;
    st.target_lang = Language::Auto;
    st.source_input = TextEdit::new("今天天气不错");
    st.swap_languages();
    assert_eq!(st.source_lang, Language::En);
    assert_eq!(st.target_lang, Language::ZhCn);

    st.source_lang = Language::Auto;
    st.target_lang = Language::Auto;
    st.source_input = TextEdit::new("");
    st.swap_languages();
    assert_eq!(st.source_lang, Language::ZhCn);
    assert_eq!(st.target_lang, Language::En);

    st.source_lang = Language::En;
    st.target_lang = Language::Auto;
    st.source_input = TextEdit::new("");
    st.swap_languages();
    assert_eq!(st.source_lang, Language::ZhCn);
    assert_eq!(st.target_lang, Language::En);
}

#[test]
fn mini_hides_lower_panel_when_empty_and_auto_translates_without_enter() {
    let path = temp_config_path("mini-compact-auto-translate");
    let cfg = AppConfig {
        translators: vec![TranslatorConfig {
            id: "mock_auto".into(),
            name: "Mock Auto".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        }],
        ..AppConfig::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());

    let env = Env {
        system_dark: false,
        scale: 1.0,
    };
    let mut rt = Runtime::new(
        st,
        windows::view_mini_window,
        windows::MINI_COMPACT_DEFAULT_SIZE,
        env,
    );
    rt.frame(0.0);

    // 1. Empty source hides the entire lower panel (result area + provider bar).
    assert!(!rt.state.should_show_mini_lower_panel());
    assert!(rt.find("mini-lower-panel").is_none());
    assert!(rt.find("mini-result-scroll").is_none());
    assert!(rt.find("mini-source-tabs").is_none());

    // 1b. In compact mode, language dropdowns open upward inside the window rather than below it.
    let src_trigger = rt.find("mini-source-lang").expect("source lang trigger");
    tap_key(&mut rt, "mini-source-lang");
    let src_menu = rt
        .find("mini-source-lang-menu")
        .expect("source lang menu in compact mode");
    assert!(
        src_menu.1 < src_trigger.1,
        "compact mode source lang menu must open upward: menu={src_menu:?}, trigger={src_trigger:?}"
    );
    assert!(
        src_menu.1 > 0.0 && src_menu.1 < windows::MINI_COMPACT_DEFAULT_SIZE.1,
        "compact mode source lang menu must remain inside window: {src_menu:?}"
    );
    tap_key(&mut rt, "mini-source-lang"); // close dropdown before continuing

    // 2. Typing text schedules debounced auto-translate; before debounce fires, lower panel stays hidden.
    rt.state.source_input = TextEdit::new("Auto translate me");
    assert!(rt.state.poll_tick(1.0));
    assert!(rt.state.auto_translate_due_at.is_some());
    assert!(!rt.state.should_show_mini_lower_panel());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("mini-lower-panel").is_none());

    // Still before debounce deadline -> has not started translating yet.
    rt.state.poll_tick(1.2);
    assert!(rt.state.auto_translate_due_at.is_some());
    assert!(!rt.state.should_show_mini_lower_panel());

    // 3. Once debounce expires, translation starts automatically without pressing Enter,
    // and the lower panel mounts.
    assert!(
        rt.state
            .poll_tick(1.0 + state::AUTO_TRANSLATE_DEBOUNCE_SECS + 0.05)
    );
    assert!(rt.state.auto_translate_due_at.is_none());
    assert!(rt.state.should_show_mini_lower_panel());

    pump_until(&mut rt.state, |s| {
        s.active_provider()
            .is_some_and(|p| p.completed && p.translation.contains("Auto translate me"))
    });

    let mut expanded_rt = Runtime::new(
        rt.state,
        windows::view_mini_window,
        windows::MINI_DEFAULT_SIZE,
        env,
    );
    expanded_rt.frame(0.0);
    assert!(expanded_rt.find("mini-lower-panel").is_some());
    assert!(expanded_rt.find("mini-result-scroll").is_some());
    assert!(expanded_rt.find("mini-source-tabs").is_some());

    // 4. Editing while already expanded keeps lower panel visible (no collapse flicker) and re-translates.
    expanded_rt.state.source_input = TextEdit::new("Auto translate updated");
    expanded_rt.state.poll_tick(3.0);
    assert!(expanded_rt.state.auto_translate_due_at.is_some());
    assert!(expanded_rt.state.should_show_mini_lower_panel());
    expanded_rt
        .state
        .poll_tick(3.0 + state::AUTO_TRANSLATE_DEBOUNCE_SECS + 0.05);
    pump_until(&mut expanded_rt.state, |s| {
        s.active_provider()
            .is_some_and(|p| p.completed && p.translation.contains("Auto translate updated"))
    });

    // 5. Clicking Clear collapses the lower panel and cancels pending auto-translate.
    tap_key(&mut expanded_rt, "mini-clear-source");
    assert!(!expanded_rt.state.should_show_mini_lower_panel());
    assert!(expanded_rt.state.auto_translate_due_at.is_none());
    expanded_rt.settle_all();
    expanded_rt.frame(1.0 / 60.0);
    assert!(expanded_rt.find("mini-lower-panel").is_none());

    // Emptying source_input directly (e.g. Backspace) also collapses via poll_tick and cancels
    // any in-flight backend translation by advancing mini_submit_seq.
    expanded_rt.state.source_input = TextEdit::new("Re-open");
    expanded_rt.state.trigger_translate();
    let inflight_seq = expanded_rt.state.mini_submit_seq;
    assert!(expanded_rt.state.should_show_mini_lower_panel());
    expanded_rt.state.source_input = TextEdit::new("   ");
    assert!(expanded_rt.state.poll_tick(5.0));
    assert!(!expanded_rt.state.should_show_mini_lower_panel());
    assert!(expanded_rt.state.auto_translate_due_at.is_none());
    assert_eq!(
        expanded_rt.state.translation_phase,
        TranslationPhase::Cancelled
    );
    assert_ne!(
        expanded_rt.state.mini_submit_seq, inflight_seq,
        "clearing in-flight input via Backspace must bump mini_submit_seq to cancel stale events"
    );

    // 6. Compact startup placement preserves x, y, width, scale while using compact height.
    let saved = SavedWindowPlacement {
        x: 120,
        y: 80,
        width: 1200,
        height: 960,
        scale: 2.0,
        maximized: false,
    };
    let compact = windows::to_rune_compact_mini_placement(&saved);
    assert_eq!(compact.position, (120, 80));
    assert_eq!(compact.content_size.0, 1200);
    assert_eq!(compact.content_size.1, 400); // MINI_COMPACT_HEIGHT (200.0) * 2.0

    // 7. Programmatic resize protection uses Instant (not stale clock_now) so intermediate heights
    // never overwrite the user's persisted expanded height after idle periods.
    expanded_rt.state.mini_expanded_height_logical = 520.0;
    expanded_rt.state.source_input = TextEdit::new("Expand test");
    expanded_rt.state.mini_result_expanded = true;
    expanded_rt.state.mini_resize_ignore_until = Some(Instant::now() + Duration::from_millis(500));
    expanded_rt.state.clock_now = 9999.0; // simulate large clock_now jump after idle
    let mut tx = Tx::default();
    expanded_rt.state.record_window_placement(
        WindowSlot::Mini,
        SavedWindowPlacement {
            x: 100,
            y: 100,
            width: 600,
            height: 260, // intermediate animation frame height
            scale: 1.0,
            maximized: false,
        },
        &mut tx,
    );
    assert!(
        (expanded_rt.state.mini_expanded_height_logical - 520.0).abs() < 0.01,
        "programmatic resize must not overwrite saved expanded height"
    );
    assert_eq!(
        expanded_rt.state.saved_mini_placement.unwrap().height,
        520,
        "persisted placement must retain expanded height during programmatic resize"
    );
}

#[test]
fn app_and_tray_icon_assets_decode_and_register_cleanly() {
    assert!(slex_ui::icons::APP_ICON_LIGHT_PNG.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(slex_ui::icons::APP_ICON_DARK_PNG.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(slex_ui::icons::TRAY_ICON_PNG.starts_with(b"\x89PNG\r\n\x1a\n"));

    let tray_icon = slex_ui::shell::build_slex_tray_icon();
    assert_eq!(tray_icon.width, 22);
    assert_eq!(tray_icon.height, 22);
    assert!(tray_icon.template);
    assert_eq!(tray_icon.variants.len(), 4);

    let res = rune::set_app_icon_choice(rune::AppIcon::Pair {
        light: slex_ui::icons::APP_ICON_LIGHT_PNG.to_vec(),
        dark: slex_ui::icons::APP_ICON_DARK_PNG.to_vec(),
    });
    assert!(res.is_ok(), "set_app_icon_choice failed: {res:?}");
}

#[test]
fn quick_translator_and_ocr_selections_persist_across_restart() {
    let path = temp_config_path("quick-selections-persist");
    let cfg = AppConfig {
        translators: vec![
            slex_core::config::TranslatorConfig {
                id: "google".into(),
                name: "Google Translate".into(),
                enabled: true,
                kind: slex_core::config::TranslatorKind::Mock {
                    latency_ms: 1,
                    chunk_delay_ms: 1,
                    simulate_error: None,
                },
            },
            slex_core::config::TranslatorConfig {
                id: "llm_custom".into(),
                name: "LLM".into(),
                enabled: true,
                kind: slex_core::config::TranslatorKind::Mock {
                    latency_ms: 1,
                    chunk_delay_ms: 1,
                    simulate_error: None,
                },
            },
        ],
        ocr: slex_core::config::OcrConfig {
            engines: vec![
                slex_core::config::OcrEngineConfig {
                    id: "system_native".into(),
                    name: "Windows OCR".into(),
                    enabled: true,
                    kind: slex_core::config::OcrBackendConfig::Mock {
                        fixed_text: "sys".into(),
                    },
                },
                slex_core::config::OcrEngineConfig {
                    id: "vlm_ocr".into(),
                    name: "VLM OCR".into(),
                    enabled: true,
                    kind: slex_core::config::OcrBackendConfig::Mock {
                        fixed_text: "vlm".into(),
                    },
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = slex_platform::MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());

    // Change all 6 quick selections: translator, source/target lang, OCR engine, OCR lang, OCR mode
    st.select_provider_by_id("llm_custom");
    st.set_mini_source_lang(Language::En);
    st.set_mini_target_lang(Language::Ja);
    st.select_ocr_engine(1);
    st.select_ocr_lang_and_rerun(3); // 日语 ("ja")
    st.set_ocr_output_mode(state::OcrOutputMode::Translated);

    // Reload from disk into a fresh SlexAppState (simulating app restart)
    let mut reloaded =
        SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());
    assert_eq!(reloaded.active_provider_id.as_deref(), Some("llm_custom"));
    assert_eq!(reloaded.source_lang, Language::En);
    assert_eq!(reloaded.target_lang, Language::Ja);
    assert_eq!(reloaded.active_ocr_engine_idx, 1);
    assert_eq!(
        reloaded.active_ocr_engine().map(|e| e.id.as_str()),
        Some("vlm_ocr")
    );
    assert_eq!(reloaded.ocr_lang_idx, 3);
    assert_eq!(reloaded.current_ocr_language_hint().as_deref(), Some("ja"));
    assert_eq!(reloaded.ocr_mode, state::OcrOutputMode::Translated);

    // Swapping languages in Mini must also persist immediately
    reloaded.swap_languages();
    let after_swap = SlexAppState::from_config_and_platform(path, mock.into_services());
    assert_eq!(after_swap.source_lang, Language::Ja);
    assert_eq!(after_swap.target_lang, Language::En);
}

#[test]
fn ocr_translation_failure_preserves_original_and_supports_provider_switching() {
    let path = temp_config_path("ocr-translation-isolation");
    let cfg = AppConfig {
        translators: vec![
            slex_core::config::TranslatorConfig {
                id: "google".into(),
                name: "Google 翻译".into(),
                enabled: true,
                kind: slex_core::config::TranslatorKind::Mock {
                    latency_ms: 1,
                    chunk_delay_ms: 1,
                    simulate_error: None,
                },
            },
            slex_core::config::TranslatorConfig {
                id: "openai".into(),
                name: "OpenAI".into(),
                enabled: true,
                kind: slex_core::config::TranslatorKind::Mock {
                    latency_ms: 1,
                    chunk_delay_ms: 1,
                    simulate_error: None,
                },
            },
        ],
        ocr: slex_core::config::OcrConfig {
            default_mode: OcrMode::TranslateAndShow,
            output_view: slex_core::config::OcrOutputView::Original,
            engines: vec![slex_core::config::OcrEngineConfig {
                id: "vlm_ocr".into(),
                name: "VLM OCR".into(),
                enabled: true,
                kind: slex_core::config::OcrBackendConfig::Mock {
                    fixed_text: "Recognized OCR text".into(),
                },
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = slex_platform::MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.clone().into_services());
    st.active_provider_id = Some("google".into());
    st.ocr_submit_seq = 1;
    st.ocr_session.running = true;
    st.ocr_session.request_id = Some(RequestId(100));
    st.ocr_session.target_engine_id = Some("vlm_ocr".into());

    // 1. OCR succeeds and translation starts for both google and openai.
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(100),
        client_seq: 1,
        engine_id: "vlm_ocr".into(),
        text: "Recognized OCR text".into(),
        codes: vec![],
        latency_ms: 12,
        mode: OcrMode::TranslateAndShow,
        from_cache: false,
    }));
    assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
        request_id: RequestId(100),
        client_seq: 1,
        slot: OperationSlot::Ocr,
        raw_text: "Recognized OCR text".into(),
        cleaned_text: "Recognized OCR text".into(),
        source_lang: Language::Auto,
        target_lang: Language::ZhCn,
        trigger: TriggerSource::OcrCapture,
        providers: vec![
            ProviderDescriptor {
                id: "google".into(),
                name: "Google 翻译".into(),
                supports_streaming: false,
            },
            ProviderDescriptor {
                id: "openai".into(),
                name: "OpenAI".into(),
                supports_streaming: true,
            },
        ],
    }));

    // 2. Primary provider (google) fails with HTTP 500 while secondary (openai) succeeds.
    assert!(st.apply_backend_event(BackendEvent::ProviderFailed {
        request_id: RequestId(100),
        provider_id: "google".into(),
        attempt_id: AttemptId(1),
        error: "http status 500: server error".into(),
        retry_seq: None,
    }));
    assert!(st.apply_backend_event(BackendEvent::ProviderCompleted {
        request_id: RequestId(100),
        provider_id: "openai".into(),
        attempt_id: AttemptId(1),
        full_text: "OpenAI 译文结果".into(),
        latency_ms: 42,
        from_cache: false,
    }));
    assert!(st.apply_backend_event(BackendEvent::TranslationFinished {
        request_id: RequestId(100),
    }));

    // 3. Original view MUST remain intact, error-free, renderable, and copyable.
    assert!(
        st.ocr_session.error.is_none(),
        "translation failure must not populate OCR-level session error"
    );
    assert_eq!(st.ocr_mode, state::OcrOutputMode::Original);
    assert_eq!(st.current_ocr_display_error(), None);
    assert_eq!(st.current_ocr_display_text(), "Recognized OCR text");
    st.trigger_copy_ocr();
    assert_eq!(
        mock.read_text().unwrap().as_deref(),
        Some("Recognized OCR text")
    );

    // 4. Translated view shows google's error when google is selected, and blocks copying.
    st.set_ocr_output_mode(state::OcrOutputMode::Translated);
    assert!(
        st.current_ocr_display_error()
            .is_some_and(|e| e.contains("http status 500")),
        "failed provider must surface error in Translated view"
    );
    st.trigger_copy_ocr();
    assert!(!st.ocr_copied_feedback);

    // 5. Switching translation provider via the UI dropdown reveals OpenAI's cached translation.
    let env = rune::Env {
        scale: 1.0,
        system_dark: true,
    };
    let mut rt = Runtime::new(st, windows::view_ocr_window, windows::OCR_DEFAULT_SIZE, env);
    rt.frame(0.0);
    // In Translated mode with failed google, result view is replaced by the error box.
    assert!(rt.find("ocr-result-markdown").is_none());
    assert!(rt.find("ocr-result-text").is_none());

    tap_key(&mut rt, "ocr-provider-select");
    tap_key(&mut rt, "ocr-provider-select-opt-1");
    assert_eq!(
        rt.state.active_ocr_translation_provider_id().as_deref(),
        Some("openai")
    );
    assert_eq!(rt.state.current_ocr_display_error(), None);
    assert_eq!(rt.state.current_ocr_display_text(), "OpenAI 译文结果");
    assert!(
        rt.find("ocr-result-markdown").is_some(),
        "switching to healthy translation provider must render translated text"
    );

    rt.state.trigger_copy_ocr();
    assert_eq!(
        mock.read_text().unwrap().as_deref(),
        Some("OpenAI 译文结果")
    );

    // 6. Selected OCR translation provider sticks for subsequent OCR runs.
    rt.state.ocr_submit_seq = 2;
    rt.state.ocr_session.running = true;
    rt.state.ocr_session.request_id = Some(RequestId(101));
    rt.state.ocr_session.target_engine_id = Some("vlm_ocr".into());
    assert!(
        rt.state
            .apply_backend_event(BackendEvent::TranslationStarted {
                request_id: RequestId(101),
                client_seq: 2,
                slot: OperationSlot::Ocr,
                raw_text: "Next".into(),
                cleaned_text: "Next".into(),
                source_lang: Language::Auto,
                target_lang: Language::ZhCn,
                trigger: TriggerSource::OcrCapture,
                providers: vec![
                    ProviderDescriptor {
                        id: "google".into(),
                        name: "Google 翻译".into(),
                        supports_streaming: false,
                    },
                    ProviderDescriptor {
                        id: "openai".into(),
                        name: "OpenAI".into(),
                        supports_streaming: true,
                    },
                ],
            })
    );
    assert_eq!(
        rt.state.ocr_session.translation_provider_id.as_deref(),
        Some("openai"),
        "next OCR run must keep user's chosen OCR translation provider"
    );

    // 7. True OCR recognition failure still reports an error in both Original and Translated views.
    rt.state.ocr_submit_seq = 3;
    rt.state.ocr_session.running = true;
    rt.state.ocr_session.request_id = Some(RequestId(102));
    assert!(rt.state.apply_backend_event(BackendEvent::OcrFailed {
        request_id: RequestId(102),
        client_seq: 3,
        engine_id: "vlm_ocr".into(),
        codes: vec![],
        mode: OcrMode::TranslateAndShow,
        error: "VLM timeout".into(),
    }));
    rt.state.set_ocr_output_mode(state::OcrOutputMode::Original);
    assert_eq!(rt.state.current_ocr_display_error(), Some("VLM timeout"));
    rt.state
        .set_ocr_output_mode(state::OcrOutputMode::Translated);
    assert_eq!(rt.state.current_ocr_display_error(), Some("VLM timeout"));
}

#[test]
fn ocr_markdown_and_katex_render_toggle_and_copy_raw_source() {
    let path = temp_config_path("ocr-markdown-katex");
    let cfg = AppConfig::default();
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let st = SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());
    let env = Env::default();
    let mut rt = Runtime::new(st, windows::view_ocr_window, (840.0, 480.0), env);

    let md_katex = "## Euler's Identity\n\nInline $e^{i\\pi} + 1 = 0$ and block:\n\n$$\n\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n$$";
    rt.state.ocr_engines[0].recognized_text = md_katex.into();
    rt.state.ocr_mode = state::OcrOutputMode::Original;
    assert!(rt.state.ocr_render_markdown);

    rt.frame(0.0);
    assert!(
        rt.find("ocr-result-markdown").is_some(),
        "OCR panel should render Markdown + KaTeX by default"
    );
    assert!(rt.find("ocr-result-text").is_none());

    // Copying while in rendered mode copies the raw Markdown/LaTeX source verbatim.
    tap_key(&mut rt, "ocr-copy");
    assert!(rt.state.ocr_copied_feedback);
    assert_eq!(mock.read_text().unwrap().as_deref(), Some(md_katex));

    // Toggling to raw source view switches to plain text and persists to config.toml.
    tap_key(&mut rt, "ocr-render-toggle");
    assert!(!rt.state.ocr_render_markdown);
    rt.frame(0.1);
    assert!(rt.find("ocr-result-text").is_some());
    assert!(rt.find("ocr-result-markdown").is_none());

    let persisted = ConfigStore::load_or_default(&path).unwrap();
    assert!(!persisted.ocr.render_markdown);

    // Toggling back restores Markdown + KaTeX rendering.
    tap_key(&mut rt, "ocr-render-toggle");
    assert!(rt.state.ocr_render_markdown);
    rt.frame(0.2);
    assert!(rt.find("ocr-result-markdown").is_some());
}

#[test]
fn cache_ui_badges_and_settings_controls_work() {
    let path = temp_config_path("cache-ui-badges");
    let mut cfg = AppConfig::default();
    cfg.cache.ttl_hours = 48; // Custom non-preset TTL
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    assert_eq!(st.cache_ttl_display_label(), "48 小时（自定义）");
    st.cache_stats = Some(slex_core::CacheStats {
        translation_entries: 12,
        ocr_entries: 3,
        db_size_bytes: 2048,
    });
    assert!(st.cache_stats_summary().contains("翻译 12 条"));
    assert!(st.cache_stats_summary().contains("OCR 3 条"));

    // Simulate cached translation completion -> from_cache reflected in ProviderItem.
    st.mini_submit_seq = 1;
    st.source_input = rune::TextEdit::new("hello");
    st.translation_phase = state::TranslationPhase::Submitting;
    let first_pid = st.providers[0].id.clone();
    st.active_provider_id = Some(first_pid.clone());
    assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
        request_id: RequestId(1),
        client_seq: 1,
        slot: slex_core::OperationSlot::Translation,
        raw_text: "hello".into(),
        cleaned_text: "hello".into(),
        source_lang: slex_core::Language::En,
        target_lang: slex_core::Language::ZhCn,
        trigger: slex_core::TriggerSource::ManualInput,
        providers: vec![slex_core::ProviderDescriptor {
            id: first_pid.clone(),
            name: st.providers[0].name.clone(),
            supports_streaming: false,
        }],
    }));
    assert!(st.apply_backend_event(BackendEvent::ProviderCompleted {
        request_id: RequestId(1),
        provider_id: first_pid,
        attempt_id: AttemptId(1),
        full_text: "你好".into(),
        latency_ms: 0,
        from_cache: true,
    }));
    assert!(st.providers[0].from_cache);

    // Simulate cached OCR completion -> is_active_ocr_from_cache() is true and renders badge.
    st.ocr_submit_seq = 1;
    st.ocr_session.running = true;
    st.ocr_session.image_seq = 1;
    st.ocr_session.last_image = Some(slex_core::ImageData::new_rgba(2, 2, vec![1; 16]).unwrap());
    let ocr_id = st.ocr_engines[0].id.clone();
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(2),
        client_seq: 1,
        engine_id: ocr_id,
        text: "Cached OCR text".into(),
        codes: vec![],
        latency_ms: 1,
        mode: OcrMode::SilentCopyToClipboard,
        from_cache: true,
    }));
    assert!(st.is_active_ocr_from_cache());

    // Mini window renders refresh-bypass-cache button for cached translation.
    let mut mini_rt = Runtime::new(
        st,
        windows::view_mini_window,
        windows::MINI_DEFAULT_SIZE,
        Env::default(),
    );
    mini_rt.frame(0.0);
    assert!(mini_rt.find("mini-refresh-provider").is_some());

    // OCR window renders cache badge and rerun button.
    let mut ocr_rt = Runtime::new(
        mini_rt.state,
        windows::view_ocr_window,
        (840.0, 480.0),
        Env::default(),
    );
    ocr_rt.frame(0.0);
    assert!(ocr_rt.find("ocr-cache-badge").is_some());
    assert!(ocr_rt.find("ocr-rerun").is_some());

    // CacheCleared (seq=2) updates stats; stale CacheStatsUpdated (seq=1) MUST be ignored!
    assert!(
        ocr_rt
            .state
            .apply_backend_event(BackendEvent::CacheCleared {
                stats: slex_core::CacheStats::default(),
                seq: 2,
            })
    );
    assert!(!ocr_rt.state.cache_clearing);
    assert_eq!(
        ocr_rt.state.cache_stats,
        Some(slex_core::CacheStats::default())
    );
    assert!(
        !ocr_rt
            .state
            .apply_backend_event(BackendEvent::CacheStatsUpdated {
                stats: slex_core::CacheStats {
                    translation_entries: 99,
                    ocr_entries: 99,
                    db_size_bytes: 9999,
                },
                seq: 1,
            })
    );
    assert_eq!(
        ocr_rt.state.cache_stats,
        Some(slex_core::CacheStats::default())
    );

    // QueryStats error must NOT reset cache_clearing or overwrite unrelated settings_notice.
    ocr_rt.state.cache_clearing = true;
    ocr_rt.state.settings_notice = Some("existing save error".into());
    assert!(ocr_rt.state.apply_backend_event(BackendEvent::CacheError {
        op: slex_core::CacheOpKind::QueryStats,
        seq: 3,
        error: "db locked".into(),
    }));
    assert!(ocr_rt.state.cache_clearing);
    assert_eq!(
        ocr_rt.state.settings_notice.as_deref(),
        Some("existing save error")
    );
    assert_eq!(ocr_rt.state.cache_stats_error.as_deref(), Some("db locked"));
}

#[test]
fn webdav_end_to_end_real_backend_conflict_guard_and_no_upload_loop() {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use slex_core::config::{OcrBackendConfig, OcrEngineConfig};
    use slex_core::{ProxyMode, SavedWindowPlacement, ThemePreference, WebDavOpKind};

    #[derive(Default)]
    struct DavStore {
        files: HashMap<String, Vec<u8>>,
        put_count: AtomicUsize,
    }

    struct MockDavGuard {
        shutdown: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for MockDavGuard {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    let dav_store = Arc::new(Mutex::new(DavStore::default()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let server_store = Arc::clone(&dav_store);
    let shutdown = Arc::new(AtomicBool::new(false));
    let server_shutdown = Arc::clone(&shutdown);
    let server_handle = std::thread::spawn(move || {
        while !server_shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let store = Arc::clone(&server_store);
                    std::thread::spawn(move || {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let header_end;
                        loop {
                            let n = stream.read(&mut chunk).unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = pos + 4;
                                break;
                            }
                        }
                        let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = header_str.lines();
                        let req_line = lines.next().unwrap_or("");
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("/");
                        let mut content_len = 0usize;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        while buf.len() < header_end + content_len {
                            let n = stream.read(&mut chunk).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        let body = buf[header_end..header_end + content_len].to_vec();

                        let (status, resp_body) = {
                            let mut st = store.lock().unwrap();
                            match method {
                                "PROPFIND" => (
                                    "HTTP/1.1 207 Multi-Status",
                                    format!(
                                        "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"
                                    )
                                    .into_bytes(),
                                ),
                                "MKCOL" => ("HTTP/1.1 201 Created", Vec::new()),
                                "PUT" => {
                                    st.put_count.fetch_add(1, Ordering::SeqCst);
                                    st.files.insert(path.to_string(), body);
                                    ("HTTP/1.1 201 Created", Vec::new())
                                }
                                "GET" => st.files.get(path).map_or_else(
                                    || ("HTTP/1.1 404 Not Found", Vec::new()),
                                    |d| ("HTTP/1.1 200 OK", d.clone()),
                                ),
                                _ => ("HTTP/1.1 405 Method Not Allowed", Vec::new()),
                            }
                        };
                        let head = format!(
                            "{status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            resp_body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&resp_body);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let _server_guard = MockDavGuard {
        shutdown,
        handle: Some(server_handle),
    };
    let base_url = format!("http://{addr}/");

    let (mut st, _mock) = mock_platform_state("webdav-e2e-real-backend");
    st.proxy_mode_idx = 1; // Direct
    st.config.network.proxy_mode = ProxyMode::Direct;
    let local_placement = SavedWindowPlacement {
        x: 120,
        y: 80,
        width: 620,
        height: 440,
        scale: 1.5,
        maximized: false,
    };
    st.saved_mini_placement = Some(local_placement);
    st.config.ui.mini_window = Some(local_placement);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), None, None).unwrap());

    // 1. Dark theme + HiDPI settings window renders WebDAV controls and bottom logging group cleanly.
    let env = Env {
        system_dark: true,
        scale: 1.5,
    };
    let mut rt = Runtime::new(st, windows::view_settings_window, (820.0, 1400.0), env);
    rt.frame(0.0);
    assert!(rt.find("set-webdav-enabled").is_some());
    assert!(rt.find("set-webdav-url").is_none());
    tap_key(&mut rt, "set-webdav-enabled");
    assert!(rt.state.webdav_enabled);
    assert!(rt.find("set-webdav-url").is_some());
    assert!(rt.find("set-webdav-test").is_some());
    assert!(rt.find("set-webdav-pull").is_some());
    assert!(rt.find("set-webdav-push").is_some());
    assert!(rt.find("set-log-level").is_some());

    // 2. Save WebDAV settings only -> must NOT trigger auto-upload (0 PUTs).
    let mut st = rt.state;
    st.webdav_server_url_edit = TextEdit::new(&base_url);
    st.webdav_username_edit = TextEdit::new("alice");
    st.webdav_password_edit = TextEdit::new("app-secret");
    st.webdav_remote_path_edit = TextEdit::new("slex/config.toml");
    st.webdav_auto_upload = true;
    st.webdav_auto_pull = true;
    st.save_config();
    pump_until(&mut st, |s| s.config_save_state == ConfigSaveState::Saved);
    assert_eq!(
        dav_store.lock().unwrap().put_count.load(Ordering::SeqCst),
        0,
        "saving only [webdav] fields must NOT trigger any PUT"
    );

    // 3. Test real connection against mock WebDAV server.
    st.webdav_test_connection();
    assert!(st.webdav_busy);
    pump_until(&mut st, |s| !s.webdav_busy);
    assert!(!st.webdav_status_is_error);
    assert!(
        st.webdav_status_text
            .as_deref()
            .is_some_and(|m| m.contains("连接成功"))
    );

    // 4. Business config edit triggers real auto-upload (1 PUT).
    st.auto_copy_result = true;
    st.save_config();
    pump_until(&mut st, |s| {
        s.config_save_state == ConfigSaveState::Saved && !s.webdav_busy
    });
    assert_eq!(
        dav_store.lock().unwrap().put_count.load(Ordering::SeqCst),
        1
    );

    // 5. Quick preference change triggers real auto-upload (2nd PUT).
    st.set_mini_source_lang(Language::Ja);
    pump_until(&mut st, |s| !s.webdav_busy);
    assert_eq!(
        dav_store.lock().unwrap().put_count.load(Ordering::SeqCst),
        2
    );

    // 6. Seed remote with non-preset ocr.preferred_language="fr", active translator, and default OCR engine.
    let mut remote_cfg = AppConfig::default();
    remote_cfg.network.proxy_mode = ProxyMode::Direct;
    remote_cfg.ui.theme = ThemePreference::Dark;
    remote_cfg.ui.font_size = 16;
    remote_cfg.ui.auto_copy_result = false;
    remote_cfg.hotkeys.translate_input = "Alt+Q".into();
    remote_cfg.ocr.preferred_language = Some("fr".into());
    remote_cfg.translators.push(TranslatorConfig {
        id: "second_tr".into(),
        name: "Second Translator".into(),
        enabled: true,
        kind: TranslatorKind::Mock {
            latency_ms: 5,
            chunk_delay_ms: 0,
            simulate_error: None,
        },
    });
    remote_cfg.ui.active_translator_id = Some("second_tr".into());
    remote_cfg.ocr.engines.push(OcrEngineConfig {
        id: "second_ocr".into(),
        name: "Second OCR".into(),
        enabled: true,
        kind: OcrBackendConfig::Mock {
            fixed_text: "ok".into(),
        },
    });
    remote_cfg.ocr.default_engine_id = Some("second_ocr".into());
    let (remote_toml, _) = slex_core::webdav::serialize_sync_payload(&remote_cfg).unwrap();
    dav_store
        .lock()
        .unwrap()
        .files
        .insert("/slex/config.toml".into(), remote_toml.into_bytes());

    // Pull via real backend -> hydrates drafts, switches active translator & OCR engine,
    // preserves local window placement + [webdav] + non-preset ocr.preferred_language="fr",
    // and produces ZERO bounce-back PUTs even after driving full auto-save debounce ticks!
    st.poll_tick(10.0); // sync observed candidate before pulling
    let puts_before_pull = dav_store.lock().unwrap().put_count.load(Ordering::SeqCst);
    st.webdav_download_now();
    pump_until(&mut st, |s| !s.webdav_busy);
    assert!(
        !st.webdav_status_is_error,
        "status: {:?}",
        st.webdav_status_text
    );
    assert_eq!(st.config.ui.theme, ThemePreference::Dark);
    assert_eq!(st.config.ui.font_size, 16);
    assert_eq!(st.hk_input_edit.text, "Alt+Q");
    assert_eq!(st.active_provider_id.as_deref(), Some("second_tr"));
    assert_eq!(
        st.active_ocr_engine().map(|e| e.id.as_str()),
        Some("second_ocr")
    );
    assert_eq!(st.config.ocr.preferred_language.as_deref(), Some("fr"));
    assert_eq!(
        st.current_ocr_language_hint().as_deref(),
        Some("fr"),
        "non-preset preferred_language must also be used at OCR runtime"
    );
    assert_eq!(st.config.ui.mini_window, Some(local_placement));
    assert_eq!(st.config.webdav.password, "app-secret");

    // Drive full auto-save debounce window AND wait briefly to verify zero async bounce-back PUTs!
    st.poll_tick(11.0);
    st.poll_tick(12.5);
    assert!(st.auto_save_due_at.is_none());
    assert!(st.pending_config_op.is_none());
    assert!(!st.webdav_busy);
    std::thread::sleep(std::time::Duration::from_millis(80));
    st.poll_tick(13.0);
    assert_eq!(
        dav_store.lock().unwrap().put_count.load(Ordering::SeqCst),
        puts_before_pull,
        "pulling remote config (even with non-preset preferred_language) must cause 0 bounce-back PUTs"
    );

    // 7. Conflict guard (Downloading phase): local edit during in-flight pull aborts applying remote config.
    let req_id = 999;
    let target = slex_core::webdav::WebDavTargetIdentity::from_config(&st.config.webdav);
    let snap = state::WebDavPullSnapshot {
        base_committed_hash: slex_core::webdav::syncable_config_hash(&st.config).ok(),
        base_candidate_hash: slex_core::webdav::syncable_config_hash(&st.config).ok(),
        base_draft_revision: st.draft_revision,
    };
    st.webdav_busy = true;
    st.webdav_busy_kind = Some(state::WebDavBusyKind::Downloading);
    st.active_webdav_request = Some(state::ActiveWebDavRequest {
        request_id: req_id,
        kind: state::WebDavBusyKind::Downloading,
        target: target.clone(),
        is_auto: true,
        pull_snapshot: Some(snap),
    });

    // While active request 999 is in flight, zero and mismatched request_ids MUST be ignored!
    assert!(!st.apply_backend_event(BackendEvent::WebDavOpFailed {
        op: WebDavOpKind::Download,
        request_id: 0,
        is_auto: false,
        error: "zero id".into(),
    }));
    assert!(!st.apply_backend_event(BackendEvent::WebDavOpFailed {
        op: WebDavOpKind::Download,
        request_id: 12345,
        is_auto: false,
        error: "stale id".into(),
    }));
    assert!(st.webdav_busy);

    // User edits draft while pull is in flight -> download completion aborts cleanly
    st.hk_input_edit = TextEdit::new("Alt+Z");
    st.poll_tick(15.0);
    let (other_toml, other_hash) =
        slex_core::webdav::serialize_sync_payload(&AppConfig::default()).unwrap();
    assert!(
        st.apply_backend_event(BackendEvent::WebDavDownloadSucceeded {
            request_id: req_id,
            is_startup: true,
            remote_toml: other_toml,
            synced_hash: other_hash,
        })
    );
    assert!(st.webdav_status_is_error);
    assert_eq!(
        st.hk_input_edit.text, "Alt+Z",
        "local edit made during download must NEVER be clobbered"
    );

    // 8. Conflict guard (Applying phase) + quick-preference persistence across rollback (P1-1, P2-10):
    st.hk_input_edit = TextEdit::new("Alt+Q"); // revert draft to committed
    st.poll_tick(15.5);
    let apply_tx_id = 777;
    let target_fp = (
        st.config.webdav.enabled,
        target.clone(),
        st.config.webdav.password.clone(),
    );
    let apply_snap = state::WebDavPullSnapshot {
        base_committed_hash: slex_core::webdav::syncable_config_hash(&st.config).ok(),
        base_candidate_hash: slex_core::webdav::syncable_config_hash(&st.config).ok(),
        base_draft_revision: st.draft_revision,
    };
    st.pending_config_op = Some(state::PendingConfigOp::WebDavPull {
        tx_id: apply_tx_id,
        candidate: Box::new(AppConfig::default()),
        synced_hash: "h".into(),
        target: target.clone(),
        target_fp,
        is_startup: false,
        pull_snapshot: Some(apply_snap),
    });
    st.config_save_state = ConfigSaveState::Applying;
    st.webdav_busy = true;
    st.webdav_busy_kind = Some(state::WebDavBusyKind::Applying);
    // Quick preference edit during Applying must trigger conflict rollback AND persist to disk!
    st.set_mini_source_lang(Language::Fr);
    assert!(st.apply_backend_event(BackendEvent::ConfigUpdated { tx_id: apply_tx_id }));
    assert!(matches!(
        st.pending_config_op,
        Some(state::PendingConfigOp::Rollback {
            webdav_pull_target_fp: Some(_),
            ..
        })
    ));
    pump_until(&mut st, |s| s.pending_config_op.is_none() && !s.webdav_busy);
    let disk_after_rollback = ConfigStore::load_or_default(&st.config_path).unwrap();
    assert_eq!(
        disk_after_rollback.ui.mini_source_lang,
        Some(Language::Fr),
        "quick preference made during Applying rollback must persist to disk"
    );
    assert!(
        st.is_webdav_conflicted(),
        "pull conflict must pause auto-upload until user explicitly resolves"
    );

    // Explicitly resolve the conflict via manual upload so auto-upload resumes for step 9.
    st.webdav_upload_now();
    pump_until(&mut st, |s| !s.webdav_busy);
    assert!(!st.is_webdav_conflicted());

    // 9. True A -> B (uploading) -> A coalescing test (P2-9):
    // Start at A (synced with server), simulate B uploading, commit A back while B is in flight,
    // finish B -> verify drain_pending_auto_upload actually PUTs A to the mock server!
    st.auto_copy_result = false;
    st.save_config();
    pump_until(&mut st, |s| {
        s.config_save_state == ConfigSaveState::Saved && !s.webdav_busy
    });
    let hash_a = slex_core::webdav::syncable_config_hash(&st.config).unwrap();
    let mut cfg_b = st.config.clone();
    cfg_b.ui.auto_copy_result = true;
    let hash_b = slex_core::webdav::syncable_config_hash(&cfg_b).unwrap();
    st.last_synced_state = Some((target.clone(), hash_a.clone()));
    // Commit B locally while simulating B's upload is still in flight
    st.config = cfg_b;
    st.webdav_busy = true;
    st.webdav_busy_kind = Some(state::WebDavBusyKind::Uploading);
    st.active_webdav_request = Some(state::ActiveWebDavRequest {
        request_id: 888,
        kind: state::WebDavBusyKind::Uploading,
        target: target.clone(),
        is_auto: true,
        pull_snapshot: None,
    });
    // Now user reverts back to A (whose hash == last_synced_state hash_a!) while B is uploading
    st.auto_copy_result = false;
    st.save_config();
    pump_until(&mut st, |s| s.config_save_state == ConfigSaveState::Saved);
    assert!(
        st.pending_auto_upload_config.is_some(),
        "reverting to A while B is uploading must queue A even though last_synced_state == hash_a"
    );
    let puts_before_b_finish = dav_store.lock().unwrap().put_count.load(Ordering::SeqCst);
    // B finishes uploading -> drain_pending_auto_upload must immediately upload A!
    assert!(st.apply_backend_event(BackendEvent::WebDavUploadSucceeded {
        request_id: 888,
        is_auto: true,
        synced_hash: hash_b,
        bytes: 128,
    }));
    pump_until(&mut st, |s| !s.webdav_busy);
    assert_eq!(
        dav_store.lock().unwrap().put_count.load(Ordering::SeqCst),
        puts_before_b_finish + 1,
        "A must be uploaded to server after B finishes"
    );
    let remote_final = String::from_utf8(
        dav_store
            .lock()
            .unwrap()
            .files
            .get("/slex/config.toml")
            .unwrap()
            .clone(),
    )
    .unwrap();
    assert_eq!(
        slex_core::webdav::syncable_config_hash(
            &slex_core::webdav::validate_remote_toml(&remote_final).unwrap()
        )
        .unwrap(),
        hash_a,
        "remote server must end up holding A, not B"
    );

    // 9b. Upload failure clears last_synced_state so A -> B(timeout/fail) -> A still uploads A (P1-4).
    st.last_synced_state = Some((target.clone(), hash_a));
    st.webdav_busy = true;
    st.webdav_busy_kind = Some(state::WebDavBusyKind::Uploading);
    st.active_webdav_request = Some(state::ActiveWebDavRequest {
        request_id: 887,
        kind: state::WebDavBusyKind::Uploading,
        target: target.clone(),
        is_auto: true,
        pull_snapshot: None,
    });
    st.pending_auto_upload_config = Some(st.config.clone());
    let puts_before_fail = dav_store.lock().unwrap().put_count.load(Ordering::SeqCst);
    assert!(st.apply_backend_event(BackendEvent::WebDavOpFailed {
        op: WebDavOpKind::Upload,
        request_id: 887,
        is_auto: true,
        error: "timeout".into(),
    }));
    pump_until(&mut st, |s| !s.webdav_busy);
    assert_eq!(
        dav_store.lock().unwrap().put_count.load(Ordering::SeqCst),
        puts_before_fail + 1,
        "failed/timed-out upload must invalidate last_synced_state so queued A still uploads"
    );

    // 9c. Quick preference made during PendingConfigOp::Save survives Save completion (P1-2).
    st.auto_copy_result = true;
    st.save_config();
    assert!(matches!(
        st.pending_config_op,
        Some(state::PendingConfigOp::Save { .. })
    ));
    st.set_mini_source_lang(Language::En);
    pump_until(&mut st, |s| {
        s.config_save_state == ConfigSaveState::Saved && !s.webdav_busy
    });
    let disk_after_save = ConfigStore::load_or_default(&st.config_path).unwrap();
    assert_eq!(
        disk_after_save.ui.mini_source_lang,
        Some(Language::En),
        "quick preference made during normal Save must not be overwritten by old Save snapshot"
    );

    // 10. Toggling auto_upload off drops queued upload, and changing URL cancels active request.
    st.webdav_busy = true;
    st.webdav_busy_kind = Some(state::WebDavBusyKind::Testing);
    st.active_webdav_request = Some(state::ActiveWebDavRequest {
        request_id: 889,
        kind: state::WebDavBusyKind::Testing,
        target,
        is_auto: false,
        pull_snapshot: None,
    });
    st.pending_auto_upload_config = Some(st.config.clone());
    st.webdav_auto_upload = false;
    st.poll_tick(16.0);
    assert!(st.pending_auto_upload_config.is_none());

    assert!(st.webdav_busy);
    st.webdav_server_url_edit = TextEdit::new("http://127.0.0.1:1/other/");
    st.poll_tick(17.0);
    assert!(st.webdav_status_text.is_none());
    assert!(!st.webdav_busy);
    assert!(st.active_webdav_request.is_none());
    assert!(st.last_synced_state.is_none());
}

#[test]
fn custom_openai_and_vlm_validation_toggle_flush_and_webdav_consistency() {
    let path = temp_config_path("custom-openai-vlm-edge-cases");
    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.into_services());

    // 1. Add custom OpenAI translator: initially disabled & empty; enabling with empty/partial/whitespace fails.
    st.add_translator_from_preset(state::TranslatorPreset::OpenAiCustom);
    let tr_id = st.draft_translators.last().unwrap().id.clone();
    assert!(!st.draft_translators.last().unwrap().enabled);

    for (url, model) in [
        ("", ""),
        ("", "gpt-4o-mini"),
        ("https://api.openai.com/v1", ""),
        ("   ", "   "),
    ] {
        *st.draft_edit_field_mut(&tr_id, state::DraftField::EndpointOrUrl) = TextEdit::new(url);
        *st.draft_edit_field_mut(&tr_id, state::DraftField::Model) = TextEdit::new(model);
        st.editing_translator_id = None;
        st.toggle_provider_enabled(&tr_id);
        let d = st
            .draft_translators
            .iter()
            .find(|item| item.id == tr_id)
            .unwrap();
        assert!(
            !d.enabled,
            "must not enable OpenAI with url={url:?}, model={model:?}"
        );
        assert_eq!(st.editing_translator_id.as_deref(), Some(tr_id.as_str()));
        assert!(
            st.settings_notice
                .as_deref()
                .is_some_and(|n| n.contains("Base URL")),
            "expected guidance notice, got {:?}",
            st.settings_notice
        );
    }

    // 2. Add custom VLM OCR: initially disabled & empty; enabling with empty/partial/whitespace fails.
    st.add_ocr_from_preset(state::OcrPreset::CustomVlm);
    let ocr_id = st.draft_ocr_engines.last().unwrap().id.clone();
    assert!(!st.draft_ocr_engines.last().unwrap().enabled);

    for (url, model) in [
        ("", ""),
        ("", "gpt-4o-mini"),
        ("https://api.openai.com/v1", ""),
        ("   ", "\t "),
    ] {
        *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::BaseUrl) = TextEdit::new(url);
        *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::Model) = TextEdit::new(model);
        st.editing_ocr_engine_id = None;
        st.toggle_ocr_engine_enabled(&ocr_id);
        let d = st
            .draft_ocr_engines
            .iter()
            .find(|item| item.id == ocr_id)
            .unwrap();
        assert!(
            !d.enabled,
            "must not enable VLM with url={url:?}, model={model:?}"
        );
        assert_eq!(st.editing_ocr_engine_id.as_deref(), Some(ocr_id.as_str()));
        assert!(
            st.settings_notice
                .as_deref()
                .is_some_and(|n| n.contains("Base URL")),
            "expected guidance notice, got {:?}",
            st.settings_notice
        );
    }

    // 3. Disabled empty custom sources auto-save cleanly, preserve enable-prereq guidance notice,
    //    and pass WebDAV sync payload roundtrip.
    *st.draft_edit_field_mut(&tr_id, state::DraftField::EndpointOrUrl) = TextEdit::new("");
    *st.draft_edit_field_mut(&tr_id, state::DraftField::Model) = TextEdit::new("");
    *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::BaseUrl) = TextEdit::new("");
    *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::Model) = TextEdit::new("");
    st.toggle_provider_enabled(&tr_id);
    assert!(st.poll_tick(1.0));
    assert!(st.poll_tick(2.0));
    assert_eq!(st.config_save_state, ConfigSaveState::Saved);
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("Base URL")),
        "auto-save must not prematurely clear enable-prereq notice, got {:?}",
        st.settings_notice
    );

    let (payload_toml, _hash) = slex_core::webdav::serialize_sync_payload(&st.config).unwrap();
    let merged = slex_core::webdav::parse_and_merge_pulled_toml(&st.config, &payload_toml).unwrap();
    assert!(merged.validate().is_ok());

    // 4. Filling required fields allows enabling both custom translator and VLM OCR and saving.
    *st.draft_edit_field_mut(&tr_id, state::DraftField::EndpointOrUrl) =
        TextEdit::new("https://custom.example.com/v1");
    *st.draft_edit_field_mut(&tr_id, state::DraftField::Model) = TextEdit::new("my-translator");
    st.toggle_provider_enabled(&tr_id);
    assert!(
        st.draft_translators
            .iter()
            .find(|d| d.id == tr_id)
            .unwrap()
            .enabled
    );

    *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::BaseUrl) =
        TextEdit::new("https://custom.example.com/v1");
    *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::Model) = TextEdit::new("my-vlm");
    st.toggle_ocr_engine_enabled(&ocr_id);
    assert!(
        st.draft_ocr_engines
            .iter()
            .find(|d| d.id == ocr_id)
            .unwrap()
            .enabled
    );

    st.save_config();
    assert_eq!(st.config_save_state, ConfigSaveState::Saved);

    // 5. Clearing required fields on an already-enabled VLM/OpenAI source must NOT write invalid
    //    config to disk on normal save OR on flush_pending_auto_save_on_quit().
    *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::Model) = TextEdit::new("   ");
    assert!(st.poll_tick(3.0)); // schedules auto-save debounce
    st.flush_pending_auto_save_on_quit();
    let disk_cfg = ConfigStore::load_or_default(&path).unwrap();
    assert!(
        disk_cfg.validate().is_ok(),
        "flush on quit must never persist invalid enabled VLM config"
    );
    let disk_vlm = disk_cfg
        .ocr
        .engines
        .iter()
        .find(|e| e.id == ocr_id)
        .unwrap();
    match &disk_vlm.kind {
        slex_core::config::OcrBackendConfig::VlmOpenAi { model, .. } => {
            assert_eq!(model, "my-vlm");
        }
        other => panic!("expected VlmOpenAi on disk, got {other:?}"),
    }

    st.save_config();
    assert_eq!(st.config_save_state, ConfigSaveState::Failed);

    // Restore VLM model, then test clearing required field on an already-enabled OpenAI translator.
    *st.ocr_draft_edit_field_mut(&ocr_id, state::OcrDraftField::Model) = TextEdit::new("my-vlm");
    *st.draft_edit_field_mut(&tr_id, state::DraftField::EndpointOrUrl) = TextEdit::new("   ");
    assert!(st.poll_tick(4.0)); // schedules auto-save debounce
    st.flush_pending_auto_save_on_quit();
    let disk_cfg_tr = ConfigStore::load_or_default(&path).unwrap();
    assert!(
        disk_cfg_tr.validate().is_ok(),
        "flush on quit must never persist invalid enabled OpenAI translator config"
    );
    let disk_tr = disk_cfg_tr
        .translators
        .iter()
        .find(|t| t.id == tr_id)
        .unwrap();
    match &disk_tr.kind {
        slex_core::config::TranslatorKind::OpenAi { base_url, .. } => {
            assert_eq!(base_url, "https://custom.example.com/v1");
        }
        other => panic!("expected OpenAi translator on disk, got {other:?}"),
    }

    st.save_config();
    assert_eq!(st.config_save_state, ConfigSaveState::Failed);

    // 6. Deleting a draft source clears any lingering enable-prereq guidance notice.
    st.add_translator_from_preset(state::TranslatorPreset::OpenAiCustom);
    let tmp_tr = st.draft_translators.last().unwrap().id.clone();
    st.toggle_provider_enabled(&tmp_tr);
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("Base URL"))
    );
    st.delete_draft_provider(&tmp_tr);
    assert!(st.settings_notice.is_none());

    st.add_ocr_from_preset(state::OcrPreset::CustomVlm);
    let tmp_ocr = st.draft_ocr_engines.last().unwrap().id.clone();
    st.toggle_ocr_engine_enabled(&tmp_ocr);
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("Base URL"))
    );
    st.delete_draft_ocr_engine(&tmp_ocr);
    assert!(st.settings_notice.is_none());
}

#[test]
fn launch_at_login_toggles_immediately_handles_errors_and_refreshes_os_state() {
    let (mut st, mock) = mock_platform_state("launch-at-login");
    assert!(st.launch_at_login_supported);
    assert!(!st.launch_at_login);
    assert!(!mock.autostart_enabled());

    // 1. Toggling on writes immediately to OS platform without scheduling config.toml auto-save.
    st.toggle_launch_at_login();
    assert!(st.launch_at_login);
    assert!(mock.autostart_enabled());
    assert!(st.settings_notice.is_none());
    assert!(st.auto_save_due_at.is_none());

    // 2. External OS change (e.g. Task Manager disable) is picked up by refresh_launch_at_login.
    mock.set_autostart_enabled(false);
    st.refresh_launch_at_login();
    assert!(!st.launch_at_login);

    // 3. Failing set_enabled keeps OS state, rolls back UI state, and shows notice.
    mock.set_autostart_error(Some("access denied".into()));
    st.toggle_launch_at_login();
    assert!(!st.launch_at_login);
    assert!(!mock.autostart_enabled());
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("设置开机自启失败") && n.contains("access denied")),
        "unexpected notice: {:?}",
        st.settings_notice
    );

    // 4. Subsequent success clears the previous auto-start error notice.
    mock.set_autostart_error(None);
    st.toggle_launch_at_login();
    assert!(st.launch_at_login);
    assert!(mock.autostart_enabled());
    assert!(st.settings_notice.is_none());

    // 5. Toggling off disables auto-start cleanly.
    st.toggle_launch_at_login();
    assert!(!st.launch_at_login);
    assert!(!mock.autostart_enabled());

    // 6. Write returning Ok(()) without changing effective OS state (e.g. StartupApproved lock)
    // is caught by post-write verification and reported to the user.
    mock.set_autostart_stale_after_write(true);
    st.toggle_launch_at_login();
    assert!(!st.launch_at_login);
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("未生效")),
        "expected mismatch notice, got {:?}",
        st.settings_notice
    );
    mock.set_autostart_stale_after_write(false);

    // 7. Write succeeds, post-write verification query fails, then later refresh recovers and
    // clears the stale verification notice without touching unrelated settings notices.
    mock.set_autostart_query_error_once(Some("verify glitch".into()));
    st.toggle_launch_at_login();
    assert!(mock.autostart_enabled());
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("状态复核失败") && n.contains("verify glitch")),
        "expected post-write verification failure notice, got {:?}",
        st.settings_notice
    );
    st.refresh_launch_at_login();
    assert!(st.launch_at_login);
    assert!(st.settings_notice.is_none());

    // Refresh must never clear an unrelated settings notice.
    st.settings_notice = Some("unrelated config error".into());
    st.refresh_launch_at_login();
    assert_eq!(
        st.settings_notice.as_deref(),
        Some("unrelated config error")
    );
    st.settings_notice = None;

    // 8. Refresh query failure surfaces a visible error and clears when query recovers.
    mock.set_autostart_query_error(Some("registry locked".into()));
    st.refresh_launch_at_login();
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("读取开机自启状态失败") && n.contains("registry locked"))
    );
    mock.set_autostart_query_error(None);
    mock.set_autostart_enabled(false);
    st.refresh_launch_at_login();
    assert!(!st.launch_at_login);
    assert!(st.settings_notice.is_none());

    // 9. Initialization stays non-blocking; refresh surfaces query failure, and demo fixture resets deterministically.
    let failing_mock = MockPlatform::new();
    failing_mock.set_autostart_query_error(Some("init read error".into()));
    let mut init_st = SlexAppState::from_config_and_platform(
        temp_config_path("launch-at-login-init-err"),
        failing_mock.into_services(),
    );
    assert!(!init_st.launch_at_login);
    assert!(init_st.settings_notice.is_none());
    init_st.refresh_launch_at_login();
    assert!(!init_st.launch_at_login);
    assert!(
        init_st
            .settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("读取开机自启状态失败") && n.contains("init read error"))
    );
    init_st.launch_at_login = true;
    init_st.load_stitch_demo_fixture();
    assert!(!init_st.launch_at_login);
    assert!(init_st.launch_at_login_supported);
    assert!(init_st.settings_notice.is_none());
}

#[test]
fn launch_at_login_unsupported_platform_degrades_gracefully() {
    let path = temp_config_path("launch-at-login-stub");
    let stub_platform: PlatformServices = slex_platform::stub::stub_services();
    let mut st = SlexAppState::from_config_and_platform(path, stub_platform);

    assert!(!st.launch_at_login_supported);
    assert!(!st.launch_at_login);

    st.toggle_launch_at_login();
    assert!(!st.launch_at_login);
    assert!(
        st.settings_notice
            .as_deref()
            .is_some_and(|n| n.contains("暂不支持开机自启"))
    );

    // Demo scene still allows toggling the preview switch cleanly without touching OS.
    st.is_demo_scene = true;
    st.toggle_launch_at_login();
    assert!(st.launch_at_login);
}

#[test]
fn custom_llm_prompts_settings_crud_and_click_again_dropdown_switching() {
    use slex_core::config::{
        OcrBackendConfig, OcrEngineConfig, OcrPromptPreset, TranslationPromptPreset,
    };

    let path = temp_config_path("custom-llm-prompts");
    let mut cfg = AppConfig {
        translators: vec![
            TranslatorConfig {
                id: "google".into(),
                name: "Google".into(),
                enabled: true,
                kind: TranslatorKind::Google {
                    endpoint: "https://translate.googleapis.com/translate_a/single".into(),
                },
            },
            TranslatorConfig {
                id: "openai_llm".into(),
                name: "OpenAI".into(),
                enabled: true,
                kind: TranslatorKind::OpenAi {
                    base_url: "https://api.openai.com/v1".into(),
                    api_key: "sk-test".into(),
                    model: "gpt-4o-mini".into(),
                    system_prompt: "default sys".into(),
                    user_prompt_template: "{text}".into(),
                    active_prompt_id: None,
                    temperature: 0.2,
                    stream: true,
                },
            },
        ],
        ..AppConfig::default()
    };
    cfg.ocr.engines = vec![
        OcrEngineConfig {
            id: "system_native".into(),
            name: "Native OCR".into(),
            enabled: true,
            kind: OcrBackendConfig::SystemNative {
                language_hint: None,
            },
        },
        OcrEngineConfig {
            id: "vlm_llm".into(),
            name: "VLM".into(),
            enabled: true,
            kind: OcrBackendConfig::VlmOpenAi {
                base_url: "https://api.openai.com/v1".into(),
                api_key: "sk-test".into(),
                model: "gpt-4o-mini".into(),
                prompt: "default ocr".into(),
                active_prompt_id: None,
            },
        },
    ];
    cfg.prompts.translation.push(TranslationPromptPreset {
        id: "academic".into(),
        name: "学术风格".into(),
        system_prompt: "Academic translator".into(),
        user_prompt_template: "Translate: {text}".into(),
    });
    cfg.prompts.ocr.push(OcrPromptPreset {
        id: "latex_only".into(),
        name: "仅公式".into(),
        prompt: "Extract LaTeX only".into(),
    });
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.into_services());
    st.source_input = TextEdit::new("Hello world");
    st.mini_result_expanded = true;

    // 1. Render Translator Mini: clicking non-active LLM selects it without opening prompt dropdown;
    //    clicking it AGAIN while active opens the prompt dropdown and selecting a preset persists it.
    let env = Env::new(false, 1.0);
    let mut rt = Runtime::new(st, windows::view_mini_window, (640.0, 420.0), env);
    rt.frame(1.0 / 60.0);

    // Initially Google is active; clicking Google again must NOT open a prompt dropdown.
    assert_eq!(rt.state.active_provider_id.as_deref(), Some("google"));
    tap_key(&mut rt, "mini-source-tab-google");
    assert!(rt.state.mini_prompt_dropdown_provider_id.is_none());
    assert!(rt.find("mini-prompt-picker-menu").is_none());

    // First click on OpenAI switches active provider, does NOT open dropdown yet.
    tap_key(&mut rt, "mini-source-tab-openai_llm");
    assert_eq!(rt.state.active_provider_id.as_deref(), Some("openai_llm"));
    assert!(rt.state.mini_prompt_dropdown_provider_id.is_none());
    assert!(rt.find("mini-prompt-picker-menu").is_none());

    // Second click on active OpenAI opens the prompt picker popover!
    tap_key(&mut rt, "mini-source-tab-openai_llm");
    assert_eq!(
        rt.state.mini_prompt_dropdown_provider_id.as_deref(),
        Some("openai_llm")
    );
    assert!(rt.find("mini-prompt-picker-menu").is_some());

    // Selecting "学术风格" closes dropdown, updates active_prompt_id, and saves to disk.
    tap_key(&mut rt, "mini-prompt-picker-opt-preset-academic");
    assert!(rt.state.mini_prompt_dropdown_provider_id.is_none());
    assert_eq!(
        rt.state
            .providers
            .iter()
            .find(|p| p.id == "openai_llm")
            .unwrap()
            .active_prompt_id
            .as_deref(),
        Some("academic")
    );
    let reloaded = ConfigStore::load_or_default(&path).unwrap();
    match &reloaded.translators[1].kind {
        TranslatorKind::OpenAi {
            active_prompt_id, ..
        } => assert_eq!(active_prompt_id.as_deref(), Some("academic")),
        other => panic!("expected OpenAi, got {other:?}"),
    }

    // 2. Render OCR Panel: clicking active VLM engine again opens OCR prompt dropdown and persists choice.
    let ocr_st =
        SlexAppState::from_config_and_platform(path.clone(), MockPlatform::new().into_services());
    let mut ocr_rt = Runtime::new(
        ocr_st,
        windows::view_ocr_window,
        (840.0, 520.0),
        Env::new(false, 1.0),
    );
    ocr_rt.frame(1.0 / 60.0);

    // First click on VLM switches active OCR engine without opening dropdown.
    tap_key(&mut ocr_rt, "ocr-engine-tab-vlm_llm");
    assert_eq!(ocr_rt.state.active_ocr_engine_idx, 1);
    assert!(ocr_rt.state.ocr_prompt_dropdown_engine_id.is_none());

    // Second click on active VLM opens OCR prompt dropdown!
    tap_key(&mut ocr_rt, "ocr-engine-tab-vlm_llm");
    assert_eq!(
        ocr_rt.state.ocr_prompt_dropdown_engine_id.as_deref(),
        Some("vlm_llm")
    );
    assert!(ocr_rt.find("ocr-prompt-picker-menu").is_some());

    // Selecting "仅公式" updates engine active_prompt_id and persists to disk.
    tap_key(&mut ocr_rt, "ocr-prompt-picker-opt-preset-latex_only");
    assert!(ocr_rt.state.ocr_prompt_dropdown_engine_id.is_none());
    assert_eq!(
        ocr_rt.state.ocr_engines[1].active_prompt_id.as_deref(),
        Some("latex_only")
    );
    let reloaded_ocr = ConfigStore::load_or_default(&path).unwrap();
    match &reloaded_ocr.ocr.engines[1].kind {
        OcrBackendConfig::VlmOpenAi {
            active_prompt_id, ..
        } => assert_eq!(active_prompt_id.as_deref(), Some("latex_only")),
        other => panic!("expected VlmOpenAi, got {other:?}"),
    }

    // 3. Settings CRUD: adding, deleting an in-use preset resets provider's active_prompt_id to None.
    let mut set_st =
        SlexAppState::from_config_and_platform(path.clone(), MockPlatform::new().into_services());
    set_st.add_translation_prompt_preset();
    assert_eq!(set_st.draft_translation_prompts.len(), 2);
    set_st.delete_translation_prompt_preset("academic");
    assert_eq!(set_st.draft_translation_prompts.len(), 1);
    set_st.save_config();
    let after_del = ConfigStore::load_or_default(&path).unwrap();
    match &after_del.translators[1].kind {
        TranslatorKind::OpenAi {
            active_prompt_id, ..
        } => assert_eq!(*active_prompt_id, None),
        other => panic!("expected OpenAi, got {other:?}"),
    }

    set_st.add_ocr_prompt_preset();
    assert_eq!(set_st.draft_ocr_prompts.len(), 2);
    set_st.delete_ocr_prompt_preset("latex_only");
    assert_eq!(set_st.draft_ocr_prompts.len(), 1);
    set_st.save_config();
    let after_ocr_del = ConfigStore::load_or_default(&path).unwrap();
    match &after_ocr_del.ocr.engines[1].kind {
        OcrBackendConfig::VlmOpenAi {
            active_prompt_id, ..
        } => assert_eq!(*active_prompt_id, None),
        other => panic!("expected VlmOpenAi, got {other:?}"),
    }
}

#[test]
fn prompt_switch_real_backend_coalescing_isolation_and_edge_cases() {
    use slex_core::config::{
        OcrBackendConfig, OcrEngineConfig, OcrPromptPreset, TranslationPromptPreset,
    };

    let path = temp_config_path("prompt-real-backend");
    let mut cfg = AppConfig {
        translators: vec![
            TranslatorConfig {
                id: "mock_keep".into(),
                name: "Mock Keep".into(),
                enabled: true,
                kind: TranslatorKind::Mock {
                    latency_ms: 5,
                    chunk_delay_ms: 0,
                    simulate_error: None,
                },
            },
            TranslatorConfig {
                id: "openai_llm".into(),
                name: "OpenAI".into(),
                enabled: true,
                kind: TranslatorKind::OpenAi {
                    base_url: "https://api.openai.com/v1".into(),
                    api_key: "sk-test".into(),
                    model: "gpt-4o-mini".into(),
                    system_prompt: "default sys".into(),
                    user_prompt_template: "Translate: {text}".into(),
                    active_prompt_id: None,
                    temperature: 0.2,
                    stream: true,
                },
            },
        ],
        ..AppConfig::default()
    };
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "vlm_llm".into(),
        name: "VLM".into(),
        enabled: true,
        kind: OcrBackendConfig::VlmOpenAi {
            base_url: "https://api.openai.com/v1".into(),
            api_key: "sk-test".into(),
            model: "gpt-4o-mini".into(),
            prompt: "default ocr".into(),
            active_prompt_id: None,
        },
    }];
    cfg.prompts.translation.push(TranslationPromptPreset {
        id: "default".into(),
        name: "自定义同名ID".into(),
        system_prompt: "Custom default ID".into(),
        user_prompt_template: "T1: {text}".into(),
    });
    cfg.prompts.translation.push(TranslationPromptPreset {
        id: "p_b".into(),
        name: "风格 B".into(),
        system_prompt: "Style B".into(),
        user_prompt_template: "B: {text}".into(),
    });
    cfg.prompts.translation.push(TranslationPromptPreset {
        id: "p_c".into(),
        name: "风格 C".into(),
        system_prompt: "Style C".into(),
        user_prompt_template: "C: {text}".into(),
    });
    cfg.prompts.ocr.push(OcrPromptPreset {
        id: "ocr_b".into(),
        name: "OCR B".into(),
        prompt: "Extract B".into(),
    });
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.into_services());
    let ocr = st.platform.core_ocr_engine(None);
    st.backend = Some(BackendHandle::spawn(st.config.clone(), Some(ocr), None).unwrap());

    // 1. Rapid A -> B -> C quick switching coalesces cleanly to C after real backend ConfigUpdated!
    //    Also leave an unrelated invalid Settings draft (enabled OpenAI with empty base_url) to
    //    prove quick switching is scoped and NOT blocked by unrelated unsaved Settings drafts (M4).
    st.add_translator_from_preset(state::TranslatorPreset::OpenAiCustom);
    st.draft_translators.last_mut().unwrap().enabled = true; // invalid unsaved draft!
    assert_eq!(st.active_request_id, None);
    st.source_input = TextEdit::new("Hello");
    st.select_translator_prompt_quick("openai_llm", Some("p_b"));
    assert_eq!(st.config_save_state, ConfigSaveState::Applying);
    // While B is applying, immediately switch to C!
    st.select_translator_prompt_quick("openai_llm", Some("p_c"));
    pump_until(&mut st, |s| {
        s.config_save_state == ConfigSaveState::Saved
            && s.queued_prompt_changes.is_empty()
            && s.in_flight_prompt_tx.is_none()
            && s.providers
                .iter()
                .find(|p| p.id == "openai_llm")
                .is_some_and(|p| p.active_prompt_id.as_deref() == Some("p_c"))
    });
    // No active_request_id -> must NOT have triggered full all-provider translation (M1)!
    assert_eq!(st.active_request_id, None);
    // Disk config has C and did NOT implicitly save the unrelated invalid draft (M4)!
    let disk_cfg = ConfigStore::load_or_default(&path).unwrap();
    assert_eq!(disk_cfg.translators.len(), 2);
    match &disk_cfg.translators[1].kind {
        TranslatorKind::OpenAi {
            active_prompt_id, ..
        } => assert_eq!(active_prompt_id.as_deref(), Some("p_c")),
        other => panic!("expected OpenAi, got {other:?}"),
    }

    // 1b. Settings panel rapid A -> B -> C AND cross-source OCR switch (H1, H2, H3):
    //     Even with the unrelated invalid Settings draft still present, Settings prompt switch
    //     succeeds independently, coalesces same-source to p_b, AND preserves the cross-source OCR switch!
    st.set_translator_draft_prompt("openai_llm", Some("default".into()));
    st.set_translator_draft_prompt("openai_llm", Some("p_b".into()));
    st.set_ocr_draft_prompt("vlm_llm", Some("ocr_b".into()));
    pump_until(&mut st, |s| {
        s.config_save_state == ConfigSaveState::Saved
            && s.queued_prompt_changes.is_empty()
            && s.in_flight_prompt_tx.is_none()
            && s.providers
                .iter()
                .find(|p| p.id == "openai_llm")
                .is_some_and(|p| p.active_prompt_id.as_deref() == Some("p_b"))
            && s.ocr_engines
                .iter()
                .find(|e| e.id == "vlm_llm")
                .is_some_and(|e| e.active_prompt_id.as_deref() == Some("ocr_b"))
    });
    let disk_after_cross = ConfigStore::load_or_default(&path).unwrap();
    assert_eq!(disk_after_cross.translators.len(), 2);
    match &disk_after_cross.translators[1].kind {
        TranslatorKind::OpenAi {
            active_prompt_id, ..
        } => assert_eq!(active_prompt_id.as_deref(), Some("p_b")),
        other => panic!("expected OpenAi, got {other:?}"),
    }
    match &disk_after_cross.ocr.engines[0].kind {
        OcrBackendConfig::VlmOpenAi {
            active_prompt_id, ..
        } => assert_eq!(active_prompt_id.as_deref(), Some("ocr_b")),
        other => panic!("expected VlmOpenAi, got {other:?}"),
    }

    // 1c. Backend rejection of a prompt tx when drafts == committed config (M1) must clear
    //     in_flight_prompt_tx and surface error on the target notice!
    st.draft_translators.pop(); // drafts now match committed config
    st.in_flight_prompt_tx = Some(state::InFlightPromptTx {
        tx_id: 999,
        target: state::PromptChangeTarget::Translator("openai_llm".into()),
        prompt_id: Some("p_c".into()),
        notice_target: state::NoticeTarget::Mini,
        captured_request_id: None,
        captured_image_seq: 0,
    });
    st.pending_config_op = Some(state::PendingConfigOp::Save {
        tx_id: 999,
        candidate: Box::new(st.config.clone()),
    });
    st.config_save_state = ConfigSaveState::Applying;
    st.apply_backend_event(BackendEvent::ConfigUpdateFailed {
        tx_id: 999,
        error: "simulated reject".into(),
    });
    assert!(st.in_flight_prompt_tx.is_none());
    assert!(
        st.mini_notice
            .as_deref()
            .is_some_and(|n| n.contains("simulated reject")),
        "expected mini_notice on backend reject, got {:?}",
        st.mini_notice
    );

    // 2. Stale attempt & scheduler-reject isolation (M2/M3): when min_expected_attempt_id is AttemptId(2)
    //    and pending_retry_seq is Some(2), late AttemptId(1) events AND stale AttemptId(0)/retry_seq=Some(1)
    //    rejections are ALL ignored!
    st.active_request_id = Some(RequestId(42));
    {
        let p = st
            .providers
            .iter_mut()
            .find(|p| p.id == "openai_llm")
            .unwrap();
        p.active_attempt_id = Some(AttemptId(1));
        p.min_expected_attempt_id = Some(AttemptId(2));
        p.pending_retry_seq = Some(2);
        p.streaming = true;
        p.translation.clear();
    }
    st.apply_backend_event(BackendEvent::ProviderFailed {
        request_id: RequestId(42),
        provider_id: "openai_llm".into(),
        attempt_id: AttemptId(0),
        error: "stale scheduler reject".into(),
        retry_seq: Some(1),
    });
    st.apply_backend_event(BackendEvent::ProviderFailed {
        request_id: RequestId(42),
        provider_id: "openai_llm".into(),
        attempt_id: AttemptId(0),
        error: "unsequenced scheduler reject".into(),
        retry_seq: None,
    });
    st.apply_backend_event(BackendEvent::ProviderStarted {
        request_id: RequestId(42),
        provider_id: "openai_llm".into(),
        attempt_id: AttemptId(1),
    });
    st.apply_backend_event(BackendEvent::ProviderDelta {
        request_id: RequestId(42),
        provider_id: "openai_llm".into(),
        attempt_id: AttemptId(1),
        delta: "STALE_DELTA".into(),
    });
    st.apply_backend_event(BackendEvent::ProviderCompleted {
        request_id: RequestId(42),
        provider_id: "openai_llm".into(),
        attempt_id: AttemptId(1),
        full_text: "STALE_FULL".into(),
        latency_ms: 10,
        from_cache: false,
    });
    let p_after_stale = st.providers.iter().find(|p| p.id == "openai_llm").unwrap();
    assert_eq!(p_after_stale.translation, "");
    assert_eq!(p_after_stale.error, None);
    assert_eq!(p_after_stale.min_expected_attempt_id, Some(AttemptId(2)));
    assert_eq!(p_after_stale.pending_retry_seq, Some(2));

    // New AttemptId(2) starts and completes cleanly.
    st.apply_backend_event(BackendEvent::ProviderStarted {
        request_id: RequestId(42),
        provider_id: "openai_llm".into(),
        attempt_id: AttemptId(2),
    });
    st.apply_backend_event(BackendEvent::ProviderCompleted {
        request_id: RequestId(42),
        provider_id: "openai_llm".into(),
        attempt_id: AttemptId(2),
        full_text: "FRESH_RESULT".into(),
        latency_ms: 12,
        from_cache: false,
    });
    let p_after_fresh = st.providers.iter().find(|p| p.id == "openai_llm").unwrap();
    assert_eq!(p_after_fresh.translation, "FRESH_RESULT");
    assert_eq!(p_after_fresh.min_expected_attempt_id, None);
    assert_eq!(p_after_fresh.pending_retry_seq, None);

    // 2b. Quick switch must NOT implicitly commit unsaved Settings preset edits (H2)!
    // Edit preset p_c in Settings draft to an invalid template (missing `{text}`),
    // then quick-switch Mini to p_c -> MUST succeed using committed valid p_c!
    st.draft_translation_prompts
        .iter_mut()
        .find(|p| p.id == "p_c")
        .unwrap()
        .user_prompt_template = TextEdit::new("INVALID_NO_PLACEHOLDER");
    st.select_translator_prompt_quick("openai_llm", Some("p_c"));
    pump_until(&mut st, |s| {
        s.config_save_state == ConfigSaveState::Saved
            && s.queued_prompt_changes.is_empty()
            && s.in_flight_prompt_tx.is_none()
            && s.providers
                .iter()
                .find(|p| p.id == "openai_llm")
                .is_some_and(|p| p.active_prompt_id.as_deref() == Some("p_c"))
    });
    let disk_after_quick = ConfigStore::load_or_default(&path).unwrap();
    assert_eq!(
        disk_after_quick
            .prompts
            .translation
            .iter()
            .find(|p| p.id == "p_c")
            .unwrap()
            .user_prompt_template,
        "C: {text}"
    );
    // Restore valid draft preset p_c.
    st.draft_translation_prompts
        .iter_mut()
        .find(|p| p.id == "p_c")
        .unwrap()
        .user_prompt_template = TextEdit::new("C: {text}");

    // 2c. Non-prompt ConfigUpdateFailed must still flush queued prompt changes (H3)!
    st.pending_config_op = Some(state::PendingConfigOp::Save {
        tx_id: 1001,
        candidate: Box::new(st.config.clone()),
    });
    st.config_save_state = ConfigSaveState::Applying;
    st.select_translator_prompt_quick("openai_llm", Some("p_b"));
    assert_eq!(st.queued_prompt_changes.len(), 1);
    st.apply_backend_event(BackendEvent::ConfigUpdateFailed {
        tx_id: 1001,
        error: "unrelated save failed".into(),
    });
    pump_until(&mut st, |s| {
        s.config_save_state == ConfigSaveState::Saved
            && s.queued_prompt_changes.is_empty()
            && s.in_flight_prompt_tx.is_none()
            && s.providers
                .iter()
                .find(|p| p.id == "openai_llm")
                .is_some_and(|p| p.active_prompt_id.as_deref() == Some("p_b"))
    });

    // 2d. Rollback completion updates original quick-window notice AND preserves it even when
    //     a deferred refresh for the same target is dispatched (M4)!
    st.deferred_prompt_refreshes
        .push(state::DeferredPromptRefresh {
            target: state::PromptChangeTarget::Translator("openai_llm".into()),
            captured_request_id: Some(RequestId(42)),
            captured_image_seq: 0,
        });
    st.pending_config_op = Some(state::PendingConfigOp::Rollback {
        tx_id: 1002,
        disk_error: "disk full".into(),
        webdav_pull_target_fp: None,
        prompt_rollback_notice: Some((
            state::NoticeTarget::Mini,
            state::PromptChangeTarget::Translator("openai_llm".into()),
        )),
        is_conflict: false,
    });
    st.config_save_state = ConfigSaveState::Applying;
    st.apply_backend_event(BackendEvent::ConfigUpdated { tx_id: 1002 });
    assert!(
        st.mini_notice
            .as_deref()
            .is_some_and(|n| n.contains("已回滚至原 Prompt") && n.contains("disk full")),
        "expected final rollback notice preserved after deferred refresh, got {:?}",
        st.mini_notice
    );

    // 2e. When config_rollback_failed is true, new prompt switches are rejected immediately instead
    //     of silently queueing forever (H3).
    st.config_rollback_failed = true;
    st.select_translator_prompt_quick("openai_llm", Some("p_c"));
    assert_eq!(st.queued_prompt_changes.len(), 0);
    assert!(
        st.mini_notice
            .as_deref()
            .is_some_and(|n| n.contains("此前配置回滚失败")),
        "expected rollback-failed notice, got {:?}",
        st.mini_notice
    );
    st.config_rollback_failed = false;

    // 3. Stale active_prompt_id collision guard (M6): adding new preset never reuses stale reference ID.
    if let state::TranslatorDraftKind::OpenAi {
        active_prompt_id, ..
    } = &mut st.draft_translators[1].kind
    {
        *active_prompt_id = Some("trans_prompt_1".into());
    }
    st.add_translation_prompt_preset();
    assert_ne!(
        st.draft_translation_prompts.last().unwrap().id,
        "trans_prompt_1"
    );

    // 4. Custom preset with id="default" renders distinct key from built-in default (L2).
    st.active_provider_id = Some("openai_llm".into());
    st.mini_result_expanded = true;
    st.mini_prompt_dropdown_provider_id = Some("openai_llm".into());
    let mut rt = Runtime::new(
        st,
        windows::view_mini_window,
        (640.0, 420.0),
        Env::new(false, 1.0),
    );
    rt.frame(1.0 / 60.0);
    assert!(rt.find("mini-prompt-picker-opt-builtin-default").is_some());
    assert!(rt.find("mini-prompt-picker-opt-preset-default").is_some());
}

#[test]
fn ocr_panel_plan_c_renders_overlay_boxes_linked_cards_and_silent_copy() {
    let path = temp_config_path("ocr-plan-c");
    let mut cfg = AppConfig::default();
    cfg.ocr.engines = vec![
        slex_core::config::OcrEngineConfig {
            id: "local_1".into(),
            name: "Local OCR".into(),
            enabled: true,
            kind: slex_core::config::OcrBackendConfig::Mock {
                fixed_text: String::new(),
            },
        },
        slex_core::config::OcrEngineConfig {
            id: "local_2".into(),
            name: "Second OCR".into(),
            enabled: true,
            kind: slex_core::config::OcrBackendConfig::Mock {
                fixed_text: String::new(),
            },
        },
    ];
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    let img = slex_core::ImageData::new_rgba(200, 120, vec![255u8; 200 * 120 * 4]).unwrap();
    st.ocr_submit_seq = 1;
    st.ocr_session.running = true;
    st.ocr_session.image_seq = 1;
    st.ocr_session.image_size = Some((200, 120));
    st.ocr_session.preview_pixels = Some(rune::Pixels::from_rgba(200, 120, img.rgba().to_vec()));
    st.ocr_session.last_image = Some(img);

    let qr_url = slex_core::DetectedCode {
        format: slex_core::BarcodeFormat::QrCode,
        content: "https://github.com/TnZzZHlp/Slex".into(),
        bounds: Some(slex_core::Rect {
            x: 10,
            y: 10,
            width: 60,
            height: 60,
        }),
    };
    let ean13 = slex_core::DetectedCode {
        format: slex_core::BarcodeFormat::Ean13,
        content: "6901234567892".into(),
        bounds: Some(slex_core::Rect {
            x: 90,
            y: 40,
            width: 90,
            height: 36,
        }),
    };

    // 1. Pure QR/barcode in SilentCopyToClipboard mode: no "未识别到文字" notice + auto-copied!
    assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(10),
        client_seq: 1,
        engine_id: "local_1".into(),
        text: String::new(),
        codes: vec![qr_url, ean13],
        latency_ms: 8,
        mode: OcrMode::SilentCopyToClipboard,
        from_cache: false,
    }));
    assert!(!st.ocr_session.running);
    assert!(st.ocr_notice.is_none());
    assert!(st.ocr_copied_feedback);
    assert_eq!(st.ocr_session.detected_codes.len(), 2);
    assert_eq!(
        st.platform.clipboard.read_text().unwrap().as_deref(),
        Some("https://github.com/TnZzZHlp/Slex\n6901234567892")
    );

    // 2. Render OCR window: first frame reports viewport layout size, second frame renders overlay boxes.
    let mut rt = Runtime::new(
        st,
        windows::view_ocr_window,
        (840.0, 640.0),
        Env::new(false, 1.0),
    );
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("ocr-codes-section").is_some());
    assert!(rt.find("ocr-code-card-0").is_some());
    assert!(rt.find("ocr-code-card-1").is_some());
    assert!(rt.find("ocr-code-open-0").is_some());
    assert!(rt.find("ocr-code-open-1").is_none());
    assert!(rt.find("ocr-code-box-0").is_some());
    assert!(rt.find("ocr-code-box-1").is_some());
    // Pure-code view hides empty OCR text placeholder.
    assert!(rt.find("ocr-result-text").is_none());

    // 3. Real pointer click on left preview overlay box-1 selects & copies code #2 + timer expiration.
    tap_key(&mut rt, "ocr-code-box-1");
    assert_eq!(rt.state.ocr_session.selected_code_idx, Some(1));
    assert_eq!(
        rt.state.ocr_session.code_copied_action,
        Some((1, state::CodeCopyAction::Payload))
    );
    assert_eq!(
        rt.state.platform.clipboard.read_text().unwrap().as_deref(),
        Some("6901234567892")
    );
    assert!(rt.state.poll_tick(rt.state.clock_now + 2.0));
    assert_eq!(rt.state.ocr_session.code_copied_action, None);

    // 4. Footer trigger_copy_ocr copies selected code when result is genuinely pure-code.
    rt.state.trigger_copy_ocr();
    assert_eq!(
        rt.state.platform.clipboard.read_text().unwrap().as_deref(),
        Some("6901234567892")
    );

    // 5. Mixed text + 3 codes:
    //    - In Translated mode with empty translation, MUST NOT misclassify as pure-code (M5).
    //    - Clicking overlay box #3 auto-expands collapsed cards (L5).
    //    - Clicking Wi-Fi "复制密码" marks only WifiPassword action copied (L4).
    let wifi_code = slex_core::DetectedCode {
        format: slex_core::BarcodeFormat::QrCode,
        content: "WIFI:T:WPA;S:Studio;P:secret123;;".into(),
        bounds: Some(slex_core::Rect {
            x: 10,
            y: 80,
            width: 50,
            height: 30,
        }),
    };
    rt.state.ocr_engines[0].recognized_text = "Some poster text".into();
    rt.state.ocr_session.detected_codes.push(wifi_code);
    rt.state.ocr_mode = state::OcrOutputMode::Translated;
    assert!(!rt.state.is_pure_code_ocr_result());
    rt.state.trigger_copy_ocr();
    assert!(
        rt.state
            .ocr_notice
            .as_deref()
            .is_some_and(|n| n.contains("没有可复制"))
    );

    tap_key(&mut rt, "ocr-mode-original");
    assert!(rt.find("ocr-codes-expand-toggle").is_some());
    assert!(rt.find("ocr-code-card-2").is_none());
    // Clicking overlay box #3 auto-expands the collapsed card list and reveals card #3!
    tap_key(&mut rt, "ocr-code-box-2");
    rt.frame(0.5);
    assert!(rt.state.ocr_session.codes_expanded);
    assert!(rt.find("ocr-code-card-2").is_some());
    assert!(rt.find("ocr-code-copy-wifi-pwd-2").is_some());
    tap_key(&mut rt, "ocr-code-copy-wifi-pwd-2");
    assert_eq!(
        rt.state.ocr_session.code_copied_action,
        Some((2, state::CodeCopyAction::WifiPassword))
    );
    assert_eq!(
        rt.state.platform.clipboard.read_text().unwrap().as_deref(),
        Some("secret123")
    );

    // 6. OcrFailed with locally decoded codes preserves & displays those codes alongside the error (H2)
    //    AND auto-copies them to clipboard when triggered in SilentCopyToClipboard mode (M2).
    rt.state.ocr_submit_seq = 2;
    rt.state.ocr_session.running = true;
    rt.state.ocr_session.request_id = None;
    rt.state.ocr_session.detected_codes.clear();
    rt.state.ocr_copied_feedback = false;
    assert!(rt.state.apply_backend_event(BackendEvent::OcrFailed {
        request_id: RequestId(20),
        client_seq: 2,
        engine_id: "local_1".into(),
        codes: vec![slex_core::DetectedCode {
            format: slex_core::BarcodeFormat::QrCode,
            content: "https://slex.example/on-error".into(),
            bounds: None,
        }],
        mode: OcrMode::SilentCopyToClipboard,
        error: "remote OCR timeout".into(),
    }));
    assert_eq!(rt.state.ocr_session.detected_codes.len(), 1);
    assert_eq!(
        rt.state.ocr_session.detected_codes[0].content,
        "https://slex.example/on-error"
    );
    assert!(rt.state.ocr_copied_feedback);
    assert_eq!(
        rt.state.platform.clipboard.read_text().unwrap().as_deref(),
        Some("https://slex.example/on-error")
    );
    assert!(
        rt.state
            .ocr_notice
            .as_deref()
            .is_some_and(|n| n.contains("remote OCR timeout"))
    );

    // 7. OcrFailed in SilentCopyToClipboard mode when clipboard write fails clears stale copied
    //    feedback and preserves BOTH the OCR error and the clipboard error (M2).
    {
        struct AlwaysFailClipboard;
        impl slex_platform::ClipboardAndSelection for AlwaysFailClipboard {
            fn read_text(&self) -> slex_platform::PlatformResult<Option<String>> {
                Ok(None)
            }
            fn write_text(&self, _text: &str) -> slex_platform::PlatformResult<()> {
                Err(slex_platform::PlatformError::ClipboardFailed(
                    "clipboard locked".into(),
                ))
            }
            fn read_image(&self) -> slex_platform::PlatformResult<Option<slex_core::ImageData>> {
                Ok(None)
            }
            fn capture_selection(&self) -> slex_platform::PlatformResult<Option<String>> {
                Ok(None)
            }
        }
        rt.state.platform.clipboard = std::sync::Arc::new(AlwaysFailClipboard);
    }
    rt.state.ocr_submit_seq = 3;
    rt.state.ocr_session.running = true;
    rt.state.ocr_session.request_id = None;
    rt.state.ocr_copied_feedback = true;
    assert!(rt.state.apply_backend_event(BackendEvent::OcrFailed {
        request_id: RequestId(21),
        client_seq: 3,
        engine_id: "local_1".into(),
        codes: vec![slex_core::DetectedCode {
            format: slex_core::BarcodeFormat::QrCode,
            content: "https://slex.example/clip-fail".into(),
            bounds: None,
        }],
        mode: OcrMode::SilentCopyToClipboard,
        error: "remote OCR down".into(),
    }));
    assert!(!rt.state.ocr_copied_feedback);
    assert!(rt.state.ocr_copied_clear_at.is_none());
    assert!(
        rt.state
            .ocr_notice
            .as_deref()
            .is_some_and(|n| n.contains("remote OCR down") && n.contains("clipboard locked")),
        "expected combined OCR + clipboard error notice, got {:?}",
        rt.state.ocr_notice
    );

    // 8. Embedded NUL in a decoded barcode payload is rejected cleanly instead of silently
    //    truncating on Windows CF_UNICODETEXT clipboards.
    let ok_mock = MockPlatform::new();
    rt.state.platform.clipboard = ok_mock.into_services().clipboard;
    rt.state.ocr_session.detected_codes = vec![slex_core::DetectedCode {
        format: slex_core::BarcodeFormat::QrCode,
        content: "ABC\0DEF".into(),
        bounds: None,
    }];
    rt.state.ocr_session.code_copied_action = None;
    rt.state.copy_detected_code(0);
    assert_eq!(rt.state.ocr_session.code_copied_action, None);
    assert!(
        rt.state
            .ocr_notice
            .as_deref()
            .is_some_and(|n| n.contains("NUL")),
        "expected NUL rejection notice, got {:?}",
        rt.state.ocr_notice
    );
}

#[test]
fn ocr_incremental_codes_render_immediately_while_ocr_running_and_enforce_lifecycle() {
    let path = temp_config_path("ocr-incremental-codes");
    let mut cfg = AppConfig::default();
    cfg.ocr.engines = vec![slex_core::config::OcrEngineConfig {
        id: "vlm_1".into(),
        name: "Slow VLM".into(),
        enabled: true,
        kind: slex_core::config::OcrBackendConfig::Mock {
            fixed_text: String::new(),
        },
    }];
    ConfigStore::save_atomic(&path, &cfg).unwrap();

    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
    let img = slex_core::ImageData::new_rgba(200, 120, vec![255u8; 200 * 120 * 4]).unwrap();
    st.ocr_submit_seq = 1;
    st.ocr_session.running = true;
    st.ocr_session.ocr_recognizing = true;
    st.ocr_session.image_seq = 1;
    st.ocr_session.image_size = Some((200, 120));
    st.ocr_session.preview_pixels = Some(rune::Pixels::from_rgba(200, 120, img.rgba().to_vec()));
    st.ocr_session.last_image = Some(img);

    let early_qr = slex_core::DetectedCode {
        format: slex_core::BarcodeFormat::QrCode,
        content: "https://slex.example/early".into(),
        bounds: Some(slex_core::Rect {
            x: 20,
            y: 20,
            width: 60,
            height: 60,
        }),
    };

    // 1. Empty incremental event MUST be ignored without binding request_id (L2).
    assert!(!st.apply_backend_event(BackendEvent::OcrCodesDetected {
        request_id: RequestId(999),
        client_seq: 1,
        codes: vec![],
    }));
    assert_eq!(st.ocr_session.request_id, None);

    // 2. Stale client_seq MUST be ignored (L3).
    assert!(!st.apply_backend_event(BackendEvent::OcrCodesDetected {
        request_id: RequestId(1),
        client_seq: 99,
        codes: vec![early_qr.clone()],
    }));
    assert_eq!(st.ocr_session.detected_codes.len(), 0);

    // 3. Valid incremental OcrCodesDetected arrives while OCR is running -> renders card + overlay
    //    AND keeps OCR loading text visible, without prematurely writing clipboard (M3, L4).
    assert!(st.apply_backend_event(BackendEvent::OcrCodesDetected {
        request_id: RequestId(30),
        client_seq: 1,
        codes: vec![early_qr.clone()],
    }));
    assert!(st.ocr_session.running);
    assert!(st.ocr_session.ocr_recognizing);
    assert_eq!(st.platform.clipboard.read_text().unwrap(), None);

    let mut rt = Runtime::new(
        st,
        windows::view_ocr_window,
        (840.0, 480.0),
        Env::new(false, 1.0),
    );
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("ocr-codes-section").is_some());
    assert!(rt.find("ocr-code-card-0").is_some());
    assert!(rt.find("ocr-code-open-0").is_some());
    assert!(rt.find("ocr-code-box-0").is_some());
    // Loading text remains visible with the actual recognition-in-progress copy while AI/VLM OCR runs.
    let loading_el = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("ocr-result-text"))
        .expect("ocr-result-text element");
    assert_eq!(loading_el.text.as_deref(), Some("正在识别图像文本..."));

    // 4. Duplicate identical detection and mismatched request_id do not reset user selection (L3).
    rt.state.ocr_session.selected_code_idx = Some(0);
    assert!(
        !rt.state
            .apply_backend_event(BackendEvent::OcrCodesDetected {
                request_id: RequestId(30),
                client_seq: 1,
                codes: vec![early_qr.clone()],
            })
    );
    assert!(
        !rt.state
            .apply_backend_event(BackendEvent::OcrCodesDetected {
                request_id: RequestId(31),
                client_seq: 1,
                codes: vec![slex_core::DetectedCode {
                    format: slex_core::BarcodeFormat::QrCode,
                    content: "https://slex.example/wrong-req".into(),
                    bounds: None,
                }],
            })
    );
    assert_eq!(rt.state.ocr_session.selected_code_idx, Some(0));

    // 5. OcrCompleted in TranslateAndShow transitions out of recognizing (running stays true for
    //    chained translation), preserves selection, and rejects late OcrCodesDetected during
    //    translation (L1).
    assert!(rt.state.apply_backend_event(BackendEvent::OcrCompleted {
        request_id: RequestId(30),
        client_seq: 1,
        engine_id: "vlm_1".into(),
        text: "Recognized headline".into(),
        codes: vec![early_qr],
        latency_ms: 120,
        mode: OcrMode::TranslateAndShow,
        from_cache: false,
    }));
    assert!(rt.state.ocr_session.running);
    assert!(!rt.state.ocr_session.ocr_recognizing);
    assert_eq!(rt.state.ocr_session.selected_code_idx, Some(0));
    assert!(
        !rt.state
            .apply_backend_event(BackendEvent::OcrCodesDetected {
                request_id: RequestId(30),
                client_seq: 1,
                codes: vec![slex_core::DetectedCode {
                    format: slex_core::BarcodeFormat::QrCode,
                    content: "https://slex.example/late-during-translation".into(),
                    bounds: None,
                }],
            })
    );
    assert_eq!(
        rt.state.ocr_session.detected_codes[0].content,
        "https://slex.example/early"
    );
}

#[test]
fn paddle_ocr_local_and_api_presets_switch_models_validate_and_persist() {
    use slex_core::{
        ModelDownloadSource, PaddleOcrModelVariant, PaddleOcrModelsSnapshot,
        PaddleOcrVariantStatus,
    };

    let path = temp_config_path("paddle-ocr-presets");
    let mock = MockPlatform::new();
    let mut st = SlexAppState::from_config_and_platform(path.clone(), mock.into_services());

    // 1. Add PP-OCRv6 local preset and switch between small and tiny models + mirrors.
    st.add_ocr_from_preset(state::OcrPreset::PaddleOcrLocal);
    let local_id = st.draft_ocr_engines.last().unwrap().id.clone();
    assert_eq!(local_id, "paddle_ocr_local");
    assert!(st.draft_ocr_engines.last().unwrap().enabled);

    st.set_ocr_draft_paddle_variant(&local_id, PaddleOcrModelVariant::Tiny);
    st.set_ocr_draft_paddle_download_source(&local_id, ModelDownloadSource::HuggingFace);
    match &st.draft_ocr_engines.last().unwrap().kind {
        state::OcrDraftKind::PaddleOcrLocal {
            variant,
            download_source,
        } => {
            assert_eq!(*variant, PaddleOcrModelVariant::Tiny);
            assert_eq!(*download_source, ModelDownloadSource::HuggingFace);
        }
        other => panic!("expected PaddleOcrLocal draft, got {other:?}"),
    }

    // Model status & download lifecycle events with end-to-end op_id + seq ordering.
    st.paddle_download_active = Some(state::PaddleOcrDownloadUiState {
        op_id: 7,
        variant: PaddleOcrModelVariant::Tiny,
        stage: "准备下载".into(),
        downloaded_bytes: 0,
        total_bytes: None,
        cancelling: false,
    });

    // Stale op_id progress must be ignored.
    assert!(!st.apply_backend_event(BackendEvent::PaddleOcrDownloadProgress {
        op_id: 6,
        variant: PaddleOcrModelVariant::Tiny,
        stage: "stale".into(),
        downloaded_bytes: 999,
        total_bytes: Some(1000),
    }));

    assert!(st.apply_backend_event(BackendEvent::PaddleOcrDownloadProgress {
        op_id: 7,
        variant: PaddleOcrModelVariant::Tiny,
        stage: "下载 PP-OCRv6_tiny 识别模型".into(),
        downloaded_bytes: 2_000_000,
        total_bytes: Some(4_000_000),
    }));
    assert_eq!(
        st.paddle_download_active
            .as_ref()
            .map(|d| d.downloaded_bytes),
        Some(2_000_000)
    );

    // Cancelling when backend is detached MUST NOT stick UI in `cancelling` state (P2-04).
    st.cancel_paddle_model_download();
    assert!(!st.paddle_download_active.as_ref().unwrap().cancelling);

    // Once cancelling is accepted by backend, late progress is ignored until Cancelled arrives.
    st.paddle_download_active.as_mut().unwrap().cancelling = true;
    assert!(!st.apply_backend_event(BackendEvent::PaddleOcrDownloadProgress {
        op_id: 7,
        variant: PaddleOcrModelVariant::Tiny,
        stage: "late progress".into(),
        downloaded_bytes: 3_000_000,
        total_bytes: Some(4_000_000),
    }));
    assert!(st.apply_backend_event(BackendEvent::PaddleOcrDownloadCancelled {
        op_id: 7,
        variant: PaddleOcrModelVariant::Tiny,
        seq: 2,
        status: PaddleOcrModelsSnapshot::default(),
    }));
    assert!(st.paddle_download_active.is_none());

    // Start new op_id 8 and complete it with seq 3; older seq 1 status must not overwrite it.
    st.paddle_download_active = Some(state::PaddleOcrDownloadUiState {
        op_id: 8,
        variant: PaddleOcrModelVariant::Tiny,
        stage: "准备下载".into(),
        downloaded_bytes: 0,
        total_bytes: None,
        cancelling: false,
    });
    let ready_snapshot = PaddleOcrModelsSnapshot {
        runtime_ready: true,
        runtime_size_bytes: 15_000_000,
        small: PaddleOcrVariantStatus::default(),
        tiny: PaddleOcrVariantStatus {
            ready: true,
            size_bytes: 6_200_000,
        },
    };
    assert!(st.apply_backend_event(BackendEvent::PaddleOcrDownloadCompleted {
        op_id: 8,
        variant: PaddleOcrModelVariant::Tiny,
        seq: 3,
        status: ready_snapshot,
    }));
    assert!(st.paddle_download_active.is_none());
    assert!(st.paddle_models_status.is_variant_runnable(PaddleOcrModelVariant::Tiny));
    assert!(!st.paddle_models_status.is_variant_runnable(PaddleOcrModelVariant::Small));

    assert!(st.apply_backend_event(BackendEvent::PaddleOcrModelStatus {
        seq: 1,
        status: PaddleOcrModelsSnapshot::default(),
    }));
    assert!(st.paddle_models_status.is_variant_runnable(PaddleOcrModelVariant::Tiny));

    // Config load error fail-closed guard blocks new downloads and deletions.
    st.config_load_error = Some("broken config".into());
    st.start_paddle_model_download(PaddleOcrModelVariant::Small, ModelDownloadSource::ModelScope);
    assert!(st.paddle_download_active.is_none());
    assert!(st.paddle_download_error.is_some());
    st.config_load_error = None;
    st.paddle_download_error = None;

    // 2. Add PaddleOCR Official API preset: default points to async Jobs v2 URL with model,
    //    empty model on /api/v2/ocr/jobs is rejected, and remote plaintext http:// with token is rejected.
    st.add_ocr_from_preset(state::OcrPreset::PaddleOcrApi);
    let api_id = st.draft_ocr_engines.last().unwrap().id.clone();
    assert_eq!(api_id, "paddle_ocr_api");
    assert!(!st.draft_ocr_engines.last().unwrap().enabled);

    st.ocr_draft_edit_field_mut(&api_id, state::OcrDraftField::PaddleModel)
        .text
        .clear();
    st.toggle_ocr_engine_enabled(&api_id);
    assert!(!st.draft_ocr_engines.last().unwrap().enabled);

    st.ocr_draft_edit_field_mut(&api_id, state::OcrDraftField::PaddleModel)
        .text = "PaddleOCR-VL-1.5".into();
    st.ocr_draft_edit_field_mut(&api_id, state::OcrDraftField::PaddleApiUrl)
        .text = "http://remote.example.com/ocr".into();
    st.ocr_draft_edit_field_mut(&api_id, state::OcrDraftField::PaddleToken)
        .text = "test-access-token".into();
    st.toggle_ocr_engine_enabled(&api_id);
    assert!(!st.draft_ocr_engines.last().unwrap().enabled);

    st.ocr_draft_edit_field_mut(&api_id, state::OcrDraftField::PaddleApiUrl)
        .text = "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs".into();
    st.toggle_ocr_draft_paddle_api_flag(&api_id, state::PaddleApiFlag::DocOrientation);
    st.toggle_ocr_engine_enabled(&api_id);
    assert!(st.draft_ocr_engines.last().unwrap().enabled);

    // 3. Adding a second local engine generates a distinct unique ID.
    st.add_ocr_from_preset(state::OcrPreset::PaddleOcrLocal);
    assert_eq!(st.draft_ocr_engines.last().unwrap().id, "paddle_ocr_local_2");

    // 3. Persist draft engines into config and reload to verify TOML roundtrip.
    let mut candidate = st.config.clone();
    candidate.ocr.engines = st
        .draft_ocr_engines
        .iter()
        .map(state::OcrEngineDraft::to_config)
        .collect();
    slex_core::ConfigStore::save_atomic(&path, &candidate).expect("save config");
    let reloaded = slex_core::ConfigStore::load_or_default(&path).expect("reload config");
    assert_eq!(reloaded.ocr.engines, candidate.ocr.engines);
}

#[test]
fn ocr_result_edit_syncs_to_render_and_copy() {
    let (mut st, mock) = mock_platform_state("ocr-edit-sync");
    st.ocr_engines[0].recognized_text = "Hello\nworld".into();
    st.ocr_mode = OcrOutputMode::Original;

    // Switching to source view reconciles the editor with the underlying recognized text.
    st.toggle_ocr_render_markdown();
    assert!(!st.ocr_render_markdown);
    assert_eq!(st.ocr_result_edit.text, "Hello\nworld");

    // Simulate a live edit, then switch back to rendered view (which flushes the edit).
    st.ocr_result_edit = TextEdit::new("Edited\ntext here");
    st.toggle_ocr_render_markdown();
    assert!(st.ocr_render_markdown);
    assert_eq!(st.current_ocr_display_text(), "Edited\ntext here");

    // Copying must always read the latest edited content.
    st.trigger_copy_ocr();
    assert_eq!(mock.read_text().unwrap().as_deref(), Some("Edited\ntext here"));
}

#[test]
fn ocr_edit_preserves_original_translated_and_engine_separately() {
    let (mut st, _mock) = mock_platform_state("ocr-edit-separate");
    st.ocr_engines[0].recognized_text = "eng0 original".into();
    st.ocr_engines[0].translated_text = "eng0 translated".into();
    let mut second = st.ocr_engines[0].clone();
    second.id = "engine-1".into();
    second.recognized_text = "eng1 original".into();
    second.translated_text = "eng1 translated".into();
    st.ocr_engines.push(second);

    // Original view edit is flushed when switching to Translated and restored on the way back.
    st.set_ocr_output_mode(OcrOutputMode::Original);
    assert_eq!(st.ocr_result_edit.text, "eng0 original");
    st.ocr_result_edit = TextEdit::new("eng0 original EDITED");
    st.set_ocr_output_mode(OcrOutputMode::Translated);
    assert_eq!(st.current_ocr_display_text(), "eng0 translated");
    st.set_ocr_output_mode(OcrOutputMode::Original);
    assert_eq!(st.current_ocr_display_text(), "eng0 original EDITED");

    // Translated view edit is retained independently.
    st.set_ocr_output_mode(OcrOutputMode::Translated);
    st.ocr_result_edit = TextEdit::new("eng0 translated EDITED");
    st.set_ocr_output_mode(OcrOutputMode::Original);
    st.set_ocr_output_mode(OcrOutputMode::Translated);
    assert_eq!(st.current_ocr_display_text(), "eng0 translated EDITED");

    // Engine switching never leaks edits between engines.
    st.select_ocr_engine(1);
    assert_eq!(st.current_ocr_display_text(), "eng1 translated");
    st.select_ocr_engine(0);
    assert_eq!(st.current_ocr_display_text(), "eng0 translated EDITED");
}

#[test]
fn ocr_cleanup_buttons_transform_current_display_text() {
    let (mut st, _mock) = mock_platform_state("ocr-cleanup-buttons-state");
    st.ocr_engines[0].recognized_text = "这是第一行\n这是第二行".into();
    st.ocr_mode = OcrOutputMode::Original;
    st.set_ocr_output_mode(OcrOutputMode::Original);

    st.apply_ocr_remove_line_breaks();
    assert_eq!(st.current_ocr_display_text(), "这是第一行这是第二行");
    assert_eq!(st.ocr_result_edit.text, "这是第一行这是第二行");

    st.ocr_engines[0].recognized_text = "今 天 天 气 真 好".into();
    st.apply_ocr_remove_spaces();
    assert_eq!(st.current_ocr_display_text(), "今天天气真好");
    assert_eq!(st.ocr_result_edit.text, "今天天气真好");
}

#[test]
fn ocr_cleanup_buttons_work_in_render_and_source_views() {
    let path = temp_config_path("ocr-cleanup-buttons-ui");
    let cfg = AppConfig::default();
    ConfigStore::save_atomic(&path, &cfg).unwrap();
    let mock = MockPlatform::new();
    let st = SlexAppState::from_config_and_platform(path, mock.into_services());
    let env = Env::default();
    let mut rt = Runtime::new(st, windows::view_ocr_window, (840.0, 480.0), env);

    rt.state.ocr_engines[0].recognized_text = "这是第一行\n这是第二行".into();
    rt.state.ocr_mode = OcrOutputMode::Original;
    rt.state.set_ocr_output_mode(OcrOutputMode::Original);
    assert!(rt.state.ocr_render_markdown);
    rt.frame(0.0);
    assert!(rt.find("ocr-remove-newlines").is_some());
    assert!(rt.find("ocr-remove-spaces").is_some());

    // Render view: the cleanup button transforms the visible text and syncs the editor.
    tap_key(&mut rt, "ocr-remove-newlines");
    assert_eq!(rt.state.current_ocr_display_text(), "这是第一行这是第二行");
    assert_eq!(rt.state.ocr_result_edit.text, "这是第一行这是第二行");

    // Source view: the editable text input is present and the space-strip button works.
    tap_key(&mut rt, "ocr-render-toggle");
    assert!(!rt.state.ocr_render_markdown);
    assert!(rt.find("ocr-result-text").is_some());
    rt.state.ocr_engines[0].recognized_text = "今 天 天 气 真 好".into();
    rt.state.set_ocr_output_mode(OcrOutputMode::Original);
    tap_key(&mut rt, "ocr-remove-spaces");
    assert_eq!(rt.state.current_ocr_display_text(), "今天天气真好");
    assert_eq!(rt.state.ocr_result_edit.text, "今天天气真好");
}

#[test]
fn ocr_cleanup_buttons_ignore_loading_and_streaming_states() {
    let (mut st, _mock) = mock_platform_state("ocr-cleanup-loading");
    st.ocr_engines[0].recognized_text = "这是第一行\n这是第二行".into();
    st.ocr_mode = OcrOutputMode::Original;
    st.set_ocr_output_mode(OcrOutputMode::Original);

    // Recognizing state: no-op.
    st.ocr_session.ocr_recognizing = true;
    st.apply_ocr_remove_line_breaks();
    assert_eq!(st.current_ocr_display_text(), "这是第一行\n这是第二行");

    // Streaming translation state: no-op.
    st.ocr_session.ocr_recognizing = false;
    st.ocr_session.running = true;
    st.ocr_session.translation_provider_id = Some("mock".into());
    st.ocr_engines[0].translated_text = "第 一 行\n第 二 行".into();
    st.ocr_engines[0].translations = vec![state::OcrTranslationResult {
        provider_id: "mock".into(),
        provider_name: "Mock".into(),
        text: "第 一 行\n第 二 行".into(),
        error: None,
        streaming: true,
        completed: false,
        from_cache: false,
    }];
    st.set_ocr_output_mode(OcrOutputMode::Translated);
    assert!(st.is_active_ocr_translation_streaming());
    st.apply_ocr_remove_line_breaks();
    st.apply_ocr_remove_spaces();
    assert_eq!(st.current_ocr_display_text(), "第 一 行\n第 二 行");

    // Error state: no-op.
    st.ocr_session.running = false;
    st.ocr_session.error = Some("识别失败".into());
    st.set_ocr_output_mode(OcrOutputMode::Original);
    st.apply_ocr_remove_line_breaks();
    assert_eq!(st.current_ocr_display_text(), "这是第一行\n这是第二行");
}
