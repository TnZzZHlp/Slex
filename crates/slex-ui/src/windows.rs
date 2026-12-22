use rune::{
    Color, Cx, Drag, El, Key, KeyEvent, Phase, ResizeEdge, SharedWindowSpec, SurfaceFit, Tx,
    WindowBackdrop, WindowOptions, WindowPlacement, col, el, row, text,
};
use slex_core::{Rect, SavedWindowPlacement};

use crate::state::{ActiveScreen, NoticeTarget, SettingsTab, SlexAppState, WindowSlot};
use crate::theme::SlexTheme;
use crate::views::ocr_panel::view_ocr_panel;
use crate::views::settings::view_settings;
use crate::views::translator_mini::view_translator_mini;

pub const WINDOW_KEY_MINI: &str = "main";
pub const WINDOW_KEY_OCR: &str = "ocr";
pub const WINDOW_KEY_SETTINGS: &str = "settings";
pub const WINDOW_KEY_CAPTURE: &str = "capture";

pub const MINI_DEFAULT_SIZE: (f32, f32) = (600.0, 420.0);
pub const MINI_MIN_SIZE: (f32, f32) = (460.0, 320.0);
pub const MINI_COMPACT_HEIGHT: f32 = 200.0;
pub const MINI_COMPACT_DEFAULT_SIZE: (f32, f32) = (MINI_DEFAULT_SIZE.0, MINI_COMPACT_HEIGHT);
pub const MINI_COMPACT_MIN_SIZE: (f32, f32) = (MINI_MIN_SIZE.0, 176.0);

pub const OCR_DEFAULT_SIZE: (f32, f32) = (840.0, 460.0);
pub const OCR_MIN_SIZE: (f32, f32) = (700.0, 360.0);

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

/// Whether per-element `El::system_material` should be attached on the window card.
///
/// On Windows/Linux the window-level `WindowBackdrop` (Acrylic/Blur) already provides native
/// translucency; stacking a second `WinRT` `SystemMaterial` layer on top of DWM Acrylic causes
/// composition flicker when overlays mount or animate.
pub const fn uses_element_system_material() -> bool {
    matches!(platform_window_backdrop(), WindowBackdrop::None)
}

