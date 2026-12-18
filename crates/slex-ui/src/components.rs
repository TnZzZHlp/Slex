use rune::tok::motion;
use rune::{Align, Color, El, Icon, Side, Tx, col, el, icon, row, text};

use crate::icons;
use crate::state::SlexAppState;
use crate::theme::{SlexTheme, typo};

/// 28×28 monochrome icon button matching Stitch `button-icon`.
pub fn icon_button<F>(
    key: &'static str,
    ic: &'static Icon,
    ic_size: f32,
    label: &'static str,
    active: bool,
    t: &SlexTheme,
    on_press: F,
) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    let fg = if active {
        t.text_primary
    } else {
        t.text_secondary
    };
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .size(28.0, 28.0)
        .center()
        .radius(4.0)
        .fill(Color::TRANSPARENT)
        .hover_fill(t.hover_bg)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut SlexAppState| on_press(s))
        .child(icon(ic, ic_size).color(fg))
}

/// 28×28 monochrome icon button with `&mut Tx` access for window / host actions.
pub fn icon_button_tx<F>(
    key: &'static str,
    ic: &'static Icon,
    ic_size: f32,
    label: &'static str,
    active: bool,
    t: &SlexTheme,
    on_press: F,
) -> El
where
    F: Fn(&mut SlexAppState, &mut Tx) + 'static,
{
    let fg = if active {
        t.text_primary
    } else {
        t.text_secondary
    };
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .size(28.0, 28.0)
        .center()
        .radius(4.0)
        .fill(Color::TRANSPARENT)
        .hover_fill(t.hover_bg)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut SlexAppState, tx: &mut Tx| on_press(s, tx))
        .child(icon(ic, ic_size).color(fg))
}

/// 1px vertical hairline divider.
pub fn v_divider(height: f32, t: &SlexTheme) -> El {
    el().size(1.0, height).fill(t.border)
}

/// 1px horizontal hairline divider.
pub fn h_divider(t: &SlexTheme) -> El {
    el().w_full().h(1.0).fill(t.border)
}

/// Copy button (`content_copy` + "复制" -> `check` + "已复制").
pub fn copy_button<F>(key: &'static str, copied: bool, t: &SlexTheme, on_press: F) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    copy_button_styled(key, copied, false, t, on_press)
}

/// Elevated copy button for `toolbar_bg` surfaces so it stands out cleanly as the primary action.
pub fn toolbar_copy_button<F>(key: &'static str, copied: bool, t: &SlexTheme, on_press: F) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    copy_button_styled(key, copied, true, t, on_press)
}

fn copy_button_styled<F>(
    key: &'static str,
    copied: bool,
    on_toolbar: bool,
    t: &SlexTheme,
    on_press: F,
) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    let ic = if copied {
        &icons::CHECK
    } else {
        &icons::CONTENT_COPY
    };
    let label_str = if copied { "已复制" } else { "复制" };
    let mut btn = row()
        .key(key)
        .role("button")
        .label(label_str)
        .focusable(true)
        .items_center()
        .gap(5.0)
        .px(if on_toolbar { 10.0 } else { 8.0 })
        .py(4.0)
        .radius(if on_toolbar { 6.0 } else { 4.0 })
        .fill(if on_toolbar {
            t.active_tab_bg
        } else {
            t.toolbar_bg
        })
        .hover_fill(t.hover_bg)
        .border(1.0, t.border)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut SlexAppState| on_press(s))
        .child(icon(ic, 14.0).color(t.text_primary))
        .child(text(label_str).font(typo::LABEL_LG).color(t.text_primary));
    if on_toolbar {
        btn = btn.shadow(t.tab_shadow.0, t.tab_shadow.1, t.tab_shadow.2);
    }
    btn
}

/// 40×24 pill toggle switch matching Stitch settings screens.
pub fn toggle_switch<F>(key: &'static str, label: &str, on: bool, t: &SlexTheme, on_toggle: F) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    let track_bg = if on { t.primary } else { t.hover_bg };
    let knob_bg = if on { t.on_primary } else { t.window_bg };
    let knob_x = if on { 18.0 } else { 2.0 };
    let mut knob = el()
        .key(format!("{key}-knob"))
        .size(20.0, 20.0)
        .radius(10.0)
        .fill(knob_bg)
        .absolute(knob_x, 2.0)
        .motion(motion::SNAPPY);
    if !on {
        knob = knob.border(1.0, t.border);
    }

    el().key(key)
        .role("switch")
        .label(label)
        .checked(on)
        .focusable(true)
        .size(40.0, 24.0)
        .radius(12.0)
        .fill(track_bg)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut SlexAppState| on_toggle(s))
        .child(knob)
}

