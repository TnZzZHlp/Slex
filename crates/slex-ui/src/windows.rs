use rune::{Cx, El, Key, KeyEvent, SharedWindowSpec, Tx, WindowBackdrop, WindowOptions, el};

use crate::state::{ActiveScreen, NoticeTarget, SettingsTab, SlexAppState};
use crate::theme::SlexTheme;
use crate::views::ocr_panel::view_ocr_panel;
use crate::views::settings::view_settings;
use crate::views::translator_mini::view_translator_mini;

pub const WINDOW_KEY_MINI: &str = "main";
pub const WINDOW_KEY_OCR: &str = "ocr";
pub const WINDOW_KEY_SETTINGS: &str = "settings";

pub const MINI_DEFAULT_SIZE: (f32, f32) = (600.0, 420.0);
pub const MINI_MIN_SIZE: (f32, f32) = (460.0, 320.0);

pub const OCR_DEFAULT_SIZE: (f32, f32) = (840.0, 460.0);
pub const OCR_MIN_SIZE: (f32, f32) = (640.0, 360.0);

pub const SETTINGS_DEFAULT_SIZE: (f32, f32) = (920.0, 620.0);
pub const SETTINGS_MIN_SIZE: (f32, f32) = (760.0, 520.0);

/// Platform-appropriate system backdrop for translucent borderless windows.
/// macOS relies on per-element `SystemMaterial::Popover` vibrancy instead of `WindowBackdrop`.
pub const fn platform_window_backdrop() -> WindowBackdrop {
    if cfg!(target_os = "windows") {
        WindowBackdrop::Acrylic
    } else if cfg!(target_os = "linux") {
        WindowBackdrop::Blur
    } else {
        WindowBackdrop::None
    }
}

/// Shared borderless, transparent window options used across Translator, OCR, and Settings windows.
pub fn borderless_window_options(always_on_top: bool, min_size: (f32, f32)) -> WindowOptions {
    WindowOptions::default()
        .borderless(true)
        .transparent(true)
        .always_on_top(always_on_top)
        .resizable(true)
        .min_size(min_size)
        .windows(|w| w.undecorated_shadow(true))
        .macos(|m| m.shadow(true))
}

fn wrap_layers(body: El, layer: Vec<El>) -> El {
    if layer.is_empty() {
        return body;
    }
    let mut root = el().w_full().h_full().child(body);
    for overlay in layer {
        root = root.child(overlay);
    }
    root
}

/// Primary window view: renders Translator Mini in production, or dispatches `--scene` fixtures.
pub fn view_mini_window(s: &SlexAppState, cx: &mut Cx<SlexAppState>) -> El {
    let dark = s.is_dark(cx.system_dark());
    let t = SlexTheme::for_mode_alpha(dark, !s.is_demo_scene, s.window_opacity_alpha());
    let mut layer = Vec::new();

    let body = if s.is_demo_scene {
        match s.screen {
            ActiveScreen::TranslatorMini => view_translator_mini(s, &t, &mut layer),
            ActiveScreen::OcrPanel => view_ocr_panel(s, &t, &mut layer),
            ActiveScreen::Settings(tab) => view_settings(s, tab, &t, &mut layer),
        }
    } else {
        view_translator_mini(s, &t, &mut layer)
    };

    wrap_layers(body, layer)
}

/// Secondary independent window view: OCR Panel.
pub fn view_ocr_window(s: &SlexAppState, cx: &mut Cx<SlexAppState>) -> El {
    let dark = s.is_dark(cx.system_dark());
    let t = SlexTheme::for_mode_alpha(dark, true, s.window_opacity_alpha());
    let mut layer = Vec::new();
    let body = view_ocr_panel(s, &t, &mut layer);
    wrap_layers(body, layer)
}

/// Secondary independent window view: Settings Center.
pub fn view_settings_window(s: &SlexAppState, cx: &mut Cx<SlexAppState>) -> El {
    let dark = s.is_dark(cx.system_dark());
    let t = SlexTheme::for_mode_alpha(dark, true, s.window_opacity_alpha());
    let mut layer = Vec::new();
    let body = view_settings(s, s.settings_tab, &t, &mut layer);
    wrap_layers(body, layer)
}

/// Opens the independent OCR window, or focuses it if already open.
pub fn open_ocr_window(s: &mut SlexAppState, tx: &mut Tx) {
    s.ocr_dropdown = None;
    s.ocr_popover_open = false;

    if let Some(handle) = &s.ocr_window
        && !handle.is_closed()
    {
        handle.open();
        tx.focus_window(WINDOW_KEY_OCR);
        return;
    }

    let handle = tx.open_shared_window(build_ocr_window_spec(s.ocr_pinned));
    s.ocr_window = Some(handle);
}

/// Opens the independent Settings window on `tab`, or switches tab & focuses it if already open.
pub fn open_settings_window(s: &mut SlexAppState, tab: SettingsTab, tx: &mut Tx) {
    s.settings_tab = tab;
    s.settings_dropdown = None;

    if let Some(handle) = &s.settings_window
        && !handle.is_closed()
    {
        handle.open();
        tx.focus_window(WINDOW_KEY_SETTINGS);
        return;
    }

    let handle = tx.open_shared_window(build_settings_window_spec());
    s.settings_window = Some(handle);
}

