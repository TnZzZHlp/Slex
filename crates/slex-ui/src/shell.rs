use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use rune::{
    AppHandle, Shortcut, ShortcutError, ShortcutId, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec,
    Tx,
};
use slex_core::{OcrMode, TriggerSource};

use crate::state::{SettingsTab, SlexAppState};
use crate::windows;

pub const TRAY_MENU_OPEN_MINI: &str = "open_mini";
pub const TRAY_MENU_SELECTION: &str = "translate_selection";
pub const TRAY_MENU_OCR: &str = "open_ocr";
pub const TRAY_MENU_SETTINGS: &str = "open_settings";
pub const TRAY_MENU_QUIT: &str = "quit";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellLifecycle {
    Uninitialized,
    Running,
    ShuttingDown,
}

#[derive(Clone, Debug)]
pub struct RegisteredHotkeySlot {
    pub accel: String,
    pub id: ShortcutId,
}

#[derive(Clone, Debug, Default)]
pub struct RegisteredHotkeys {
    pub toggle_mini: Option<RegisteredHotkeySlot>,
    pub selection: Option<RegisteredHotkeySlot>,
    pub ocr_translate: Option<RegisteredHotkeySlot>,
    pub ocr_silent: Option<RegisteredHotkeySlot>,
}

impl RegisteredHotkeys {
    /// Only the dedicated toggle-mini shortcut is guaranteed to recover a hidden Mini window.
    pub const fn can_recover_mini(&self) -> bool {
        self.toggle_mini.is_some()
    }

    pub fn unregister_all(&mut self, app: &AppHandle<SlexAppState>) {
        for slot in [
            self.toggle_mini.take(),
            self.selection.take(),
            self.ocr_translate.take(),
            self.ocr_silent.take(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = app.unregister_shortcut(slot.id);
        }
    }
}

/// Generates a crisp 32×32 monochrome RGBA tray icon ("S" inside a rounded square).
pub fn build_slex_tray_icon() -> TrayIcon {
    const SIZE: u32 = 32;
    #[rustfmt::skip]
    const S_GLYPH: [&str; 9] = [
        ".#####.",
        "##...##",
        "##.....",
        ".#####.",
        ".....##",
        ".....##",
        "##...##",
        ".#####.",
        ".......",
    ];
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];

    let set_px = |buf: &mut [u8], x: u32, y: u32, alpha: u8| {
        if x < SIZE && y < SIZE {
            let idx = ((y * SIZE + x) * 4) as usize;
            buf[idx] = 0xFF;
            buf[idx + 1] = 0xFF;
            buf[idx + 2] = 0xFF;
            buf[idx + 3] = alpha;
        }
    };

    // Draw rounded square frame (2..30) with cutout "S" glyph in the center
    for y in 2u32..30 {
        for x in 2u32..30 {
            let corner_dx = if x < 8 { 8 - x } else { x.saturating_sub(23) };
            let corner_dy = if y < 8 { 8 - y } else { y.saturating_sub(23) };
            if corner_dx * corner_dx + corner_dy * corner_dy <= 36 {
                set_px(&mut pixels, x, y, 240);
            }
        }
    }

    // Carve an "S" glyph into the badge (7x9 bitmap scaled 2x -> 14x18 centered at x=9..23, y=8..26)
    for (gy, row_str) in S_GLYPH.iter().enumerate() {
        let gy_u32 = u32::try_from(gy).unwrap_or(0);
        for (gx, ch) in row_str.chars().enumerate() {
            if ch == '#' {
                let gx_u32 = u32::try_from(gx).unwrap_or(0);
                let bx = 9 + gx_u32 * 2;
                let by = 8 + gy_u32 * 2;
                for dy in 0..2 {
                    for dx in 0..2 {
                        set_px(&mut pixels, bx + dx, by + dy, 0);
                    }
                }
            }
        }
    }

    TrayIcon::rgba(SIZE, SIZE, pixels).template(true)
}

pub fn build_tray_menu() -> Vec<TrayItem> {
    vec![
        TrayItem::Action {
            id: TRAY_MENU_OPEN_MINI.into(),
            label: "打开翻译小窗".into(),
            enabled: true,
        },
        TrayItem::Action {
            id: TRAY_MENU_SELECTION.into(),
            label: "划词翻译".into(),
            enabled: true,
        },
        TrayItem::Action {
            id: TRAY_MENU_OCR.into(),
            label: "截图 OCR 识别".into(),
            enabled: true,
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: TRAY_MENU_SETTINGS.into(),
            label: "设置...".into(),
            enabled: true,
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: TRAY_MENU_QUIT.into(),
            label: "退出 Slex".into(),
            enabled: true,
        },
    ]
}