/// Dismissible error/notice banner rendered only when a window or global notice is present.
pub fn status_banner<F>(message: &str, t: &SlexTheme, on_dismiss: F) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    row()
        .key("status-notice-banner")
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .px(16.0)
        .py(8.0)
        .fill(t.error_bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            text(message)
                .font(typo::LABEL_LG)
                .color(t.error)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            row()
                .key("status-notice-dismiss")
                .role("button")
                .label("关闭提示")
                .focusable(true)
                .size(22.0, 22.0)
                .center()
                .radius(4.0)
                .hover_fill(t.hover_bg)
                .on_press(move |st: &mut SlexAppState| on_dismiss(st))
                .child(icon(&icons::CLOSE, 13.0).color(t.error)),
        )
}

/// Compact inline select dropdown with explicit trigger label override and menu side.
#[allow(clippy::too_many_arguments)]
pub fn select_dropdown_labeled_with_side<FT, FC, FS>(
    key: &'static str,
    trigger_label: &str,
    options: &[&str],
    selected_idx: usize,
    bordered: bool,
    open: bool,
    side: Side,
    t: &SlexTheme,
    layer: &mut Vec<El>,
    on_toggle: FT,
    on_close: FC,
    on_select: FS,
) -> El
where
    FT: Fn(&mut SlexAppState) + 'static,
    FC: Fn(&mut SlexAppState) + Clone + 'static,
    FS: Fn(&mut SlexAppState, usize) + Clone + 'static,
{
    let trigger_bg = if bordered {
        t.toolbar_bg
    } else {
        Color::TRANSPARENT
    };

    let mut trigger = row()
        .key(key)
        .role("button")
        .label(trigger_label)
        .expanded(open)
        .focusable(true)
        .items_center()
        .gap(6.0)
        .px(if bordered { 10.0 } else { 6.0 })
        .py(4.0)
        .radius(4.0)
        .fill(trigger_bg)
        .hover_fill(t.hover_bg)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut SlexAppState| on_toggle(s))
        .child(
            text(trigger_label)
                .font(typo::LABEL_LG)
                .color(t.text_primary),
        )
        .child(icon(&icons::CHEVRON_DOWN, 14.0).color(t.text_secondary));

    if bordered {
        trigger = trigger.border(1.0, t.border);
    }

    if open {
        let on_close_backdrop = on_close.clone();
        layer.push(
            el().key(format!("{key}-backdrop"))
                .w_full()
                .h_full()
                .anchored_backdrop(key)
                .on_press(move |s: &mut SlexAppState| on_close_backdrop(s)),
        );

        let anchor_offset = if matches!(side, Side::Top) { 8.0 } else { 4.0 };
        let mut menu = col()
            .key(format!("{key}-menu"))
            .min_w(160.0)
            .px(4.0)
            .py(4.0)
            .gap(2.0)
            .radius(8.0)
            .fill(t.window_bg.alpha(1.0))
            .border(1.0, t.border)
            .shadow(t.popover_shadow.0, t.popover_shadow.1, t.popover_shadow.2)
            .anchored(key, side, Align::Start, anchor_offset)
            .on_escape(move |s: &mut SlexAppState, _tx: &mut rune::Tx| on_close(s));

        for (idx, opt) in options.iter().enumerate() {
            let is_sel = idx == selected_idx;
            let on_sel = on_select.clone();
            let row_bg = if is_sel {
                t.surface_container
            } else {
                Color::TRANSPARENT
            };
            menu = menu.child(
                row()
                    .key(format!("{key}-opt-{idx}"))
                    .role("menuitem")
                    .label(*opt)
                    .focusable(true)
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(8.0)
                    .px(10.0)
                    .py(6.0)
                    .radius(6.0)
                    .fill(row_bg)
                    .hover_fill(t.hover_bg)
                    .on_press(move |s: &mut SlexAppState| on_sel(s, idx))
                    .child(text(*opt).font(typo::LABEL_LG).color(t.text_primary))
                    .child(if is_sel {
                        el().size(6.0, 6.0).radius(3.0).fill(t.primary)
                    } else {
                        el().size(6.0, 6.0)
                    }),
            );
        }
        layer.push(menu);
    }

    trigger
}

/// Compact inline select dropdown with explicit trigger label override.
#[allow(clippy::too_many_arguments)]
pub fn select_dropdown_labeled<FT, FC, FS>(
    key: &'static str,
    trigger_label: &str,
    options: &[&str],
    selected_idx: usize,
    bordered: bool,
    open: bool,
    t: &SlexTheme,
    layer: &mut Vec<El>,
    on_toggle: FT,
    on_close: FC,
    on_select: FS,
) -> El
where
    FT: Fn(&mut SlexAppState) + 'static,
    FC: Fn(&mut SlexAppState) + Clone + 'static,
    FS: Fn(&mut SlexAppState, usize) + Clone + 'static,
{
    select_dropdown_labeled_with_side(
        key,
        trigger_label,
        options,
        selected_idx,
        bordered,
        open,
        Side::Bottom,
        t,
        layer,
        on_toggle,
        on_close,
        on_select,
    )
}

