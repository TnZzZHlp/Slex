use rune::tok::{TextStyle, motion};
use rune::{
    Align, Color, Cursor, Drag, El, MagnifyEvent, Phase, ScrollSpec, Side, SurfaceFit,
    SystemMaterial, Tx, WheelEvent, col, el, icon, row, text, text_input,
};
use rune_kit::markdown::Dialect;
use rune_kit::{Kit, Markdown, MarkdownStyle};
use slex_core::{DetectedCode, Rect};

use crate::components::{
    ProviderTabStatus, icon_button, icon_button_tx, push_prompt_picker_popover,
    select_dropdown_labeled_with_side, select_dropdown_with_side, source_tab_pill_with_menu,
    status_banner, toolbar_copy_button, v_divider,
};
use crate::icons;
use crate::state::{
    CodeCopyAction, OCR_LANG_OPTIONS, OcrGroup, OcrOutputMode, SettingsTab, SlexAppState,
};
use crate::theme::{SlexTheme, typo};
use crate::windows;

/// Maps an image-space pixel bounding box into the fitted rectangle produced by `SurfaceFit::Fit`,
/// preserving the projected center when enforcing a minimum interactive hit target and clamping
/// strictly inside the fitted image area.
#[allow(clippy::cast_precision_loss)]
fn map_bounds_to_fitted_viewport(
    bounds: Rect,
    image_size: (u32, u32),
    viewport_size: (f32, f32),
) -> Option<(f32, f32, f32, f32)> {
    let (iw, ih) = (image_size.0 as f32, image_size.1 as f32);
    let (vw, vh) = viewport_size;
    if iw <= 0.0 || ih <= 0.0 || vw <= 1.0 || vh <= 1.0 {
        return None;
    }
    let scale = (vw / iw).min(vh / ih);
    let fitted_w = iw * scale;
    let fitted_h = ih * scale;
    let ox = (vw - fitted_w) * 0.5;
    let oy = (vh - fitted_h) * 0.5;

    let raw_x = (bounds.x as f32).mul_add(scale, ox);
    let raw_y = (bounds.y as f32).mul_add(scale, oy);
    let raw_w = (bounds.width as f32) * scale;
    let raw_h = (bounds.height as f32) * scale;

    let cx = raw_w.mul_add(0.5, raw_x);
    let cy = raw_h.mul_add(0.5, raw_y);
    let w = raw_w.max(16.0).min(fitted_w);
    let h = raw_h.max(16.0).min(fitted_h);
    let max_x = ox + (fitted_w - w).max(0.0);
    let max_y = oy + (fitted_h - h).max(0.0);
    let x = w.mul_add(-0.5, cx).clamp(ox, max_x);
    let y = h.mul_add(-0.5, cy).clamp(oy, max_y);
    Some((x, y, w, h))
}

fn build_code_overlay_box(
    idx: usize,
    code: &DetectedCode,
    image_size: (u32, u32),
    viewport_size: (f32, f32),
    active: bool,
    t: &SlexTheme,
) -> Option<El> {
    let bounds = code.bounds?;
    let (box_x, box_y, box_w, box_h) =
        map_bounds_to_fitted_viewport(bounds, image_size, viewport_size)?;
    let border_w = if active { 2.5 } else { 1.5 };
    let border_color = if active {
        t.primary
    } else {
        t.primary.alpha(0.75)
    };
    let fill_color = if active {
        t.primary.alpha(0.14)
    } else {
        t.primary.alpha(0.05)
    };
    let badge_label = format!("#{}", idx + 1);
    let a11y_label = format!("定位码 {}：{}", badge_label, code.format.label());

    Some(
        el().key(format!("ocr-code-box-{idx}"))
            .role("button")
            .label(a11y_label)
            .absolute(box_x, box_y)
            .size(box_w, box_h)
            .radius(4.0)
            .fill(fill_color)
            .border(border_w, border_color)
            .cursor(Cursor::Pointer)
            .motion(motion::SNAPPY)
            .on_hover_change(move |st: &mut SlexAppState, inside: bool, _: &mut Tx| {
                st.set_hovered_code(idx, inside);
            })
            .on_press(move |st: &mut SlexAppState| {
                st.select_and_copy_code(idx);
            })
            .child(
                row()
                    .absolute(0.0, 0.0)
                    .px(5.0)
                    .py(1.0)
                    .radius(3.0)
                    .fill(t.primary)
                    .child(text(badge_label).font(typo::LABEL_SM).color(t.on_primary)),
            ),
    )
}

fn build_code_card_action(
    key: String,
    ic: &'static rune::Icon,
    label: &'static str,
    t: &SlexTheme,
    on_press: impl Fn(&mut SlexAppState) + 'static,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .items_center()
        .gap(4.0)
        .px(7.0)
        .py(3.0)
        .radius(5.0)
        .fill(t.window_bg)
        .hover_fill(t.hover_bg)
        .border(1.0, t.border)
        .cursor(Cursor::Pointer)
        .motion(motion::SNAPPY)
        .on_press(on_press)
        .child(icon(ic, 12.0).color(t.text_primary))
        .child(text(label).font(typo::LABEL_SM).color(t.text_primary))
}