/// Whether production borderless windows should draw their own rounded outer border/clip.
///
/// On Windows 11, `undecorated_shadow(true)` with `WindowBackdrop::Acrylic` already applies
/// native DWM rounded corners (8 px) and a 1 px window border; adding a second 12 px rounded
/// border inside the client rect causes double top borders and mismatched corner arcs.
pub const fn uses_custom_window_frame() -> bool {
    !cfg!(target_os = "windows")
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

/// Converts a live Rune `WindowPlacement` into a persisted `SavedWindowPlacement`.
/// Returns `None` when the window is minimized without a valid restore frame or has zero size.
pub fn from_rune_placement(p: &WindowPlacement) -> Option<SavedWindowPlacement> {
    let (pos, size) = if p.maximized || p.minimized {
        p.restore?
    } else {
        (p.position, p.content_size)
    };
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    let scale = if p.scale.is_finite() && p.scale > 0.0 {
        p.scale
    } else {
        1.0
    };
    Some(SavedWindowPlacement {
        x: pos.0,
        y: pos.1,
        width: size.0,
        height: size.1,
        scale,
        maximized: p.maximized,
    })
}

/// Converts a persisted `SavedWindowPlacement` back into a Rune `WindowPlacement`,
/// clamping the restored size to at least `min_logical` at the saved display scale.
pub fn to_rune_placement(
    saved: &SavedWindowPlacement,
    min_logical: (f32, f32),
) -> WindowPlacement {
    let scale = if saved.scale.is_finite() && saved.scale > 0.0 {
        saved.scale
    } else {
        1.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let min_w = (f64::from(min_logical.0) * scale).ceil().max(1.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let min_h = (f64::from(min_logical.1) * scale).ceil().max(1.0) as u32;
    let width = saved.width.max(min_w);
    let height = saved.height.max(min_h);
    WindowPlacement {
        position: (saved.x, saved.y),
        content_position: (saved.x, saved.y),
        content_size: (width, height),
        scale,
        maximized: saved.maximized,
        minimized: false,
        full_screen: false,
        restore: saved
            .maximized
            .then_some(((saved.x, saved.y), (width, height))),
        display: None,
        work_area: None,
    }
}

/// Converts a persisted `SavedWindowPlacement` into a compact startup `WindowPlacement`
/// (preserving saved x, y, width, and display scale while using `MINI_COMPACT_HEIGHT`).
pub fn to_rune_compact_mini_placement(saved: &SavedWindowPlacement) -> WindowPlacement {
    let mut placement = to_rune_placement(saved, MINI_COMPACT_MIN_SIZE);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let compact_h = (f64::from(MINI_COMPACT_HEIGHT) * placement.scale)
        .ceil()
        .max(1.0) as u32;
    placement.content_size.1 = compact_h;
    placement.maximized = false;
    placement.restore = None;
    placement
}

pub fn on_placement_mini(s: &mut SlexAppState, p: WindowPlacement, tx: &mut Tx) -> bool {
    if let Some(saved) = from_rune_placement(&p) {
        s.record_window_placement(WindowSlot::Mini, saved, tx);
    }
    false
}

pub fn on_placement_ocr(s: &mut SlexAppState, p: WindowPlacement, tx: &mut Tx) -> bool {
    if let Some(saved) = from_rune_placement(&p) {
        s.record_window_placement(WindowSlot::Ocr, saved, tx);
    }
    false
}

pub fn on_placement_settings(s: &mut SlexAppState, p: WindowPlacement, tx: &mut Tx) -> bool {
    if let Some(saved) = from_rune_placement(&p) {
        s.record_window_placement(WindowSlot::Settings, saved, tx);
    }
    false
}

/// Invisible perimeter hit bands (4 sides + 4 corner L-arms) enabling OS-native border drag
/// resizing (width, height, and diagonals) on borderless windows.
fn window_resize_handles() -> El {
    const EDGE: f32 = 5.0;
    const TOP_EDGE: f32 = 4.0;
    const CORNER: f32 = 12.0;

    let near = Some(0.0);
    let inset = Some(CORNER);

    let band = |key: &'static str,
                edge: ResizeEdge,
                [left, top, right, bottom]: [Option<f32>; 4],
                (w, h): (Option<f32>, Option<f32>)| {
        let mut part = el()
            .key(key)
            .pin(left, top, right, bottom)
            .window_resize(edge)
            .a11y_hidden();
        if let Some(w) = w {
            part = part.w(w);
        }
        if let Some(h) = h {
            part = part.h(h);
        }
        part
    };

    el().key("window-resize-edges")
        .pin(near, near, near, near)
        .children([
            // 4 edges
            band("resize-n", ResizeEdge::North, [inset, near, inset, None], (None, Some(TOP_EDGE))),
            band("resize-s", ResizeEdge::South, [inset, None, inset, near], (None, Some(EDGE))),
            band("resize-w", ResizeEdge::West, [near, inset, None, inset], (Some(EDGE), None)),
            band("resize-e", ResizeEdge::East, [None, inset, near, inset], (Some(EDGE), None)),
            // 4 corners (two thin L-arms each so inner controls stay unobstructed)
            band("resize-nw-x", ResizeEdge::NorthWest, [near, near, None, None], (Some(CORNER), Some(TOP_EDGE))),
            band("resize-nw-y", ResizeEdge::NorthWest, [near, near, None, None], (Some(EDGE), Some(CORNER))),
            band("resize-ne-x", ResizeEdge::NorthEast, [None, near, near, None], (Some(CORNER), Some(TOP_EDGE))),
            band("resize-ne-y", ResizeEdge::NorthEast, [None, near, near, None], (Some(EDGE), Some(CORNER))),
            band("resize-sw-x", ResizeEdge::SouthWest, [near, None, None, near], (Some(CORNER), Some(EDGE))),
            band("resize-sw-y", ResizeEdge::SouthWest, [near, None, None, near], (Some(EDGE), Some(CORNER))),
            band("resize-se-x", ResizeEdge::SouthEast, [None, None, near, near], (Some(CORNER), Some(EDGE))),
            band("resize-se-y", ResizeEdge::SouthEast, [None, None, near, near], (Some(EDGE), Some(CORNER))),
        ])
}

/// Always wraps `body` in a stable, keyed root container so opening or closing dropdown/popover
/// overlays never changes the root element identity or remounts the entire window tree.
fn wrap_layers(body: El, layer: Vec<El>, resizable: bool) -> El {
    let mut root = el().key("window-root").w_full().h_full().child(body);
    if resizable {
        root = root.child(window_resize_handles());
    }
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
            ActiveScreen::OcrPanel => view_ocr_panel(s, &t, dark, &mut layer),
            ActiveScreen::Settings(tab) => view_settings(s, tab, &t, &mut layer),
        }
    } else {
        view_translator_mini(s, &t, &mut layer)
    };

    wrap_layers(body, layer, !s.is_demo_scene)
}

/// Secondary independent window view: OCR Panel.
pub fn view_ocr_window(s: &SlexAppState, cx: &mut Cx<SlexAppState>) -> El {
    let dark = s.is_dark(cx.system_dark());
    let t = SlexTheme::for_mode_alpha(dark, true, s.window_opacity_alpha());
    let mut layer = Vec::new();
    let body = view_ocr_panel(s, &t, dark, &mut layer);
    wrap_layers(body, layer, true)
}

/// Secondary independent window view: Settings Center.
pub fn view_settings_window(s: &SlexAppState, cx: &mut Cx<SlexAppState>) -> El {
    let dark = s.is_dark(cx.system_dark());
    let t = SlexTheme::for_mode_alpha(dark, true, s.window_opacity_alpha());
    let mut layer = Vec::new();
    let body = view_settings(s, s.settings_tab, &t, &mut layer);
    wrap_layers(body, layer, true)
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

    let handle = tx.open_shared_window(build_ocr_window_spec(
        s.ocr_pinned,
        s.saved_ocr_placement.as_ref(),
    ));
    s.ocr_window = Some(handle);
}

/// Opens the independent Settings window on `tab`, or switches tab & focuses it if already open.
pub fn open_settings_window(s: &mut SlexAppState, tab: SettingsTab, tx: &mut Tx) {
    s.settings_tab = tab;
    s.settings_dropdown = None;
    if tab == SettingsTab::General {
        s.request_cache_stats();
        s.refresh_launch_at_login();
    }

    if let Some(handle) = &s.settings_window
        && !handle.is_closed()
    {
        handle.open();
        tx.focus_window(WINDOW_KEY_SETTINGS);
        return;
    }

    let handle = tx.open_shared_window(build_settings_window_spec(
        s.saved_settings_placement.as_ref(),
    ));
    s.settings_window = Some(handle);
}

/// Opens the fullscreen borderless region-capture overlay window.
pub fn open_capture_window(
    s: &mut SlexAppState,
    logical_origin: (i32, i32),
    logical_size: (f32, f32),
    tx: &mut Tx,
) {
    if let Some(handle) = &s.capture_window
        && !handle.is_closed()
    {
        handle.open();
        tx.focus_window(WINDOW_KEY_CAPTURE);
        return;
    }

    let size = (logical_size.0.max(320.0), logical_size.1.max(200.0));
    let opts = WindowOptions::default()
        .borderless(true)
        .transparent(true)
        .always_on_top(true)
        .resizable(false)
        .position(logical_origin)
        .min_size((0.0, 0.0));

    let spec = SharedWindowSpec::new(
        WINDOW_KEY_CAPTURE,
        "Slex 框选截图",
        size,
        view_capture_window,
    )
    .options(opts)
    .on_key(on_key_capture)
    .on_close(|s, tx| {
        if s.capture_window
            .as_ref()
            .is_some_and(rune::WindowHandle::is_closed)
        {
            s.handle_capture_window_closed(tx);
        }
    });

    let handle = tx.open_shared_window(spec);
    s.capture_window = Some(handle);
}

/// Computes a clamped image-pixel `Rect` from logical drag start/end coordinates.
/// Returns `None` if the selection is smaller than 8×8 physical pixels.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub fn compute_crop_rect(
    start: (f32, f32),
    end: (f32, f32),
    surface_size: (f32, f32),
    image_size: (u32, u32),
) -> Option<Rect> {
    if surface_size.0 <= 0.0 || surface_size.1 <= 0.0 || image_size.0 == 0 || image_size.1 == 0 {
        return None;
    }
    let scale_x = (image_size.0 as f32) / surface_size.0;
    let scale_y = (image_size.1 as f32) / surface_size.1;

    let min_x = start.0.min(end.0).clamp(0.0, surface_size.0);
    let min_y = start.1.min(end.1).clamp(0.0, surface_size.1);
    let max_x = start.0.max(end.0).clamp(0.0, surface_size.0);
    let max_y = start.1.max(end.1).clamp(0.0, surface_size.1);

    let px_x = (min_x * scale_x)
        .round()
        .clamp(0.0, (image_size.0 - 1) as f32) as u32;
    let px_y = (min_y * scale_y)
        .round()
        .clamp(0.0, (image_size.1 - 1) as f32) as u32;
    let px_right = (max_x * scale_x).round().clamp(0.0, image_size.0 as f32) as u32;
    let px_bottom = (max_y * scale_y).round().clamp(0.0, image_size.1 as f32) as u32;

    let width = px_right.saturating_sub(px_x);
    let height = px_bottom.saturating_sub(px_y);
    if width < 8 || height < 8 {
        return None;
    }
    Some(Rect {
        x: px_x,
        y: px_y,
        width,
        height,
    })
}