/// Compact inline select dropdown opening on a specific `Side` (e.g. `Side::Top` in bottom footers).
#[allow(clippy::too_many_arguments)]
pub fn select_dropdown_with_side<FT, FC, FS>(
    key: &'static str,
    options: &'static [&'static str],
    selected_idx: usize,
    bordered: bool,
    open: bool,
    side: Side,
    t: &SlexTheme,
    layer: &mut Vec<El>,
    on_toggle: FT,
    on_close: FC,
    on_select: FS,
) -> El
where
    FT: Fn(&mut SlexAppState) + 'static,
    FC: Fn(&mut SlexAppState) + Clone + 'static,
    FS: Fn(&mut SlexAppState, usize) + Clone + 'static,
{
    let current = options.get(selected_idx).copied().unwrap_or("");
    select_dropdown_labeled_with_side(
        key,
        current,
        options,
        selected_idx,
        bordered,
        open,
        side,
        t,
        layer,
        on_toggle,
        on_close,
        on_select,
    )
}

/// Compact inline select dropdown (transparent in toolbars, bordered surface in settings).
#[allow(clippy::too_many_arguments)]
pub fn select_dropdown<FT, FC, FS>(
    key: &'static str,
    options: &'static [&'static str],
    selected_idx: usize,
    bordered: bool,
    open: bool,
    t: &SlexTheme,
    layer: &mut Vec<El>,
    on_toggle: FT,
    on_close: FC,
    on_select: FS,
) -> El
where
    FT: Fn(&mut SlexAppState) + 'static,
    FC: Fn(&mut SlexAppState) + Clone + 'static,
    FS: Fn(&mut SlexAppState, usize) + Clone + 'static,
{
    select_dropdown_with_side(
        key,
        options,
        selected_idx,
        bordered,
        open,
        Side::Bottom,
        t,
        layer,
        on_toggle,
        on_close,
        on_select,
    )
}

/// Monospace `<kbd>` hotkey pill.
pub fn kbd_pill(keys: &str, t: &SlexTheme) -> El {
    row()
        .items_center()
        .px(12.0)
        .py(4.0)
        .radius(4.0)
        .fill(t.toolbar_bg)
        .border(1.0, t.border)
        .child(text(keys).font(typo::LABEL_SM).color(t.text_primary))
}

/// Settings group header + bordered card container.
pub fn settings_group(title: &str, rows: Vec<El>, t: &SlexTheme) -> El {
    let mut card = col()
        .w_full()
        .radius(8.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .clip_rounded(8.0);

    for (i, r) in rows.into_iter().enumerate() {
        if i > 0 {
            card = card.child(h_divider(t));
        }
        card = card.child(r);
    }

    col()
        .w_full()
        .gap(8.0)
        .child(text(title).font(typo::TITLE_SM).color(t.text_secondary))
        .child(card)
}

/// Standard settings row with title, optional subtitle, and right-aligned control.
pub fn setting_row(title: &str, subtitle: Option<&str>, control: El, t: &SlexTheme) -> El {
    let mut left = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(text(title).font(typo::TITLE_SM).color(t.text_primary));
    if let Some(sub) = subtitle {
        left = left.child(text(sub).font(typo::BODY_MD).color(t.text_secondary).wrap());
    }
    row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(16.0)
        .px(16.0)
        .py(10.0)
        .child(left)
        .child(control)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderTabStatus {
    Idle,
    Streaming,
    Ready,
    Error,
}

/// Single pill tab inside the bottom source / OCR switcher bar.
pub fn source_tab_pill<F>(key: String, name: &str, active: bool, t: &SlexTheme, on_press: F) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    source_tab_pill_with_status(key, name, active, ProviderTabStatus::Idle, t, on_press)
}

/// Single pill tab with live status indicator dot (active / streaming / error).
pub fn source_tab_pill_with_status<F>(
    key: String,
    name: &str,
    active: bool,
    status: ProviderTabStatus,
    t: &SlexTheme,
    on_press: F,
) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    let dot_key = format!("{key}-status");
    let mut btn = row()
        .key(key)
        .role("tab")
        .label(name)
        .focusable(true)
        .items_center()
        .gap(6.0)
        .px(12.0)
        .py(5.0)
        .radius(8.0)
        .motion(motion::SNAPPY)
        .on_press(move |s: &mut SlexAppState| on_press(s));

    let dot_color = match status {
        ProviderTabStatus::Error => Some(t.error),
        ProviderTabStatus::Streaming => Some(if active {
            t.primary
        } else {
            t.text_secondary.alpha(0.75)
        }),
        ProviderTabStatus::Ready | ProviderTabStatus::Idle => active.then_some(t.primary),
    };

    if active {
        btn = btn.fill(t.active_tab_bg).border(1.0, t.border).shadow(
            t.tab_shadow.0,
            t.tab_shadow.1,
            t.tab_shadow.2,
        );
    } else {
        btn = btn.fill(Color::TRANSPARENT).hover_fill(t.hover_bg);
    }

    if let Some(c) = dot_color {
        btn = btn.child(el().key(dot_key).size(6.0, 6.0).radius(3.0).fill(c));
    }

    btn.child(text(name).font(typo::LABEL_LG).color(if active {
        t.text_primary
    } else {
        t.text_secondary
    }))
}