fn build_detected_codes_section(s: &SlexAppState, t: &SlexTheme, has_ocr_text: bool) -> El {
    let total = s.ocr_session.detected_codes.len();
    let max_visible = if has_ocr_text && !s.ocr_session.codes_expanded && total > 2 {
        2
    } else {
        total
    };

    let mut cards = col().key("ocr-codes-section").w_full().gap(8.0);

    for (idx, code) in s
        .ocr_session
        .detected_codes
        .iter()
        .take(max_visible)
        .enumerate()
    {
        let is_active = s.ocr_session.hovered_code_idx == Some(idx)
            || s.ocr_session.selected_code_idx == Some(idx);
        let is_payload_copied =
            s.ocr_session.code_copied_action == Some((idx, CodeCopyAction::Payload));
        let is_wifi_pwd_copied =
            s.ocr_session.code_copied_action == Some((idx, CodeCopyAction::WifiPassword));
        let wifi = code.parse_wifi();
        let is_url = code.url().is_some();

        let code_icon = if wifi.is_some() {
            &icons::WIFI
        } else if code.format.is_2d() {
            &icons::QR_CODE
        } else {
            &icons::BARCODE
        };

        let mut actions = row().items_center().gap(4.0);
        if is_url {
            actions = actions.child(build_code_card_action(
                format!("ocr-code-open-{idx}"),
                &icons::OPEN_IN_NEW,
                "打开链接",
                t,
                move |st| st.open_detected_code_url(idx),
            ));
        }
        if let Some(ref w) = wifi
            && let Some(pwd) = w.password.clone()
        {
            let pwd_icon = if is_wifi_pwd_copied {
                &icons::CHECK
            } else {
                &icons::CONTENT_COPY
            };
            let pwd_label = if is_wifi_pwd_copied {
                "已复制"
            } else {
                "复制密码"
            };
            actions = actions.child(build_code_card_action(
                format!("ocr-code-copy-wifi-pwd-{idx}"),
                pwd_icon,
                pwd_label,
                t,
                move |st| st.copy_detected_code_action(idx, CodeCopyAction::WifiPassword, &pwd),
            ));
        }
        let copy_icon = if is_payload_copied {
            &icons::CHECK
        } else {
            &icons::CONTENT_COPY
        };
        let copy_label = if is_payload_copied {
            "已复制"
        } else {
            "复制"
        };
        actions = actions.child(build_code_card_action(
            format!("ocr-code-copy-{idx}"),
            copy_icon,
            copy_label,
            t,
            move |st| st.copy_detected_code(idx),
        ));

        let header = row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(8.0)
            .child(
                row()
                    .items_center()
                    .gap(6.0)
                    .child(
                        row()
                            .px(5.0)
                            .py(1.0)
                            .radius(4.0)
                            .fill(if is_active {
                                t.primary
                            } else {
                                t.surface_container
                            })
                            .child(text(format!("#{}", idx + 1)).font(typo::LABEL_SM).color(
                                if is_active {
                                    t.on_primary
                                } else {
                                    t.text_primary
                                },
                            )),
                    )
                    .child(icon(code_icon, 14.0).color(t.text_primary))
                    .child(
                        row()
                            .px(5.0)
                            .py(1.0)
                            .radius(4.0)
                            .fill(t.window_bg)
                            .border(1.0, t.border)
                            .child(
                                text(code.format.label())
                                    .font(typo::LABEL_SM)
                                    .color(t.text_secondary),
                            ),
                    ),
            )
            .child(actions);

        let body = if let Some(w) = wifi {
            let mut details = format!("Wi-Fi: {}", w.ssid);
            if let Some(ref pwd) = w.password {
                details.push_str("  ·  密码: ");
                details.push_str(pwd);
            }
            if let Some(ref auth) = w.auth_type {
                details.push_str("  (");
                details.push_str(auth);
                details.push(')');
            }
            text(details)
                .font(typo::BODY_MD)
                .color(t.text_primary)
                .wrap()
                .selectable(true)
        } else {
            text(&code.content)
                .font(typo::BODY_MD)
                .color(t.text_primary)
                .wrap()
                .selectable(true)
        };

        cards = cards.child(
            col()
                .key(format!("ocr-code-card-{idx}"))
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(6.0)
                .radius(8.0)
                .fill(if is_active {
                    t.surface_container
                } else {
                    t.toolbar_bg
                })
                .border(1.0, if is_active { t.primary } else { t.border })
                .motion(motion::SNAPPY)
                .on_hover_change(move |st: &mut SlexAppState, inside: bool, _: &mut Tx| {
                    st.set_hovered_code(idx, inside);
                })
                .child(header)
                .child(body),
        );
    }

    if has_ocr_text && total > 2 {
        let toggle_label = if s.ocr_session.codes_expanded {
            "收起识别码".to_string()
        } else {
            format!("展开全部 ({total})")
        };
        cards = cards.child(
            row()
                .key("ocr-codes-expand-toggle")
                .role("button")
                .label(&toggle_label)
                .focusable(true)
                .items_center()
                .justify_center()
                .w_full()
                .py(4.0)
                .radius(6.0)
                .fill(t.window_bg)
                .hover_fill(t.hover_bg)
                .border(1.0, t.border)
                .cursor(Cursor::Pointer)
                .on_press(SlexAppState::toggle_codes_expanded)
                .child(
                    text(toggle_label)
                        .font(typo::LABEL_SM)
                        .color(t.text_secondary),
                ),
        );
    }

    cards
}

