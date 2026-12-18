#![forbid(unsafe_code)]

mod components;
mod icons;
mod state;
mod theme;
mod views;

use rune::{AppSpec, Cx, El, Key, KeyEvent, Tx, Waker, el};
use slex_core::BackendHandle;

use crate::state::{ActiveScreen, SettingsTab, SlexAppState, ThemeMode};
use crate::theme::SlexTheme;
use crate::views::ocr_panel::view_ocr_panel;
use crate::views::settings::view_settings;
use crate::views::translator_mini::view_translator_mini;

fn view(s: &SlexAppState, cx: &mut Cx<SlexAppState>) -> El {
    let dark = s.is_dark(cx.system_dark());
    let t = SlexTheme::for_dark(dark);
    let mut layer = Vec::new();

    let body = match s.screen {
        ActiveScreen::TranslatorMini => view_translator_mini(s, &t, &mut layer),
        ActiveScreen::OcrPanel => view_ocr_panel(s, &t, &mut layer),
        ActiveScreen::Settings(tab) => view_settings(s, tab, &t, &mut layer),
    };

    if layer.is_empty() {
        body
    } else {
        let mut root = el().w_full().h_full().child(body);
        for overlay in layer {
            root = root.child(overlay);
        }
        root
    }
}

fn setup_backend(s: &mut SlexAppState, waker: Waker) {
    let system_ocr = s.platform.core_ocr_engine(None);
    match BackendHandle::spawn(s.config.clone(), Some(system_ocr), Some(waker)) {
        Ok(handle) => {
            s.backend = Some(handle);
        }
        Err(e) => {
            tracing::error!("failed to spawn slex-core backend: {e}");
            s.status_notice = Some(format!("后端初始化失败：{e}"));
        }
    }
}

fn poll(s: &mut SlexAppState, now: f64, _tx: &mut Tx) -> bool {
    s.poll_tick(now)
}

