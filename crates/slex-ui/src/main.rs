#![forbid(unsafe_code)]

mod components;
mod icons;
mod shell;
mod state;
mod theme;
mod views;
mod windows;

use rune::{App, AppSpec, CloseResponse, Tx, Waker};
use slex_core::BackendHandle;

use crate::state::{ActiveScreen, SettingsTab, SlexAppState, ThemeMode};

fn setup_backend(s: &mut SlexAppState, waker: Waker) {
    let system_ocr = s.platform.core_ocr_engine(None);
    match BackendHandle::spawn(s.config.clone(), Some(system_ocr), Some(waker)) {
        Ok(handle) => {
            s.backend = Some(handle);
        }
        Err(e) => {
            tracing::error!("failed to spawn slex-core backend: {e}");
            s.global_notice = Some(format!("后端初始化失败：{e}"));
        }
    }
}

fn poll(s: &mut SlexAppState, now: f64, _tx: &mut Tx) -> bool {
    s.poll_tick(now)
}

fn on_mini_focus(s: &mut SlexAppState, focused: bool, _tx: &mut Tx) {
    s.mini_focused = focused;
    if !focused
        && s.has_global_recovery_entry
        && s.auto_hide_on_blur
        && !s.mini_pinned
        && !s.is_demo_scene
        && let Some(w) = &s.mini_window
    {
        w.hide();
    }
}

fn on_mini_close_request(s: &mut SlexAppState, tx: &mut Tx) -> CloseResponse {
    if s.has_global_recovery_entry && !s.is_demo_scene {
        if let Some(w) = &s.mini_window {
            w.hide();
        }
        CloseResponse::Defer
    } else {
        tx.quit();
        CloseResponse::Close
    }
}

fn on_app_quit(s: &mut SlexAppState, _tx: &mut Tx) {
    s.shutdown_desktop_shell();
}

fn on_app_reopen(s: &mut SlexAppState, _has_visible: bool, tx: &mut Tx) -> bool {
    windows::focus_mini_window(s, tx);
    true
}

fn scene_mini_light(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::TranslatorMini;
    s.theme_mode = ThemeMode::Light;
}

fn scene_mini_dark(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::TranslatorMini;
    s.theme_mode = ThemeMode::Dark;
}

fn scene_mini_popover(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::TranslatorMini;
    s.theme_mode = ThemeMode::Light;
    s.sources_popover_open = true;
}

fn scene_ocr(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::OcrPanel;
    s.theme_mode = ThemeMode::Light;
}

fn scene_settings_general(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::Settings(SettingsTab::General);
    s.theme_mode = ThemeMode::Light;
}

fn scene_settings_sources(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::Settings(SettingsTab::Sources);
    s.theme_mode = ThemeMode::Light;
}

fn scene_settings_ocr(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::Settings(SettingsTab::Ocr);
    s.theme_mode = ThemeMode::Light;
}

fn scene_settings_shortcuts(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::Settings(SettingsTab::Shortcuts);
    s.theme_mode = ThemeMode::Light;
}

fn scene_settings_appearance(s: &mut SlexAppState) {
    s.load_stitch_demo_fixture();
    s.screen = ActiveScreen::Settings(SettingsTab::Appearance);
    s.theme_mode = ThemeMode::Light;
}

