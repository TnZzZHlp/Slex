#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

use rune::{App, AppSpec, Tx, Waker};
use slex_core::{BackendHandle, ConfigStore, LogLevel, default_cache_path_for_config};

use slex_ui::state::{ActiveScreen, SettingsTab, SlexAppState, ThemeMode};
use slex_ui::{logging, on_mini_close_request, poll, state, windows};

fn setup_backend(s: &mut SlexAppState, waker: Waker) {
    s.math_client.set_waker(waker.clone());
    if !s.is_demo_scene {
        s.init_updater(waker.clone());
    }
    let system_ocr = s.platform.core_ocr_engine(None);
    // Fail-closed privacy guard: when config failed to load, do NOT open or mutate SQLite
    // (because the user's real config may have had `cache.enabled = false`) AND mark the cache
    // backend explicitly unavailable so ClearCache/QueryCacheStats never fake success.
    let spawn_res = if let Some(load_err) = &s.config_load_error {
        let mut cfg = s.config.clone();
        cfg.cache.enabled = false;
        BackendHandle::spawn_with_cache_unavailable(
            cfg,
            Some(system_ocr),
            format!("配置文件加载失败，已禁止访问本地缓存（{load_err}）"),
            Some(waker),
        )
    } else if s.is_demo_scene {
        BackendHandle::spawn_with_cache(s.config.clone(), Some(system_ocr), None, Some(waker))
    } else {
        let cache_path = default_cache_path_for_config(&s.config_path);
        BackendHandle::spawn_with_cache(
            s.config.clone(),
            Some(system_ocr),
            Some(cache_path),
            Some(waker),
        )
    };
    match spawn_res
    {
        Ok(handle) => {
            s.backend = Some(handle);
            s.request_paddle_model_status();
            s.maybe_trigger_startup_webdav_pull();
        }
        Err(e) => {
            tracing::error!("failed to spawn slex-core backend: {e}");
            s.global_notice = Some(format!("后端初始化失败：{e}"));
        }
    }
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

fn on_app_quit(s: &mut SlexAppState, _tx: &mut Tx) {
    s.flush_pending_auto_save_on_quit();
    s.flush_window_placements_to_disk();
    s.shutdown_updater();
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
    if let Some(code) = slex_ui::updater::handle_early_cli_flags() {
        std::process::exit(code);
    }

    // On `x86_64-pc-windows-gnu` (MinGW PE/COFF), Rune's `.init_array` pre-main ctor does not
    // execute; explicitly initializing Rune's hook bootstraps ensures paint/a11y/tooling hooks
    // are always registered before `rune::run`.
    rune::ensure_el_hooks();

    let config_path = state::default_config_path();
    let initial_cfg = ConfigStore::load_or_default(&config_path).ok();
    let initial_log_level = initial_cfg
        .as_ref()
        .map_or(LogLevel::Info, |cfg| cfg.ui.log_level);
    let saved_mini_placement = initial_cfg.as_ref().and_then(|cfg| cfg.ui.mini_window);
    logging::init_logging(&config_path, initial_log_level);
    slex_ui::icons::install_app_icon();

    let is_scene_mode = std::env::args().any(|a| a == "--scene");

    let initial_mini_size = if is_scene_mode {
        windows::MINI_DEFAULT_SIZE
    } else {
        windows::MINI_COMPACT_DEFAULT_SIZE
    };
    let initial_mini_min_size = if is_scene_mode {
        windows::MINI_MIN_SIZE
    } else {
        windows::MINI_COMPACT_MIN_SIZE
    };

    let spec = AppSpec::<SlexAppState> {
        min_size: Some(initial_mini_min_size),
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
            initial_mini_size,
            SlexAppState::new,
            windows::view_mini_window,
        )
    };

    let mut app = App::new(spec)
        .keep_running()
        .window_options(windows::borderless_window_options(
            true,
            initial_mini_min_size,
        ))
        .window_backdrop(windows::platform_window_backdrop())
        .on_focus(on_mini_focus)
        .on_placement(windows::on_placement_mini)
        .on_close_request(on_mini_close_request)
        .on_quit(on_app_quit)
        .on_reopen(on_app_reopen);

    // Production launch starts directly in the system tray without popping up a window.
    if !is_scene_mode {
        if let Some(saved) = saved_mini_placement {
            app = app.window_placement(windows::to_rune_compact_mini_placement(&saved));
        }
        app = app.windowless();
    }

    let app_handle = app.handle();
    if !is_scene_mode {
        let startup_handle = app_handle.clone();
        app_handle.update(move |s, _| {
            s.app_handle = Some(startup_handle.clone());
            s.init_desktop_shell_once();
            // Safety fallback: if neither tray nor toggle hotkey is available, open Mini so the
            // user is never stranded with an unreachable background process.
            if !s.has_global_recovery_entry {
                startup_handle.open();
            }
        });
    }

    let app = app.on_window(move |window| {
        let win = window.clone();
        let handle = app_handle.clone();
        app_handle.update(move |s, _| {
            win.set_always_on_top(s.mini_pinned);
            s.mini_window = Some(win);
            s.app_handle = Some(handle);
            s.sync_mini_window_height(true);
            s.init_desktop_shell_once();
        });
    });

    app.run();
}