fn on_key(s: &mut SlexAppState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        if s.sources_popover_open || s.ocr_popover_open || s.active_dropdown.is_some() {
            s.sources_popover_open = false;
            s.ocr_popover_open = false;
            s.active_dropdown = None;
            return true;
        }
        return s.navigate_back();
    }

    if ev.mods.cmd {
        match &ev.key {
            Key::Command(ch) if ('1'..='9').contains(ch) => {
                let idx = (*ch as usize) - ('1' as usize);
                match s.screen {
                    ActiveScreen::TranslatorMini => {
                        s.select_enabled_provider_index(idx);
                        return true;
                    }
                    ActiveScreen::OcrPanel => {
                        s.select_ocr_engine(idx);
                        return true;
                    }
                    ActiveScreen::Settings(_) => {}
                }
            }
            Key::Command('p' | 'P') => {
                s.pinned = !s.pinned;
                return true;
            }
            Key::Command(',') => {
                s.navigate_to(ActiveScreen::Settings(SettingsTab::General));
                return true;
            }
            Key::Command('o' | 'O') if ev.mods.shift => {
                s.navigate_to(ActiveScreen::OcrPanel);
                return true;
            }
            Key::Command('c' | 'C') if ev.mods.shift => {
                match s.screen {
                    ActiveScreen::TranslatorMini => s.trigger_copy_mini(),
                    ActiveScreen::OcrPanel => s.trigger_copy_ocr(),
                    ActiveScreen::Settings(_) => {}
                }
                return true;
            }
            _ => {}
        }
    }

    false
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

    rune::run(AppSpec::<SlexAppState> {
        min_size: Some((540.0, 420.0)),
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
        on_key: Some(on_key),
        ..AppSpec::new("Slex", (640.0, 460.0), SlexAppState::new, view)
    });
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
        ProviderDescriptor, RequestId, TriggerSource,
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
        let dir = std::env::temp_dir().join(format!(
            "slex-ui-test-{}-{}",
            std::process::id(),
            name
        ));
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
        let mut fail_st =
            SlexAppState::from_config_and_platform(temp_config_path("clipboard-fail"), stub_platform);
        fail_st.load_stitch_demo_fixture();
        fail_st.trigger_copy_mini();
        assert!(!fail_st.copied_feedback);
        assert!(fail_st.status_notice.is_some());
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
        st.last_submitted_text = "Hello".into();
        st.translation_phase = crate::state::TranslationPhase::Submitting;
        let req = RequestId(7);
        assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
            request_id: req,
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

        // Step 2: Run OCR B in OCR panel
        st.navigate_to(ActiveScreen::OcrPanel);
        st.import_clipboard_image_for_ocr();
        pump_until(&mut st, |s| {
            let eng = s.active_ocr_engine().unwrap();
            !eng.recognized_text.is_empty() && eng.translated_text.contains("OCR Text B")
        });

        // P0-A: Mini's input A and translation A must remain completely intact!
        assert_eq!(st.source_input.text, "Mini Text A");
        assert_eq!(st.active_provider().unwrap().translation, mini_a_translation);

        // P0-B: Starting Mini translation while OCR is running must immediately clear ocr_session.running.
        st.ocr_session.running = true;
        st.trigger_translate();
        assert!(!st.ocr_session.running);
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
        st.navigate_to(ActiveScreen::OcrPanel);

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
    fn closed_loop_navigation_works_across_mini_ocr_and_settings() {
        let env = Env {
            system_dark: false,
            scale: 2.0,
        };
        let (st, _mock) = mock_platform_state("nav-loop");
        let mut rt = Runtime::new(st, view, (1000.0, 680.0), env);
        rt.frame(0.0);

        assert_eq!(rt.state.screen, ActiveScreen::TranslatorMini);
        tap_key(&mut rt, "mini-open-ocr");
        assert_eq!(rt.state.screen, ActiveScreen::OcrPanel);

        tap_key(&mut rt, "ocr-back");
        assert_eq!(rt.state.screen, ActiveScreen::TranslatorMini);

        tap_key(&mut rt, "mini-open-settings");
        assert_eq!(rt.state.screen, ActiveScreen::Settings(SettingsTab::General));

        tap_key(&mut rt, "settings-tab-sources");
        assert_eq!(rt.state.screen, ActiveScreen::Settings(SettingsTab::Sources));

        tap_key(&mut rt, "settings-back");
        assert_eq!(rt.state.screen, ActiveScreen::TranslatorMini);

        // Also test OCR silent-copy mode routing (only accepted when OCR session is running)
        rt.state.ocr_session.running = true;
        rt.state.apply_backend_event(BackendEvent::OcrCompleted {
            request_id: RequestId(99),
            text: "Silent OCR".into(),
            latency_ms: 12,
            mode: OcrMode::SilentCopyToClipboard,
        });
        assert!(rt.state.ocr_copied_feedback);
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
        st.last_submitted_text = "Hello".into();
        st.translation_phase = crate::state::TranslationPhase::Submitting;
        assert!(!st.apply_backend_event(BackendEvent::TranslationStarted {
            request_id: RequestId(50),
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
        assert_eq!(st.translation_phase, crate::state::TranslationPhase::Submitting);
        assert!(st.active_request_id.is_none());

        // 3. P0-B: late OcrCompleted after cancel_pending_ocr MUST be rejected (no text or clipboard write).
        st.ocr_copied_feedback = false;
        assert!(!st.apply_backend_event(BackendEvent::OcrCompleted {
            request_id: RequestId(51),
            text: "Late OCR".into(),
            latency_ms: 10,
            mode: OcrMode::SilentCopyToClipboard,
        }));
        assert!(!st.ocr_copied_feedback);

        // 4. P1: cancelled partial streaming text cannot be copied or promoted by swap_languages.
        assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
            request_id: RequestId(60),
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

        // 5. Round-4 P0-A: newer same-text resubmit (#62) supersedes earlier (#61) even if #61 arrived first.
        st.last_submitted_text = "SameText".into();
        st.translation_phase = crate::state::TranslationPhase::Submitting;
        assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
            request_id: RequestId(61),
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
        assert_eq!(st.active_request_id, Some(RequestId(61)));
        assert!(st.apply_backend_event(BackendEvent::TranslationStarted {
            request_id: RequestId(62),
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
        st.ocr_session.running = true;
        st.ocr_session.request_id = Some(RequestId(70));
        assert!(st.apply_backend_event(BackendEvent::OcrCompleted {
            request_id: RequestId(70),
            text: "Midflight OCR".into(),
            latency_ms: 10,
            mode: OcrMode::TranslateAndShow,
        }));
        assert!(st.ocr_session.running);
    }
}