fn main() {
    // On `x86_64-pc-windows-gnu` (MinGW PE/COFF), Rune's `.init_array` pre-main ctor does not
    // execute; explicitly initializing Rune's hook bootstraps ensures paint/a11y/tooling hooks
    // are always registered before `rune::run`.
    rune::ensure_el_hooks();

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let spec = AppSpec::<SlexAppState> {
        min_size: Some(windows::MINI_MIN_SIZE),
        scenes: &[
            ("mini-light", scene_mini_light),
            ("mini-dark", scene_mini_dark),
            ("mini-popover", scene_mini_popover),
            ("ocr", scene_ocr),
            ("settings", scene_settings_general),
            ("settings-sources", scene_settings_sources),
            ("settings-ocr", scene_settings_ocr),
            ("settings-shortcuts", scene_settings_shortcuts),
            ("settings-appearance", scene_settings_appearance),
        ],
        setup: Some(setup_backend),
        poll: Some(poll),
        on_key: Some(windows::on_key_mini),
        ..AppSpec::new(
            "Slex",
            windows::MINI_DEFAULT_SIZE,
            SlexAppState::new,
            windows::view_mini_window,
        )
    };

    let app = App::new(spec)
        .keep_running()
        .window_options(windows::borderless_window_options(
            true,
            windows::MINI_MIN_SIZE,
        ))
        .window_backdrop(windows::platform_window_backdrop())
        .on_focus(on_mini_focus)
        .on_close_request(on_mini_close_request)
        .on_quit(on_app_quit)
        .on_reopen(on_app_reopen);

    let app_handle = app.handle();
    let app = app.on_window(move |window| {
        let win = window.clone();
        let handle = app_handle.clone();
        app_handle.update(move |s, _| {
            win.set_always_on_top(s.mini_pinned);
            s.mini_window = Some(win);
            s.app_handle = Some(handle);
            s.init_desktop_shell_once();
        });
    });

    app.run();
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::*;
    use rune::{Env, Runtime, TextEdit};
    use slex_core::config::{TranslatorConfig, TranslatorKind};
    use slex_core::{
        AppConfig, AttemptId, BackendEvent, ConfigStore, ImageData, Language, OcrMode,
        OperationSlot, ProviderDescriptor, RequestId, TriggerSource,
    };
    use slex_platform::{ClipboardAndSelection, MockPlatform, PlatformServices};

    use crate::state::{ConfigSaveState, OcrOutputMode};

    fn tap_key(rt: &mut Runtime<SlexAppState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("element '{key}' not found in tree"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    fn temp_config_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("slex-ui-test-{}-{}", std::process::id(), name));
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
        let mut st =
            SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());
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
        let mut fail_st = SlexAppState::from_config_and_platform(
            temp_config_path("clipboard-fail"),
            stub_platform,
        );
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
        st.translation_phase = crate::state::TranslationPhase::Submitting;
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
        assert_eq!(st.ocr_engines[0].id, "system_native_ocr");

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
        st.apply_backend_event(BackendEvent::ConfigUpdateFailed {
            error: "rejected".into(),
        });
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
        assert_eq!(st.ocr_mode, OcrOutputMode::Translated);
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
                text: "Silent OCR".into(),
                latency_ms: 12,
                mode: OcrMode::SilentCopyToClipboard,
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
        use slex_core::config::OcrBackendConfig;

        // 1. P0-C privacy: cloud VLM config + reset_settings_defaults must NOT prematurely show local OCR.
        let path = temp_config_path("round3-vlm-privacy");
        let mut vlm_cfg = AppConfig::default();
        vlm_cfg.ocr.backend = OcrBackendConfig::VlmOpenAi {
            base_url: "https://api.openai.com/v1".into(),
            api_key: "sk-test".into(),
            model: "gpt-4o-mini".into(),
            prompt: "extract".into(),
        };
        ConfigStore::save_atomic(&path, &vlm_cfg).unwrap();
        let mock = MockPlatform::new();
        let mut st = SlexAppState::from_config_and_platform(path, mock.into_services());
        assert_eq!(st.ocr_engines.len(), 1);
        assert_eq!(st.ocr_engines[0].id, "vlm_openai");
        st.reset_settings_defaults();
        // Still shows vlm_openai until Save + ConfigUpdated confirms backend switch!
        assert_eq!(st.ocr_engines[0].id, "vlm_openai");
        assert!(st.reset_to_default_pending);

        // 2. P0-A: late OcrCapture TranslationStarted with same text as Mini Submitting MUST be rejected.
        st.cancel_pending_ocr();
        st.mini_submit_seq = 10;
        st.last_submitted_text = "Hello".into();
        st.translation_phase = crate::state::TranslationPhase::Submitting;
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
            crate::state::TranslationPhase::Submitting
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
            mode: OcrMode::SilentCopyToClipboard,
        }));
        assert!(!st.apply_backend_event(BackendEvent::OcrCompleted {
            request_id: RequestId(51),
            client_seq: 19,
            text: "Late OCR".into(),
            latency_ms: 10,
            mode: OcrMode::SilentCopyToClipboard,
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
        st.translation_phase = crate::state::TranslationPhase::Submitting;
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
            text: "Midflight OCR".into(),
            latency_ms: 10,
            mode: OcrMode::TranslateAndShow,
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
        let mut st =
            SlexAppState::from_config_and_platform(path.clone(), mock.clone().into_services());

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

        // Edit OCR VLM config & Hotkeys
        st.ocr_backend_mode_idx = 1;
        st.ocr_backend_dirty = true;
        st.ocr_vlm_base_url = TextEdit::new("https://vlm.example.com/v1");
        st.ocr_vlm_api_key = TextEdit::new("sk-vlm-12345678");
        st.ocr_vlm_model = TextEdit::new("qwen-vl-max");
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
        assert_eq!(reloaded.ocr_backend_mode_idx, 1);
        assert_eq!(reloaded.ocr_vlm_model.text, "qwen-vl-max");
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
        let _ = reloaded.draft_edit_field_mut("nonexistent_id", crate::state::DraftField::Name);

        // P2-1 & P2-2: Custom non-preset font_size & Mock OCR preserved when saving unrelated hotkey
        let custom_path = temp_config_path("step3-preserve-custom");
        let mut custom_cfg = AppConfig::default();
        custom_cfg.ui.font_size = 20;
        custom_cfg.ocr.backend = slex_core::config::OcrBackendConfig::Mock {
            fixed_text: "custom".into(),
        };
        ConfigStore::save_atomic(&custom_path, &custom_cfg).unwrap();
        let mut custom_st =
            SlexAppState::from_config_and_platform(custom_path.clone(), mock.into_services());
        custom_st.hk_ocr_edit = TextEdit::new("Alt+K");
        custom_st.save_config();
        let preserved = ConfigStore::load_or_default(&custom_path).unwrap();
        assert_eq!(preserved.ui.font_size, 20);
        assert_eq!(preserved.ocr.backend, custom_cfg.ocr.backend);
        assert_eq!(preserved.hotkeys.ocr_translate, "Alt+K");
    }
}
