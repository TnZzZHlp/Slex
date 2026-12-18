use rune::tok::motion;
use rune::{
    Align, Color, El, ScrollSpec, Side, SurfaceFit, SystemMaterial, Tx, col, el, icon, row, text,
    text_input,
};
use slex_core::OcrMode;

use crate::components::{
    copy_button, icon_button, icon_button_tx, select_dropdown, source_tab_pill, status_banner,
    v_divider,
};
use crate::icons;
use crate::state::{OCR_LANG_OPTIONS, OcrGroup, OcrOutputMode, SettingsTab, SlexAppState};
use crate::theme::{SlexTheme, typo};
use crate::windows;

/// Screen 3: Slex — OCR 识别面板.
pub fn view_ocr_panel(s: &SlexAppState, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    let body_font = typo::body_lg(s.mini_body_font_size());

    // Left Pane — Captured Image Preview (demo fixture in headless scene; real capture state in production)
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
        let (w, h) = s.ocr_session.image_size.unwrap_or((0, 0));
        let img_el = if s.ocr_session.preview_zoomed {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let scale = s
                .ocr_window
                .as_ref()
                .and_then(rune::WindowHandle::scale)
                .map_or(s.ocr_session.preview_scale, |sc| sc as f32)
                .max(1.0);
            #[allow(clippy::cast_precision_loss)]
            let logical_w = ((w as f32) / scale).max(1.0);
            #[allow(clippy::cast_precision_loss)]
            let logical_h = ((h as f32) / scale).max(1.0);
            col()
                .key("ocr-preview-zoom-scroll")
                .w_full()
                .h_full()
                .scroll(ScrollSpec::default())
                .scroll_xy()
                .child(
                    el().key("ocr-preview-zoom-img")
                        .size(logical_w, logical_h)
                        .min_w(logical_w)
                        .min_h(logical_h)
                        .pixels(pixels),
                )
        } else {
            el().key("ocr-preview-fit")
                .w_full()
                .h_full()
                .pixels_fit(pixels, SurfaceFit::Fit)
        };
        col()
            .w_full()
            .h_full()
            .radius(8.0)
            .fill(t.toolbar_bg)
            .border(1.0, t.border)
            .clip_rounded(8.0)
            .child(img_el.grow(1.0).min_h(0.0))
            .child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px(10.0)
                    .py(5.0)
                    .fill(t.surface_container)
                    .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
                    .child(
                        text(if s.ocr_session.running {
                            "正在识别..."
                        } else if s.ocr_session.preview_zoomed {
                            "1:1 原图查看"
                        } else {
                            "自适应预览"
                        })
                        .font(typo::LABEL_SM)
                        .color(t.text_secondary),
                    )
                    .child(
                        text(format!("{w} × {h}"))
                            .font(typo::LABEL_SM)
                            .color(t.text_secondary),
                    ),
            )
    } else if let Some((w, h)) = s.ocr_session.image_size {
        col()
            .w_full()
            .px(16.0)
            .py(24.0)
            .center()
            .gap(8.0)
            .radius(8.0)
            .fill(t.toolbar_bg)
            .border(1.0, t.border)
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
                    "可点击左下角按钮重新截图或从剪贴板导入图片"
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
            .radius(8.0)
            .fill(t.toolbar_bg)
            .border(1.0, t.border)
            .child(icon(&icons::CROP_FREE, 28.0).color(t.text_secondary))
            .child(
                text("尚未捕获截图")
                    .font(typo::TITLE_SM)
                    .color(t.text_primary),
            )
            .child(
                text("点击下方「重新截图」或「导入剪贴板图片」开始 OCR 识别")
                    .font(typo::BODY_MD)
                    .color(t.text_secondary)
                    .wrap(),
            )
    };

    let mut left_pane = col()
        .grow(1.0)
        .min_w(0.0)
        .px(24.0)
        .py(24.0)
        .center()
        .fill(t.window_bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(preview_card);
    left_pane = if s.is_demo_scene {
        left_pane.min_h(260.0)
    } else {
        left_pane.h_full().min_h(0.0)
    };

    // Right Pane — Top Control Bar + Result Area
    let lang_select = select_dropdown(
        "ocr-lang-select",
        OCR_LANG_OPTIONS,
        s.ocr_lang_idx,
        false,
        s.ocr_dropdown == Some("ocr-lang-select"),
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
            .on_press(move |st: &mut SlexAppState| st.ocr_mode = mode);
        if active {
            b = b
                .fill(t.active_tab_bg)
                .border(1.0, t.border)
                .child(text(label).font(typo::LABEL_SM).color(t.text_primary));
        } else {
            b = b
                .fill(Color::TRANSPARENT)
                .hover_fill(t.hover_bg)
                .child(text(label).font(typo::LABEL_SM).color(t.text_secondary));
        }
        b
    };

    let pin_icon = if s.ocr_pinned {
        &icons::PUSH_PIN_FILLED
    } else {
        &icons::PUSH_PIN
    };

    let mut right_top_actions = row().items_center().gap(4.0).child(icon_button_tx(
        "ocr-send-to-translator",
        &icons::TRANSLATE,
        16.0,
        "发送到翻译窗口",
        false,
        t,
        SlexAppState::send_ocr_to_translator,
    ));

    if s.is_demo_scene {
        right_top_actions = right_top_actions.child(icon_button(
            "ocr-pin",
            pin_icon,
            16.0,
            "窗口置顶",
            s.ocr_pinned,
            t,
            SlexAppState::toggle_ocr_pinned,
        ));
    }

    let right_top_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .px(16.0)
        .py(8.0)
        .fill(t.toolbar_bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(lang_select)
                .child(v_divider(16.0, t))
                .child(
                    row()
                        .items_center()
                        .gap(4.0)
                        .child(seg_btn(
                            "ocr-mode-original",
                            "原文",
                            OcrOutputMode::Original,
                        ))
                        .child(seg_btn(
                            "ocr-mode-translated",
                            "译文",
                            OcrOutputMode::Translated,
                        )),
                ),
        )
        .child(right_top_actions);

    let result_content = s.ocr_session.error.as_deref().map_or_else(
        || {
            let raw = s.current_ocr_display_text();
            let (display, muted) = if s.ocr_session.running {
                ("正在识别图像文本...", true)
            } else if raw.is_empty() {
                (
                    match s.ocr_mode {
                        OcrOutputMode::Original => "等待 OCR 识别结果...",
                        OcrOutputMode::Translated => "等待 OCR 译文结果...",
                    },
                    true,
                )
            } else {
                (raw, false)
            };
            col()
                .key("ocr-result-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    text(display)
                        .key("ocr-result-text")
                        .font(body_font)
                        .color(if muted {
                            t.text_secondary
                        } else {
                            t.text_primary
                        })
                        .wrap()
                        .selectable(!muted),
                )
        },
        |err| {
            col()
                .key("ocr-result-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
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

    let mut ocr_actions = row().w_full().items_center().justify_end().gap(4.0);
    if s.is_demo_scene {
        ocr_actions = ocr_actions.child(icon_button(
            "ocr-speak",
            &icons::VOLUME_UP,
            16.0,
            "朗读",
            false,
            t,
            |_| {},
        ));
    }
    ocr_actions = ocr_actions.child(copy_button(
        "ocr-copy",
        s.ocr_copied_feedback,
        t,
        SlexAppState::trigger_copy_ocr,
    ));

    let mut right_body = col()
        .w_full()
        .grow(1.0)
        .px(16.0)
        .py(16.0)
        .justify_between()
        .gap(12.0)
        .fill(t.window_bg)
        .child(result_content)
        .child(ocr_actions);
    right_body = if s.is_demo_scene {
        right_body.min_h(210.0)
    } else {
        right_body.min_h(0.0)
    };

    let mut right_pane = col()
        .grow(1.0)
        .min_w(0.0)
        .fill(t.window_bg)
        .child(right_top_bar)
        .child(right_body);
    if !s.is_demo_scene {
        right_pane = right_pane.h_full().min_h(0.0);
    }

    let split_body = row().w_full().child(left_pane).child(right_pane);

    let dims_label = s
        .ocr_session
        .image_size
        .map_or_else(|| "-- × --".into(), |(w, h)| format!("{w} × {h}"));

    // Bottom Footer Bar
    let image_tools = row()
        .items_center()
        .gap(4.0)
        .child(icon_button_tx(
            "ocr-recapture",
            &icons::CROP_FREE,
            16.0,
            "框选截图",
            false,
            t,
            |st, tx| {
                let mode = if st.ocr_auto_translate {
                    OcrMode::TranslateAndShow
                } else {
                    OcrMode::SilentCopyToClipboard
                };
                st.start_region_capture(mode, tx);
            },
        ))
        .child(icon_button(
            "ocr-import-image",
            &icons::IMAGE,
            16.0,
            "导入剪贴板图片",
            false,
            t,
            SlexAppState::import_clipboard_image_for_ocr,
        ))
        .child(icon_button(
            "ocr-zoom",
            &icons::ZOOM_IN,
            16.0,
            if s.ocr_session.preview_zoomed {
                "退出 1:1 放大"
            } else {
                "1:1 放大查看"
            },
            s.ocr_session.preview_zoomed,
            t,
            |st| {
                if st.ocr_session.preview_pixels.is_some() {
                    st.ocr_session.preview_zoomed = !st.ocr_session.preview_zoomed;
                } else {
                    st.ocr_notice = Some("请先截图或导入图片后再放大查看".into());
                }
            },
        ))
        .child(el().px(4.0).child(v_divider(14.0, t)))
        .child(
            text(dims_label)
                .font(typo::LABEL_SM)
                .color(t.text_secondary),
        );

    let mut engine_tabs = row().items_center().gap(4.0).pr(16.0);
    let mut prev_group: Option<OcrGroup> = None;
    for (idx, eng) in s.ocr_engines.iter().enumerate() {
        if prev_group == Some(OcrGroup::Local) && eng.group == OcrGroup::Vlm {
            engine_tabs = engine_tabs.child(el().px(4.0).child(v_divider(14.0, t)));
        }
        prev_group = Some(eng.group);
        let active = idx == s.active_ocr_engine_idx;
        engine_tabs = engine_tabs.child(source_tab_pill(
            format!("ocr-engine-tab-{}", eng.id),
            &eng.name,
            active,
            t,
            move |st| st.select_ocr_engine(idx),
        ));
    }

    let engine_scroll = row()
        .key("ocr-engine-tabs")
        .grow(1.0)
        .min_w(0.0)
        .scroll_x()
        .clip_soft(0.0)
        .child(engine_tabs);

    let more_btn = icon_button(
        "ocr-more-engines",
        &icons::MORE_HORIZ,
        18.0,
        "更多与管理引擎",
        s.ocr_popover_open,
        t,
        |st| st.ocr_popover_open = !st.ocr_popover_open,
    );

    if s.ocr_popover_open {
        layer.push(build_ocr_engines_popover(s, t));
    }

    let footer = row()
        .w_full()
        .items_center()
        .gap(12.0)
        .px(16.0)
        .py(8.0)
        .fill(t.toolbar_bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(image_tools)
        .child(v_divider(16.0, t))
        .child(engine_scroll)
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
            .radius(12.0)
            .fill(t.window_bg)
            .border(1.0, t.border)
            .clip_rounded(12.0)
            .child(drag_header);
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
        .fill(t.window_bg)
        .border(1.0, t.border)
        .shadow(t.popover_shadow.0, t.popover_shadow.1, t.popover_shadow.2)
        .anchored("ocr-more-engines", Side::Top, Align::End, 8.0)
        .on_escape(|st: &mut SlexAppState, _tx: &mut rune::Tx| st.ocr_popover_open = false)
        .child(search_box)
        .child(list_scroll)
        .child(footer)
}