/// Brings the primary Translator Mini window to front (opening/showing if hidden).
pub fn focus_mini_window(s: &mut SlexAppState, tx: &mut Tx) {
    if let Some(handle) = &s.mini_window
        && !handle.is_closed()
    {
        handle.open();
    } else if let Some(app) = &s.app_handle {
        app.open();
    }
    tx.focus_window(WINDOW_KEY_MINI);
}

/// Key handler for the Translator Mini window.
pub fn on_key_mini(s: &mut SlexAppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        if s.sources_popover_open || s.mini_dropdown.is_some() {
            s.sources_popover_open = false;
            s.mini_dropdown = None;
            return true;
        }
        if !s.is_demo_scene
            && s.has_global_recovery_entry
            && !s.mini_pinned
            && let Some(w) = &s.mini_window
        {
            w.hide();
            return true;
        }
        return false;
    }

    if ev.mods.cmd {
        match &ev.key {
            Key::Command(ch) if ('1'..='9').contains(ch) => {
                let idx = (*ch as usize) - ('1' as usize);
                s.select_enabled_provider_index(idx);
                return true;
            }
            Key::Command('p' | 'P') => {
                s.toggle_mini_pinned();
                return true;
            }
            Key::Command(',') => {
                open_settings_window(s, SettingsTab::General, tx);
                return true;
            }
            Key::Command('o' | 'O') if ev.mods.shift => {
                open_ocr_window(s, tx);
                return true;
            }
            Key::Command('c' | 'C') if ev.mods.shift => {
                s.trigger_copy_mini();
                return true;
            }
            _ => {}
        }
    }

    false
}

/// Key handler for the independent OCR window.
pub fn on_key_ocr(s: &mut SlexAppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        if s.ocr_popover_open || s.ocr_dropdown.is_some() {
            s.ocr_popover_open = false;
            s.ocr_dropdown = None;
            return true;
        }
        tx.close_window();
        return true;
    }

    if ev.mods.cmd {
        match &ev.key {
            Key::Command(ch) if ('1'..='9').contains(ch) => {
                let idx = (*ch as usize) - ('1' as usize);
                s.select_ocr_engine(idx);
                return true;
            }
            Key::Command('p' | 'P') => {
                s.toggle_ocr_pinned();
                return true;
            }
            Key::Command(',') => {
                open_settings_window(s, SettingsTab::Ocr, tx);
                return true;
            }
            Key::Command('c' | 'C') if ev.mods.shift => {
                s.trigger_copy_ocr();
                return true;
            }
            Key::Command('w' | 'W') => {
                tx.close_window();
                return true;
            }
            _ => {}
        }
    }

    false
}

/// Key handler for the independent Settings window.
pub fn on_key_settings(s: &mut SlexAppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        if s.settings_dropdown.is_some() {
            s.settings_dropdown = None;
            return true;
        }
        tx.close_window();
        return true;
    }

    if ev.mods.cmd {
        match &ev.key {
            Key::Command('s' | 'S') => {
                s.save_config();
                return true;
            }
            Key::Command('w' | 'W') => {
                tx.close_window();
                return true;
            }
            _ => {}
        }
    }

    false
}

pub fn build_ocr_window_spec(always_on_top: bool) -> SharedWindowSpec<SlexAppState> {
    SharedWindowSpec::new(
        WINDOW_KEY_OCR,
        "Slex OCR",
        OCR_DEFAULT_SIZE,
        view_ocr_window,
    )
    .min_size(OCR_MIN_SIZE)
    .options(borderless_window_options(always_on_top, OCR_MIN_SIZE))
    .window_backdrop(platform_window_backdrop())
    .on_key(on_key_ocr)
    .on_close(|s, _| {
        // Guard against a stale close callback clobbering a newly reopened OCR window handle.
        if s.ocr_window
            .as_ref()
            .is_some_and(rune::WindowHandle::is_closed)
        {
            s.ocr_window = None;
            s.ocr_popover_open = false;
            s.ocr_dropdown = None;
            if s.ocr_session.running {
                s.cancel_pending_ocr();
                let _ =
                    s.send_backend_cmd_to(slex_core::BackendCommand::CancelOcr, NoticeTarget::Ocr);
            }
        }
    })
}

pub fn build_settings_window_spec() -> SharedWindowSpec<SlexAppState> {
    SharedWindowSpec::new(
        WINDOW_KEY_SETTINGS,
        "Slex 设置",
        SETTINGS_DEFAULT_SIZE,
        view_settings_window,
    )
    .min_size(SETTINGS_MIN_SIZE)
    .options(borderless_window_options(false, SETTINGS_MIN_SIZE))
    .window_backdrop(platform_window_backdrop())
    .on_key(on_key_settings)
    .on_close(|s, _| {
        if s.settings_window
            .as_ref()
            .is_some_and(rune::WindowHandle::is_closed)
        {
            s.settings_window = None;
            s.settings_dropdown = None;
        }
    })
}