/// Spawns the OS system tray icon and wires activation / menu events to `app_handle`.
pub fn spawn_tray(app_handle: AppHandle<SlexAppState>) -> Result<Tray, rune::TrayError> {
    let spec = TraySpec::new("slex", "Slex", build_slex_tray_icon())
        .tooltip("Slex · 轻量桌面翻译与 OCR")
        .menu(build_tray_menu());

    Tray::new(spec, move |event| {
        let handle = app_handle.clone();
        match event {
            TrayEvent::Activate { token } => {
                handle.update(move |s, tx| toggle_or_show_mini_with_token(s, tx, token));
            }
            TrayEvent::Menu(id) => match id.as_str() {
                TRAY_MENU_OPEN_MINI => {
                    handle.update(|s, tx| {
                        windows::focus_mini_window(s, tx);
                        tx.focus_when_shown("mini-source-input", false);
                    });
                }
                TRAY_MENU_SELECTION => {
                    handle.update(trigger_selection_capture_async);
                }
                TRAY_MENU_OCR => {
                    handle.update(|s, tx| {
                        s.start_region_capture(OcrMode::TranslateAndShow, tx);
                    });
                }
                TRAY_MENU_SETTINGS => {
                    handle.update(|s, tx| {
                        windows::open_settings_window(s, SettingsTab::General, tx);
                    });
                }
                TRAY_MENU_QUIT => {
                    handle.quit();
                }
                _ => {}
            },
            TrayEvent::HostChanged(shown) => {
                handle.update(move |s, _| {
                    s.tray_host_shown = Some(shown);
                    s.recompute_global_recovery_entry();
                });
            }
            _ => {}
        }
    })
}

/// Toggles the Mini window visibility when recoverable, or brings it to front and focuses input.
pub fn toggle_or_show_mini_with_token(
    s: &mut SlexAppState,
    tx: &mut Tx,
    activation_token: Option<String>,
) {
    let is_visible = s.app_handle.as_ref().is_some_and(AppHandle::is_visible);
    if is_visible && s.mini_focused && s.has_global_recovery_entry {
        if let Some(w) = &s.mini_window {
            w.hide();
        }
        return;
    }

    let token = activation_token.or_else(|| tx.activation_token().map(str::to_string));
    if let Some(tok) = token
        && let Some(app) = &s.app_handle
    {
        app.activate(tok);
    } else {
        windows::focus_mini_window(s, tx);
    }
    tx.focus_when_shown("mini-source-input", false);
}

/// Runs platform selection capture (`Ctrl+C`/`Cmd+C` + clipboard restore) off the UI thread,
/// with full panic and spawn-error recovery so `selection_capture_in_flight` can never wedge.
pub fn trigger_selection_capture_async(s: &mut SlexAppState, tx: &mut Tx) {
    if s.selection_capture_in_flight {
        return;
    }

    let clipboard = Arc::clone(&s.platform.clipboard);
    let activation_token = tx.activation_token().map(str::to_string);

    let Some(app_handle) = s.app_handle.clone() else {
        // Headless / test fallback without AppHandle: run synchronously against mock platform.
        s.selection_capture_in_flight = true;
        let result = clipboard.capture_selection();
        s.selection_capture_in_flight = false;
        finish_selection_capture(s, tx, result, activation_token);
        return;
    };

    s.selection_capture_in_flight = true;

    let token_for_thread = activation_token.clone();
    let spawn_res = std::thread::Builder::new()
        .name("slex-selection-capture".into())
        .spawn(move || {
            let captured = catch_unwind(AssertUnwindSafe(|| clipboard.capture_selection()));
            app_handle.update(move |st, tx| {
                st.selection_capture_in_flight = false;
                if let Ok(result) = captured {
                    finish_selection_capture(st, tx, result, token_for_thread);
                } else {
                    st.mini_notice = Some("划词取词发生内部异常，请重试".into());
                    activate_mini_with_token(st, tx, token_for_thread);
                }
            });
        });

    if let Err(e) = spawn_res {
        s.selection_capture_in_flight = false;
        s.mini_notice = Some(format!("划词取词线程启动失败：{e}"));
        activate_mini_with_token(s, tx, activation_token);
    }
}

fn activate_mini_with_token(s: &mut SlexAppState, tx: &mut Tx, token: Option<String>) {
    if let Some(tok) = token
        && let Some(app) = &s.app_handle
    {
        app.activate(tok);
    } else {
        windows::focus_mini_window(s, tx);
    }
}