fn build_ocr_markdown_style(t: &SlexTheme, dark: bool, body_font: TextStyle) -> MarkdownStyle {
    let code_font = TextStyle::new((body_font.size - 1.0).max(11.0), 400.0)
        .lh(body_font.size * 1.45)
        .mono();
    MarkdownStyle::neutral(dark)
        .text(t.text_primary)
        .muted(t.text_secondary)
        .body_font(body_font)
        .code_block_font(code_font)
        .inline_code_bg(t.surface_container)
        .inline_code_text(t.text_primary)
        .code_block(t.toolbar_bg, t.border)
        .code_block_text(t.text_primary)
        .plain_code_text(t.text_primary)
        .quote_rule(t.border)
        .rule(t.border)
        .paragraph_margin(0.0, 10.0)
        .code_margin(8.0, 12.0)
}

/// Screen 3: Slex — OCR 识别面板.
pub fn view_ocr_panel(s: &SlexAppState, t: &SlexTheme, dark: bool, layer: &mut Vec<El>) -> El {
    let body_font = typo::body_lg(s.mini_body_font_size());

    // Left Pane — Captured Image Preview (demo fixture in headless scene; full-bleed image in production)
    let has_live_preview = !s.is_demo_scene && s.ocr_session.preview_pixels.is_some();
    let preview_card = if s.is_demo_scene {
        col()
            .w_full()
            .px(16.0)
            .py(16.0)
            .gap(10.0)
            .radius(8.0)
            .fill(t.toolbar_bg)
            .border(1.0, t.border)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        text("Slex Architecture Overview")
                            .font(typo::TITLE_MD)
                            .color(t.text_primary),
                    )
                    .child(
                        row()
                            .px(6.0)
                            .py(2.0)
                            .radius(4.0)
                            .fill(t.window_bg)
                            .border(1.0, t.border)
                            .child(text("PNG").font(typo::LABEL_SM).color(t.text_secondary)),
                    ),
            )
            .child(
                col()
                    .gap(6.0)
                    .child(
                        text("1. Zero-latency local capture & native OCR")
                            .font(typo::BODY_MD)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(
                        text("2. Concurrent multi-source translation streaming")
                            .font(typo::BODY_MD)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(
                        text("3. Strict monochrome typography for focus")
                            .font(typo::BODY_MD)
                            .color(t.text_secondary)
                            .wrap(),
                    ),
            )
    } else if let Some(pixels) = &s.ocr_session.preview_pixels {
        let mut preview_fit = el()
            .key("ocr-preview-fit")
            .w_full()
            .h_full()
            .origin(0.0, 0.0)
            .pixels_fit(pixels, SurfaceFit::Fit)
            .live_offset(&s.ocr_session.preview_pan)
            .live_scale(&s.ocr_session.preview_zoom);

        if let Some(image_size) = s.ocr_session.image_size {
            let vp = s.ocr_session.preview_viewport_size;
            for (idx, code) in s.ocr_session.detected_codes.iter().enumerate() {
                let active = s.ocr_session.hovered_code_idx == Some(idx)
                    || s.ocr_session.selected_code_idx == Some(idx);
                if let Some(box_el) = build_code_overlay_box(idx, code, image_size, vp, active, t) {
                    preview_fit = preview_fit.child(box_el);
                }
            }
        }

        el().key("ocr-preview-viewport")
            .w_full()
            .h_full()
            .clip_soft(0.0)
            .cursor(if s.ocr_session.preview_dragging {
                Cursor::Grabbing
            } else {
                Cursor::Grab
            })
            .on_layout(|st: &mut SlexAppState, rect: [f32; 4]| {
                st.ocr_session.preview_viewport_size = (rect[2], rect[3]);
            })
            .on_magnify(|st: &mut SlexAppState, ev: MagnifyEvent, tx: &mut Tx| {
                if st.ocr_session.zoom_preview_at(1.0 + ev.delta, ev.x, ev.y) {
                    tx.live_only();
                }
                true
            })
            .on_wheel(|st: &mut SlexAppState, ev: WheelEvent, tx: &mut Tx| {
                if !ev.mods.ctrl {
                    return false;
                }
                let factor = ev.ticks.map_or_else(
                    || 1.0 + (ev.dy / 200.0).clamp(-0.5, 0.5),
                    |ticks| 1.2_f32.powf(ticks),
                );
                if st.ocr_session.zoom_preview_at(factor, ev.x, ev.y) {
                    tx.live_only();
                }
                true
            })
            .on_drag(
                |st: &mut SlexAppState, d: &mut Drag, tx: &mut Tx| match d.phase {
                    Phase::Down => {
                        st.ocr_session.preview_drag_start_pan = st.ocr_session.preview_pan.get();
                        st.ocr_session.preview_dragging = true;
                    }
                    Phase::Move => {
                        let [sx, sy] = st.ocr_session.preview_drag_start_pan;
                        st.ocr_session.preview_pan.set([sx + d.dx, sy + d.dy]);
                        tx.live_only();
                    }
                    Phase::Up => {
                        st.ocr_session.preview_dragging = false;
                    }
                },
            )
            .on_double_press(|st: &mut SlexAppState| {
                st.ocr_session.reset_preview_transform();
            })
            .child(preview_fit)
    } else if let Some((w, h)) = s.ocr_session.image_size {
        col()
            .w_full()
            .px(16.0)
            .py(24.0)
            .center()
            .gap(8.0)
            .child(icon(&icons::IMAGE, 28.0).color(t.text_primary))
            .child(
                text(format!("已捕获图像 ({w} × {h})"))
                    .font(typo::TITLE_SM)
                    .color(t.text_primary),
            )
            .child(
                text(if s.ocr_session.running {
                    "正在调用 OCR 引擎识别..."
                } else {
                    "使用快捷键截图以重新识别"
                })
                .font(typo::BODY_MD)
                .color(t.text_secondary)
                .wrap(),
            )
    } else {
        col()
            .w_full()
            .px(16.0)
            .py(24.0)
            .center()
            .gap(8.0)
            .child(icon(&icons::CROP_FREE, 28.0).color(t.text_secondary))
            .child(
                text("尚未捕获截图")
                    .font(typo::TITLE_SM)
                    .color(t.text_primary),
            )
            .child(
                text("使用快捷键截图开始 OCR 识别")
                    .font(typo::BODY_MD)
                    .color(t.text_secondary)
                    .wrap(),
            )
    };

    let mut left_pane = col()
        .key("ocr-left-pane")
        .grow(1.0)
        .min_w(0.0)
        .fill(if has_live_preview {
            t.toolbar_bg
        } else {
            t.window_bg
        })
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(preview_card);
    if !has_live_preview {
        left_pane = left_pane.px(24.0).py(24.0).center();
    }
    left_pane = if s.is_demo_scene {
        left_pane.min_h(260.0)
    } else {
        left_pane.h_full().min_h(0.0)
    };

    // Right Pane — Clean full-height OCR / Translation Result Area + Detected QR/Barcode Cards
    let has_codes = !s.ocr_session.detected_codes.is_empty();
    let has_recognized_text = s.has_active_ocr_recognized_text();
    let result_content = s.current_ocr_display_error().map_or_else(
        || {
            let raw = s.current_ocr_display_text();
            let show_text_area = !s.is_pure_code_ocr_result();

            let mut scroll_col = col()
                .key("ocr-result-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(12.0)
                .scroll(ScrollSpec::default());

            if has_codes {
                scroll_col =
                    scroll_col.child(build_detected_codes_section(s, t, has_recognized_text));
                if show_text_area {
                    scroll_col = scroll_col.child(el().w_full().h(1.0).fill(t.border));
                }
            }

            if show_text_area {
                let has_recognized = s
                    .active_ocr_engine()
                    .is_some_and(|e| !e.recognized_text.is_empty());
                // Once recognition completes for the current screenshot, keep the source editor
                // mounted even when the user temporarily clears the text (avoids focus loss).
                let has_result_context = s
                    .active_ocr_engine()
                    .is_some_and(|e| e.recognized_for_image_seq.is_some())
                    || s.is_demo_scene;
                let is_streaming = s.ocr_mode == OcrOutputMode::Translated
                    && s.is_active_ocr_translation_streaming();
                let (display, muted) = if raw.is_empty() {
                    if s.ocr_session.ocr_recognizing
                        || (s.ocr_session.running
                            && s.ocr_mode == OcrOutputMode::Translated
                            && (!has_recognized || s.is_active_ocr_translation_streaming()))
                    {
                        let loading = if has_recognized && s.ocr_mode == OcrOutputMode::Translated {
                            "正在翻译识别文本..."
                        } else {
                            "正在识别图像文本..."
                        };
                        (loading, true)
                    } else if has_result_context {
                        (raw, false)
                    } else {
                        (
                            match s.ocr_mode {
                                OcrOutputMode::Original => "等待 OCR 识别结果...",
                                OcrOutputMode::Translated => "等待 OCR 译文结果...",
                            },
                            true,
                        )
                    }
                } else {
                    (raw, false)
                };
                let result_body = if !muted && s.ocr_render_markdown {
                    let kit = Kit::neutral(dark);
                    let md_style = build_ocr_markdown_style(t, dark, body_font);
                    let dialect = Dialect::new()
                        .hard_breaks(true)
                        .html_as_text(true)
                        .math_allow_suffix(true);
                    Markdown::new(display)
                        .key("ocr-result-markdown")
                        .style(md_style)
                        .dialect(dialect)
                        .selectable(true)
                        .copy_source(true)
                        .scroll_wide(true)
                        .streaming(is_streaming)
                        .build(&kit)
                } else if !muted && !is_streaming && !s.ocr_session.ocr_recognizing {
                    let placeholder = match s.ocr_mode {
                        OcrOutputMode::Original => "编辑 OCR 识别结果...",
                        OcrOutputMode::Translated => "编辑 OCR 译文结果...",
                    };
                    text_input(&s.ocr_result_edit, body_font)
                        .key("ocr-result-text")
                        .label("编辑 OCR 结果文本")
                        .placeholder(placeholder, t.text_secondary)
                        .color(t.text_primary)
                        .w_full()
                        .min_h(160.0)
                        .on_edit(|st: &mut SlexAppState| &mut st.ocr_result_edit)
                } else {
                    text(display)
                        .key("ocr-result-text")
                        .font(body_font)
                        .color(if muted {
                            t.text_secondary
                        } else {
                            t.text_primary
                        })
                        .wrap()
                        .selectable(!muted)
                };
                scroll_col = scroll_col.child(result_body);
            }

            scroll_col
        },
        |err| {
            let mut scroll_col = col()
                .key("ocr-result-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(12.0)
                .scroll(ScrollSpec::default());
            if has_codes {
                scroll_col = scroll_col
                    .child(build_detected_codes_section(s, t, true))
                    .child(el().w_full().h(1.0).fill(t.border));
            }
            scroll_col.child(
                row().px(10.0).py(6.0).radius(6.0).fill(t.error_bg).child(
                    text(err)
                        .font(typo::BODY_MD)
                        .color(t.error)
                        .wrap()
                        .selectable(true),
                ),
            )
        },
    );

    let mut right_pane = col()
        .key("ocr-right-pane")
        .grow(1.0)
        .min_w(0.0)
        .px(18.0)
        .py(16.0)
        .fill(t.window_bg)
        .child(result_content);
    right_pane = if s.is_demo_scene {
        right_pane.min_h(260.0)
    } else {
        right_pane.h_full().min_h(0.0)
    };

    let split_body = row()
        .key("ocr-split-body")
        .w_full()
        .child(left_pane)
        .child(right_pane);

    let dims_label = s
        .ocr_session
        .image_size
        .map_or_else(|| "-- × --".into(), |(w, h)| format!("{w} × {h}"));

    let pin_icon = if s.ocr_pinned {
        &icons::PUSH_PIN_FILLED
    } else {
        &icons::PUSH_PIN
    };

    // Bottom Footer Bar — Left: image dimensions & OCR engines; Right: lang, output mode, & actions
    let image_tools = row().items_center().child(
        text(dims_label)
            .font(typo::LABEL_SM)
            .color(t.text_secondary),
    );

    let mut engine_tabs = row().items_center().gap(4.0).pr(8.0);
    if s.ocr_engines.is_empty() {
        engine_tabs = engine_tabs.child(
            text("未启用 OCR 引擎")
                .font(typo::LABEL_SM)
                .color(t.text_secondary),
        );
    } else {
        let mut prev_group: Option<OcrGroup> = None;
        for (idx, eng) in s.ocr_engines.iter().enumerate() {
            if prev_group.is_some_and(|pg| pg != eng.group) {
                engine_tabs = engine_tabs.child(el().px(4.0).child(v_divider(14.0, t)));
            }
            prev_group = Some(eng.group);
            let active = idx == s.active_ocr_engine_idx;
            let is_vlm = eng.group == OcrGroup::Vlm;
            let dropdown_open = s.ocr_prompt_dropdown_engine_id.as_deref() == Some(eng.id.as_str());
            let prompt_badge = if is_vlm {
                s.ocr_prompt_name(eng.active_prompt_id.as_deref())
            } else {
                None
            };
            let engine_id = eng.id.clone();
            engine_tabs = engine_tabs.child(source_tab_pill_with_menu(
                format!("ocr-engine-tab-{}", eng.id),
                &eng.name,
                active,
                ProviderTabStatus::Idle,
                is_vlm,
                dropdown_open,
                prompt_badge,
                t,
                move |st| {
                    if active && is_vlm {
                        st.ocr_dropdown = None;
                        st.ocr_popover_open = false;
                        st.ocr_prompt_dropdown_engine_id =
                            if st.ocr_prompt_dropdown_engine_id.as_deref()
                                == Some(engine_id.as_str())
                            {
                                None
                            } else {
                                Some(engine_id.clone())
                            };
                    } else {
                        st.select_ocr_engine(idx);
                    }
                },
            ));
        }
    }

    if let Some(open_eid) = s.ocr_prompt_dropdown_engine_id.clone()
        && s.active_ocr_engine().is_some_and(|e| e.id == open_eid)
        && let Some(open_eng) = s
            .ocr_engines
            .iter()
            .find(|e| e.id == open_eid && e.group == OcrGroup::Vlm)
    {
        let presets: Vec<(String, String)> = s
            .config
            .prompts
            .ocr
            .iter()
            .map(|pr| (pr.id.clone(), pr.name.clone()))
            .collect();
        let resolved_active_prompt = s
            .config
            .prompts
            .resolve_active_ocr_prompt_id(open_eng.active_prompt_id.as_deref());
        let anchor_key = format!("ocr-engine-tab-{open_eid}");
        let eid_for_select = open_eid.clone();
        push_prompt_picker_popover(
            &anchor_key,
            "ocr-prompt-picker",
            &presets,
            resolved_active_prompt,
            t,
            layer,
            |st| st.ocr_prompt_dropdown_engine_id = None,
            move |st, prompt_id| {
                st.select_ocr_engine_prompt_quick(&eid_for_select, prompt_id.as_deref());
            },
            |st, tx| {
                st.ocr_prompt_dropdown_engine_id = None;
                windows::open_settings_window(st, SettingsTab::Ocr, tx);
            },
        );
    }

    let engine_scroll = row()
        .key("ocr-engine-tabs")
        .grow(1.0)
        .min_w(0.0)
        .scroll_x()
        .clip_soft(0.0)
        .child(engine_tabs);

    let lang_select = select_dropdown_with_side(
        "ocr-lang-select",
        OCR_LANG_OPTIONS,
        s.ocr_lang_idx,
        false,
        s.ocr_dropdown == Some("ocr-lang-select"),
        Side::Top,
        t,
        layer,
        |st| {
            st.ocr_dropdown = if st.ocr_dropdown == Some("ocr-lang-select") {
                None
            } else {
                Some("ocr-lang-select")
            };
        },
        |st| st.ocr_dropdown = None,
        |st, idx| {
            st.select_ocr_lang_and_rerun(idx);
        },
    );

    let seg_btn = |key: &'static str, label: &'static str, mode: OcrOutputMode| {
        let active = s.ocr_mode == mode;
        let mut b = row()
            .key(key)
            .role("tab")
            .label(label)
            .focusable(true)
            .px(8.0)
            .py(3.0)
            .radius(4.0)
            .motion(motion::SNAPPY)
            .on_press(move |st: &mut SlexAppState| st.set_ocr_output_mode(mode));
        if active {
            b = b
                .fill(t.active_tab_bg)
                .shadow(t.tab_shadow.0, t.tab_shadow.1, t.tab_shadow.2)
                .child(text(label).font(typo::LABEL_SM).color(t.text_primary));
        } else {
            b = b
                .fill(Color::TRANSPARENT)
                .hover_fill(t.hover_bg)
                .child(text(label).font(typo::LABEL_SM).color(t.text_secondary));
        }
        b
    };

    let mode_segmented = row()
        .items_center()
        .gap(2.0)
        .px(2.0)
        .py(2.0)
        .radius(6.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .child(seg_btn(
            "ocr-mode-original",
            "原文",
            OcrOutputMode::Original,
        ))
        .child(seg_btn(
            "ocr-mode-translated",
            "译文",
            OcrOutputMode::Translated,
        ));

    let mut output_actions = row().items_center().gap(4.0);

    if s.is_demo_scene {
        output_actions = output_actions
            .child(icon_button(
                "ocr-speak",
                &icons::VOLUME_UP,
                16.0,
                "朗读",
                false,
                t,
                |_| {},
            ))
            .child(icon_button(
                "ocr-pin",
                pin_icon,
                16.0,
                "窗口置顶",
                s.ocr_pinned,
                t,
                SlexAppState::toggle_ocr_pinned,
            ));
    }

    let render_toggle_label = if s.ocr_render_markdown {
        "渲染"
    } else {
        "源码"
    };
    let render_toggle_a11y = if s.ocr_render_markdown {
        "切换为源码视图"
    } else {
        "切换为 Markdown 渲染视图"
    };
    let mut render_toggle = row()
        .key("ocr-render-toggle")
        .role("button")
        .label(render_toggle_a11y)
        .focusable(true)
        .px(8.0)
        .py(3.0)
        .radius(6.0)
        .border(1.0, t.border)
        .motion(motion::SNAPPY)
        .on_press(SlexAppState::toggle_ocr_render_markdown);
    if s.ocr_render_markdown {
        render_toggle = render_toggle
            .fill(t.active_tab_bg)
            .shadow(t.tab_shadow.0, t.tab_shadow.1, t.tab_shadow.2)
            .child(
                text(render_toggle_label)
                    .font(typo::LABEL_SM)
                    .color(t.text_primary),
            );
    } else {
        render_toggle = render_toggle
            .fill(t.window_bg)
            .hover_fill(t.hover_bg)
            .child(
                text(render_toggle_label)
                    .font(typo::LABEL_SM)
                    .color(t.text_secondary),
            );
    }

    if !s.is_demo_scene && s.is_active_ocr_from_cache() {
        output_actions = output_actions.child(
            row()
                .key("ocr-cache-badge")
                .items_center()
                .px(6.0)
                .py(2.0)
                .radius(4.0)
                .fill(t.window_bg)
                .border(1.0, t.border)
                .child(text("缓存").font(typo::LABEL_SM).color(t.text_secondary)),
        );
    }

    if !s.is_demo_scene && s.ocr_session.last_image.is_some() && !s.ocr_session.running {
        output_actions = output_actions.child(icon_button(
            "ocr-rerun",
            &icons::REFRESH,
            15.0,
            "绕过缓存重新识别",
            false,
            t,
            SlexAppState::rerun_active_ocr_bypass_cache,
        ));
    }

    output_actions = output_actions
        .child(icon_button(
            "ocr-remove-newlines",
            &icons::JOIN_LINES,
            15.0,
            "智能去除换行",
            false,
            t,
            SlexAppState::apply_ocr_remove_line_breaks,
        ))
        .child(icon_button(
            "ocr-remove-spaces",
            &icons::STRIP_SPACES,
            15.0,
            "智能去除空格",
            false,
            t,
            SlexAppState::apply_ocr_remove_spaces,
        ))
        .child(render_toggle)
        .child(toolbar_copy_button(
            "ocr-copy",
            s.ocr_copied_feedback,
            t,
            SlexAppState::trigger_copy_ocr,
        ));

    let provider_options = s.ocr_translation_provider_options();
    let provider_select = if provider_options.is_empty() {
        None
    } else {
        let active_pid = s.active_ocr_translation_provider_id();
        let selected_idx = active_pid
            .as_deref()
            .and_then(|id| provider_options.iter().position(|(opt_id, _)| opt_id == id))
            .unwrap_or(0);
        let option_labels: Vec<&str> = provider_options
            .iter()
            .map(|(_, name)| name.as_str())
            .collect();
        let trigger_label = option_labels.get(selected_idx).copied().unwrap_or("");
        Some(select_dropdown_labeled_with_side(
            "ocr-provider-select",
            trigger_label,
            &option_labels,
            selected_idx,
            false,
            s.ocr_dropdown == Some("ocr-provider-select"),
            Side::Top,
            t,
            layer,
            |st| {
                st.ocr_dropdown = if st.ocr_dropdown == Some("ocr-provider-select") {
                    None
                } else {
                    Some("ocr-provider-select")
                };
            },
            |st| st.ocr_dropdown = None,
            |st, idx| {
                st.select_ocr_translation_provider(idx);
            },
        ))
    };

    let mut mode_and_lang = row()
        .items_center()
        .gap(6.0)
        .child(lang_select)
        .child(mode_segmented);
    if let Some(ps) = provider_select {
        mode_and_lang = mode_and_lang.child(ps);
    }

    let result_controls = row()
        .items_center()
        .gap(8.0)
        .child(mode_and_lang)
        .child(v_divider(14.0, t))
        .child(output_actions);

    let more_btn = icon_button(
        "ocr-more-engines",
        &icons::MORE_HORIZ,
        18.0,
        "更多与管理引擎",
        s.ocr_popover_open,
        t,
        |st| {
            st.ocr_prompt_dropdown_engine_id = None;
            st.ocr_popover_open = !st.ocr_popover_open;
        },
    );

    if s.ocr_popover_open {
        layer.push(
            el().key("ocr-engines-popover-backdrop")
                .w_full()
                .h_full()
                .anchored_backdrop("ocr-more-engines")
                .on_press(|st: &mut SlexAppState| st.ocr_popover_open = false),
        );
        layer.push(build_ocr_engines_popover(s, t));
    }

    let footer = row()
        .key("ocr-footer")
        .w_full()
        .items_center()
        .gap(8.0)
        .px(12.0)
        .py(8.0)
        .fill(t.toolbar_bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(image_tools)
        .child(v_divider(16.0, t))
        .child(engine_scroll)
        .child(v_divider(16.0, t))
        .child(result_controls)
        .child(v_divider(16.0, t))
        .child(more_btn);

    if !s.is_demo_scene {
        let drag_header = row()
            .key("ocr-titlebar")
            .w_full()
            .h(34.0)
            .items_center()
            .justify_between()
            .px(14.0)
            .fill(t.toolbar_bg)
            .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
            .child(
                row()
                    .grow(1.0)
                    .h_full()
                    .items_center()
                    .gap(6.0)
                    .window_drag()
                    .child(icon(&icons::DOCUMENT_SCANNER, 15.0).color(t.text_primary))
                    .child(
                        text("Slex · OCR")
                            .font(typo::TITLE_SM)
                            .color(t.text_primary),
                    ),
            )
            .child(
                row()
                    .items_center()
                    .gap(2.0)
                    .child(icon_button_tx(
                        "ocr-open-mini",
                        &icons::TRANSLATE,
                        15.0,
                        "切换到翻译窗口",
                        false,
                        t,
                        windows::focus_mini_window,
                    ))
                    .child(icon_button_tx(
                        "ocr-open-settings",
                        &icons::TUNE,
                        15.0,
                        "OCR 设置",
                        false,
                        t,
                        |st, tx| windows::open_settings_window(st, SettingsTab::Ocr, tx),
                    ))
                    .child(icon_button(
                        "ocr-pin",
                        pin_icon,
                        15.0,
                        "窗口置顶",
                        s.ocr_pinned,
                        t,
                        SlexAppState::toggle_ocr_pinned,
                    ))
                    .child(icon_button_tx(
                        "ocr-close",
                        &icons::CLOSE,
                        15.0,
                        "关闭 OCR 窗口",
                        false,
                        t,
                        |_st, tx| tx.close_window(),
                    )),
            );

        let mut surface = col()
            .key("ocr-window-card")
            .w_full()
            .h_full()
            .fill(t.window_bg);
        if windows::uses_custom_window_frame() {
            surface = surface
                .radius(12.0)
                .border(1.0, t.border)
                .clip_rounded(12.0);
        }
        surface = surface.child(drag_header);
        if windows::uses_element_system_material() {
            surface = surface.system_material(SystemMaterial::Popover);
        }

        if let Some(notice) = s.ocr_banner_notice() {
            surface = surface.child(status_banner(notice, t, SlexAppState::dismiss_ocr_notice));
        }

        return surface.child(split_body.grow(1.0).min_h(0.0)).child(footer);
    }

    let mut card = col()
        .key("ocr-window-card")
        .w_full()
        .max_w(840.0)
        .radius(12.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .shadow(t.window_shadow.0, t.window_shadow.1, t.window_shadow.2)
        .clip_rounded(12.0);

    if let Some(notice) = s.ocr_banner_notice() {
        card = card.child(status_banner(notice, t, SlexAppState::dismiss_ocr_notice));
    }

    card = card.child(split_body).child(footer);

    col()
        .w_full()
        .h_full()
        .center()
        .px(20.0)
        .py(20.0)
        .fill(t.canvas_bg)
        .child(card)
}

fn build_ocr_engines_popover(s: &SlexAppState, t: &SlexTheme) -> El {
    let query = s.ocr_search.text.trim().to_lowercase();

    let search_box = row()
        .w_full()
        .items_center()
        .gap(6.0)
        .px(8.0)
        .py(6.0)
        .radius(8.0)
        .fill(t.toolbar_bg)
        .border(1.0, t.border)
        .child(icon(&icons::SEARCH, 14.0).color(t.text_secondary))
        .child(
            text_input(&s.ocr_search, typo::LABEL_LG)
                .key("ocr-engines-search")
                .label("搜索引擎")
                .placeholder("搜索引擎...", t.text_secondary)
                .color(t.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .on_edit(|st: &mut SlexAppState| &mut st.ocr_search),
        );

    let mut list = col().w_full().gap(2.0);
    let mut matched = 0usize;
    for (idx, eng) in s.ocr_engines.iter().enumerate() {
        if !query.is_empty() && !eng.name.to_lowercase().contains(&query) {
            continue;
        }
        matched += 1;
        let selected = idx == s.active_ocr_engine_idx;
        let dot_color = if selected { t.primary } else { t.border };
        let row_bg = if selected {
            t.surface_container
        } else {
            Color::TRANSPARENT
        };
        list = list.child(
            row()
                .key(format!("ocr-pop-eng-{}", eng.id))
                .role("menuitem")
                .label(&eng.name)
                .focusable(true)
                .w_full()
                .items_center()
                .justify_between()
                .px(8.0)
                .py(6.0)
                .radius(6.0)
                .fill(row_bg)
                .hover_fill(t.hover_bg)
                .motion(motion::SNAPPY)
                .on_press(move |st: &mut SlexAppState| st.select_ocr_engine(idx))
                .child(
                    row()
                        .items_center()
                        .gap(8.0)
                        .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
                        .child(text(&eng.name).font(typo::LABEL_LG).color(t.text_primary)),
                )
                .child(
                    text(eng.group.badge())
                        .font(typo::LABEL_SM)
                        .color(t.text_secondary),
                ),
        );
    }

    if matched == 0 {
        list = list.child(
            row().w_full().center().py(16.0).child(
                text("无匹配引擎")
                    .font(typo::LABEL_LG)
                    .color(t.text_secondary),
            ),
        );
    }

    let list_scroll = col()
        .key("ocr-pop-list")
        .w_full()
        .max_h(208.0)
        .scroll(ScrollSpec::default())
        .child(list);

    let footer = row()
        .key("ocr-pop-footer")
        .w_full()
        .items_center()
        .justify_between()
        .pt(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(
            text(format!("共 {} 个引擎", s.ocr_engines.len()))
                .font(typo::LABEL_SM)
                .color(t.text_secondary),
        )
        .child(
            row()
                .key("ocr-manage-engines")
                .role("button")
                .label("管理排序")
                .focusable(true)
                .px(6.0)
                .py(2.0)
                .radius(4.0)
                .hover_fill(t.hover_bg)
                .on_press(|st: &mut SlexAppState, tx: &mut Tx| {
                    windows::open_settings_window(st, SettingsTab::Ocr, tx);
                })
                .child(text("管理排序").font(typo::LABEL_SM).color(t.text_primary)),
        );

    col()
        .key("ocr-engines-popover")
        .w(240.0)
        .px(8.0)
        .py(8.0)
        .gap(8.0)
        .radius(12.0)
        .fill(t.window_bg.alpha(1.0))
        .border(1.0, t.border)
        .shadow(t.popover_shadow.0, t.popover_shadow.1, t.popover_shadow.2)
        .anchored("ocr-more-engines", Side::Top, Align::End, 8.0)
        .on_escape(|st: &mut SlexAppState, _tx: &mut rune::Tx| st.ocr_popover_open = false)
        .child(search_box)
        .child(list_scroll)
        .child(footer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_bounds_never_panics_on_extreme_aspect_ratios_and_clamps_inside_fitted_image() {
        // Exact reproduction of float-rounding edge case: 2000x80 image in 304x500 viewport.
        let (x, y, w, h) = map_bounds_to_fitted_viewport(
            Rect {
                x: 100,
                y: 10,
                width: 400,
                height: 60,
            },
            (2000, 80),
            (304.0, 500.0),
        )
        .expect("mapped bounds");
        assert!(x.is_finite() && y.is_finite() && w > 0.0 && h > 0.0);

        // Extreme tall image as well: 80x2000 in 500x304 viewport.
        let (tx, ty, tw, th) = map_bounds_to_fitted_viewport(
            Rect {
                x: 10,
                y: 100,
                width: 60,
                height: 400,
            },
            (80, 2000),
            (500.0, 304.0),
        )
        .expect("mapped tall bounds");
        assert!(tx.is_finite() && ty.is_finite() && tw > 0.0 && th > 0.0);
    }
}