pub fn on_key_capture(s: &mut SlexAppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        s.cancel_region_capture(tx);
        return true;
    }
    false
}

pub fn view_capture_window(s: &SlexAppState, _cx: &mut Cx<SlexAppState>) -> El {
    let Some(cap) = s.active_region_capture() else {
        return el().w_full().h_full().fill(Color::BLACK.alpha(0.35));
    };

    let bg_img = el()
        .w_full()
        .h_full()
        .pixels_fit(&cap.frame_pixels, SurfaceFit::Fill);

    let mut overlay = el()
        .key("capture-drag-surface")
        .w_full()
        .h_full()
        .fill(Color::BLACK.alpha(0.35))
        .on_drag(
            |st: &mut SlexAppState, d: &mut Drag, tx: &mut Tx| match d.phase {
                Phase::Down => {
                    if let Some(c) = st.active_region_capture_mut() {
                        c.drag_start = Some((d.x, d.y));
                        c.drag_current = Some((d.x, d.y));
                        c.surface_size = (d.w.max(1.0), d.h.max(1.0));
                    }
                }
                Phase::Move => {
                    if let Some(c) = st.active_region_capture_mut() {
                        c.drag_current = Some((d.x, d.y));
                        c.surface_size = (d.w.max(1.0), d.h.max(1.0));
                    }
                }
                Phase::Up => {
                    if d.escaped {
                        st.cancel_region_capture(tx);
                        return;
                    }
                    let maybe_rect = st.active_region_capture().and_then(|c| {
                        let start = c.drag_start?;
                        let end = (d.x, d.y);
                        compute_crop_rect(
                            start,
                            end,
                            (d.w.max(1.0), d.h.max(1.0)),
                            (c.frame_image.width(), c.frame_image.height()),
                        )
                    });
                    if let Some(rect) = maybe_rect {
                        st.finish_region_capture_crop(rect, tx);
                    } else {
                        st.cancel_region_capture(tx);
                    }
                }
            },
        )
        .child(
            row()
                .absolute(16.0, 16.0)
                .px(12.0)
                .py(6.0)
                .radius(6.0)
                .fill(Color::BLACK.alpha(0.72))
                .child(
                    text("拖动鼠标框选 OCR 识别区域 · 按 Esc 取消")
                        .font(crate::theme::typo::LABEL_LG)
                        .color(Color::WHITE),
                ),
        );

    if let (Some(start), Some(cur)) = (cap.drag_start, cap.drag_current) {
        let rx = start.0.min(cur.0);
        let ry = start.1.min(cur.1);
        let rw = (cur.0 - start.0).abs().max(2.0);
        let rh = (cur.1 - start.1).abs().max(2.0);

        let dim_badge = compute_crop_rect(
            start,
            cur,
            cap.surface_size,
            (cap.frame_image.width(), cap.frame_image.height()),
        )
        .map_or_else(
            || "框选区域过小".to_string(),
            |r| format!("{} × {} px", r.width, r.height),
        );

        overlay = overlay.child(
            col()
                .key("capture-selection-box")
                .absolute(rx, ry)
                .size(rw, rh)
                .fill(Color::WHITE.alpha(0.10))
                .border(2.0, Color::WHITE)
                .child(
                    row()
                        .absolute(0.0, -28.0)
                        .px(8.0)
                        .py(3.0)
                        .radius(4.0)
                        .fill(Color::BLACK.alpha(0.80))
                        .child(
                            text(dim_badge)
                                .font(crate::theme::typo::LABEL_SM)
                                .color(Color::WHITE),
                        ),
                ),
        );
    }

    el().w_full()
        .h_full()
        .child(bg_img)
        .child(overlay.absolute(0.0, 0.0))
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

pub fn build_ocr_window_spec(
    always_on_top: bool,
    saved_placement: Option<&SavedWindowPlacement>,
) -> SharedWindowSpec<SlexAppState> {
    let mut spec = SharedWindowSpec::new(
        WINDOW_KEY_OCR,
        "Slex OCR",
        OCR_DEFAULT_SIZE,
        view_ocr_window,
    )
    .min_size(OCR_MIN_SIZE)
    .options(borderless_window_options(always_on_top, OCR_MIN_SIZE))
    .window_backdrop(platform_window_backdrop())
    .poll(crate::poll)
    .on_key(on_key_ocr)
    .on_placement(on_placement_ocr)
    .on_close(|s, _| {
        s.flush_window_placements_to_disk();
        // Guard against a stale close callback clobbering a newly reopened OCR window handle.
        if s.ocr_window
            .as_ref()
            .is_some_and(rune::WindowHandle::is_closed)
        {
            s.ocr_window = None;
            s.ocr_popover_open = false;
            s.ocr_dropdown = None;
            s.ocr_session.preview_pixels = None;
            s.ocr_session.last_image = None;
            s.ocr_session.image_size = None;
            s.ocr_session.reset_preview_transform();
            if s.ocr_session.running {
                s.cancel_pending_ocr();
                let _ =
                    s.send_backend_cmd_to(slex_core::BackendCommand::CancelOcr, NoticeTarget::Ocr);
            }
        }
    });
    if let Some(saved) = saved_placement {
        spec = spec.window_placement(to_rune_placement(saved, OCR_MIN_SIZE));
    }
    spec
}

pub fn build_settings_window_spec(
    saved_placement: Option<&SavedWindowPlacement>,
) -> SharedWindowSpec<SlexAppState> {
    let mut spec = SharedWindowSpec::new(
        WINDOW_KEY_SETTINGS,
        "Slex 设置",
        SETTINGS_DEFAULT_SIZE,
        view_settings_window,
    )
    .min_size(SETTINGS_MIN_SIZE)
    .options(borderless_window_options(false, SETTINGS_MIN_SIZE))
    .window_backdrop(platform_window_backdrop())
    .poll(crate::poll)
    .on_key(on_key_settings)
    .on_focus(|s, focused, _| {
        if focused && s.settings_tab == SettingsTab::General {
            s.refresh_launch_at_login();
        }
    })
    .on_placement(on_placement_settings)
    .on_close(|s, _| {
        s.flush_pending_auto_save();
        s.flush_window_placements_to_disk();
        if s.settings_window
            .as_ref()
            .is_some_and(rune::WindowHandle::is_closed)
        {
            s.settings_window = None;
            s.settings_dropdown = None;
        }
    });
    if let Some(saved) = saved_placement {
        spec = spec.window_placement(to_rune_placement(saved, SETTINGS_MIN_SIZE));
    }
    spec
}