fn finish_selection_capture(
    s: &mut SlexAppState,
    tx: &mut Tx,
    result: slex_platform::PlatformResult<Option<String>>,
    activation_token: Option<String>,
) {
    match result {
        Ok(Some(text)) if !text.trim().is_empty() => {
            s.source_input = rune::TextEdit::new(text);
            s.trigger_translate_with_source(TriggerSource::SelectionCapture);
            activate_mini_with_token(s, tx, activation_token);
        }
        Ok(_) => {
            s.mini_notice = Some("未检测到选中的文本".into());
            activate_mini_with_token(s, tx, activation_token);
        }
        Err(e) => {
            s.mini_notice = Some(format!("划词取词失败：{e}"));
            activate_mini_with_token(s, tx, activation_token);
        }
    }
}

fn should_suppress_hotkey(s: &SlexAppState, action: &str) -> bool {
    if !s.disable_hotkeys_in_fullscreen {
        return false;
    }
    if s.platform.fullscreen.is_foreground_fullscreen() {
        tracing::debug!(
            action,
            "suppressed global hotkey because foreground window is fullscreen"
        );
        return true;
    }
    false
}

pub fn on_hotkey_toggle_mini(s: &mut SlexAppState, tx: &mut Tx) {
    if should_suppress_hotkey(s, "toggle_mini") {
        return;
    }
    toggle_or_show_mini_with_token(s, tx, None);
}

pub fn on_hotkey_translate_selection(s: &mut SlexAppState, tx: &mut Tx) {
    if should_suppress_hotkey(s, "translate_selection") {
        return;
    }
    trigger_selection_capture_async(s, tx);
}

pub fn on_hotkey_ocr_translate(s: &mut SlexAppState, tx: &mut Tx) {
    if should_suppress_hotkey(s, "ocr_translate") {
        return;
    }
    s.start_region_capture(OcrMode::TranslateAndShow, tx);
}

pub fn on_hotkey_ocr_silent(s: &mut SlexAppState, tx: &mut Tx) {
    if should_suppress_hotkey(s, "ocr_silent") {
        return;
    }
    s.start_region_capture(OcrMode::SilentCopyToClipboard, tx);
}

type HotkeyHandler = fn(&mut SlexAppState, &mut Tx);

/// Two-phase incremental hotkey synchronization:
/// 1. Parse & deduplicate all target bindings before touching live registrations.
/// 2. Phase 1: Unregister all slots whose binding is changing or being cleared (freeing accelerators
///    before cross-slot moves/swaps, while keeping unchanged slots untouched).
/// 3. Phase 2: Register all target bindings for changed slots, rolling back any failed slot to its
///    previous binding when still available.
pub fn sync_runtime_hotkeys(
    app: &AppHandle<SlexAppState>,
    current: &mut RegisteredHotkeys,
    hotkeys: &slex_core::config::HotkeyConfig,
) -> Vec<String> {
    let raw_specs: [(&str, &str, &str, HotkeyHandler); 4] = [
        (
            hotkeys.translate_input.trim(),
            "slex.translate_input",
            "呼出 / 隐藏翻译小窗",
            on_hotkey_toggle_mini,
        ),
        (
            hotkeys.translate_selection.trim(),
            "slex.translate_selection",
            "划词翻译",
            on_hotkey_translate_selection,
        ),
        (
            hotkeys.ocr_translate.trim(),
            "slex.ocr_translate",
            "截图 OCR 识别并翻译",
            on_hotkey_ocr_translate,
        ),
        (
            hotkeys.ocr_silent_copy.trim(),
            "slex.ocr_silent_copy",
            "静默截图 OCR 复制",
            on_hotkey_ocr_silent,
        ),
    ];

    let mut errors = Vec::new();
    let mut seen = HashSet::new();
    let mut parsed: [Option<Shortcut>; 4] = [None, None, None, None];

    for (idx, (accel, _, desc, _)) in raw_specs.iter().enumerate() {
        if accel.is_empty() {
            continue;
        }
        match accel.parse::<Shortcut>() {
            Ok(sc) => {
                if seen.insert(sc.clone()) {
                    parsed[idx] = Some(sc);
                } else {
                    errors.push(format!("{desc} ({accel}): 与其他全局热键重复"));
                }
            }
            Err(e) => {
                errors.push(format!("{desc} ({accel}): {e}"));
            }
        }
    }

    let slots: [&mut Option<RegisteredHotkeySlot>; 4] = [
        &mut current.toggle_mini,
        &mut current.selection,
        &mut current.ocr_translate,
        &mut current.ocr_silent,
    ];

    // Phase 1: Unregister every slot that needs to change (either cleared or replaced by a valid new shortcut).
    let mut prev_released: [Option<RegisteredHotkeySlot>; 4] = [None, None, None, None];
    let mut needs_register = [false; 4];

    for i in 0..4 {
        let desired = raw_specs[i].0;
        let desc = raw_specs[i].2;
        if let Some(cur) = slots[i].as_ref()
            && cur.accel.eq_ignore_ascii_case(desired)
        {
            continue;
        }
        if desired.is_empty() {
            if let Some(cur) = slots[i].as_ref() {
                match app.unregister_shortcut(cur.id) {
                    Ok(()) | Err(ShortcutError::UnknownId) => {
                        *slots[i] = None;
                    }
                    Err(e) => {
                        errors.push(format!("{desc} 注销旧热键失败：{e}"));
                    }
                }
            }
            continue;
        }
        if parsed[i].is_none() {
            // Invalid or duplicate accelerator: preserve existing live binding.
            continue;
        }

        if let Some(cur) = slots[i].as_ref() {
            match app.unregister_shortcut(cur.id) {
                Ok(()) | Err(ShortcutError::UnknownId) => {
                    prev_released[i] = slots[i].take();
                    needs_register[i] = true;
                }
                Err(e) => {
                    errors.push(format!("{desc} 注销旧热键失败，保留原绑定：{e}"));
                }
            }
        } else {
            needs_register[i] = true;
        }
    }

    // Phase 2: Register all target bindings for slots that changed.
    let mut failed_indices = Vec::new();
    for i in 0..4 {
        if !needs_register[i] {
            continue;
        }
        let Some(new_shortcut) = parsed[i].clone() else {
            continue;
        };
        let (desired, id_name, desc, handler) = raw_specs[i];
        match app.register_shortcut_named(new_shortcut, id_name, desc, handler) {
            Ok(sid) => {
                *slots[i] = Some(RegisteredHotkeySlot {
                    accel: desired.to_string(),
                    id: sid,
                });
            }
            Err(e) => {
                errors.push(format!("{desc} ({desired}): {e}"));
                failed_indices.push(i);
            }
        }
    }

    // Rollback any failed slot to its previous binding if no other slot now occupies it.
    for i in failed_indices {
        let Some(old) = prev_released[i].take() else {
            continue;
        };
        let (_, id_name, desc, handler) = raw_specs[i];
        if let Ok(old_shortcut) = old.accel.parse::<Shortcut>()
            && let Ok(restored_id) =
                app.register_shortcut_named(old_shortcut, id_name, desc, handler)
        {
            *slots[i] = Some(RegisteredHotkeySlot {
                accel: old.accel,
                id: restored_id,
            });
        }
    }

    errors
}

/// Formats an accelerator string (e.g. `"Alt+Shift+S"`) into platform-native display keycaps.
pub fn format_hotkey_display(accel: &str) -> String {
    let parts: Vec<&str> = accel
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return "未设置".into();
    }

    let formatted: Vec<String> = parts
        .into_iter()
        .map(|part| {
            let lower = part.to_ascii_lowercase();
            if cfg!(target_os = "macos") {
                match lower.as_str() {
                    "alt" | "option" => "⌥".into(),
                    "ctrl" | "control" => "⌃".into(),
                    "shift" => "⇧".into(),
                    "cmd" | "command" | "super" | "meta" | "primary" => "⌘".into(),
                    _ => part.to_string(),
                }
            } else if cfg!(target_os = "windows") {
                match lower.as_str() {
                    "alt" | "option" => "Alt".into(),
                    "ctrl" | "control" | "primary" => "Ctrl".into(),
                    "shift" => "Shift".into(),
                    "cmd" | "command" | "super" | "meta" => "Win".into(),
                    _ => part.to_string(),
                }
            } else {
                match lower.as_str() {
                    "alt" | "option" => "Alt".into(),
                    "ctrl" | "control" | "primary" => "Ctrl".into(),
                    "shift" => "Shift".into(),
                    "cmd" | "command" | "super" | "meta" => "Super".into(),
                    _ => part.to_string(),
                }
            }
        })
        .collect();

    formatted.join(" + ")
}

/// Formats a window-local `Primary` (`Cmd` on macOS, `Ctrl` elsewhere) shortcut.
pub fn format_window_shortcut(shift: bool, key: &str) -> String {
    if cfg!(target_os = "macos") {
        if shift {
            format!("⌘ + ⇧ + {key}")
        } else {
            format!("⌘ + {key}")
        }
    } else if shift {
        format!("Ctrl + Shift + {key}")
    } else {
        format!("Ctrl + {key}")
    }
}
