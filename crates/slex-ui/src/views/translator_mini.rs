use rune::tok::motion;
use rune::{
    Align, Color, El, ScrollSpec, Side, SystemMaterial, Transition, Tx, col, el, icon, row, text,
    text_input,
};

use crate::components::{
    ProviderTabStatus, icon_button, icon_button_tx, push_prompt_picker_popover,
    select_dropdown_labeled_with_side, source_tab_pill_with_menu, status_banner,
    toolbar_copy_button, v_divider,
};
use crate::icons;
use crate::state::{
    SOURCE_LANG_CHOICES, SettingsTab, SlexAppState, SourceGroup, TARGET_LANG_CHOICES,
    TranslationPhase, choice_index_for_language,
};
use crate::theme::{SlexTheme, typo};
use crate::windows;

/// Screens 1 & 2: Slex — 桌面轻量翻译小窗 (Light & Dark).
pub fn view_translator_mini(s: &SlexAppState, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    let body_font = typo::body_lg(s.mini_body_font_size());
    let show_lower = s.should_show_mini_lower_panel();

    // Band 1 — Source Text Input (borderless scrollable textarea)
    let source_input_el = text_input(&s.source_input, body_font)
        .key("mini-source-input")
        .label("输入需要翻译的文本")
        .placeholder("输入或粘贴需要翻译的文本...", t.text_secondary)
        .color(t.text_primary)
        .w_full()
        .min_h(if s.is_demo_scene { 104.0 } else { 44.0 })
        .on_edit(|st: &mut SlexAppState| &mut st.source_input)
        .on_submit(|st: &mut SlexAppState, _tx: &mut rune::Tx| st.trigger_translate());

    let source_pane = if s.is_demo_scene {
        col().w_full().px(24.0).py(24.0).fill(t.window_bg).child(
            col()
                .key("mini-source-scroll")
                .w_full()
                .max_h(160.0)
                .scroll(ScrollSpec::default())
                .child(source_input_el),
        )
    } else {
        let mut pane = col()
            .w_full()
            .grow(1.0)
            .min_h(64.0)
            .px(20.0)
            .py(12.0)
            .fill(t.window_bg);
        if show_lower {
            pane = pane.max_h(132.0);
        }
        pane.child(
            col()
                .key("mini-source-scroll")
                .w_full()
                .h_full()
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(source_input_el),
        )
    };

    // Band 2 — Middle Language & Utility Bar
    let lang_dropdown_side = if show_lower { Side::Bottom } else { Side::Top };
    let src_labels: Vec<&str> = SOURCE_LANG_CHOICES.iter().map(|(_, l)| *l).collect();
    let src_display = s.source_lang_display();
    let src_idx = choice_index_for_language(SOURCE_LANG_CHOICES, &s.source_lang);
    let src_select = select_dropdown_labeled_with_side(
        "mini-source-lang",
        &src_display,
        &src_labels,
        src_idx,
        false,
        s.mini_dropdown == Some("mini-source-lang"),
        lang_dropdown_side,
        t,
        layer,
        |st| {
            st.mini_dropdown = if st.mini_dropdown == Some("mini-source-lang") {
                None
            } else {
                Some("mini-source-lang")
            };
        },
        |st| st.mini_dropdown = None,
        |st, idx| {
            if let Some((lang, _)) = SOURCE_LANG_CHOICES.get(idx) {
                st.set_mini_source_lang(lang.clone());
            }
            st.mini_dropdown = None;
            st.trigger_translate();
        },
    );

    let swap_btn = icon_button(
        "mini-swap-lang",
        &icons::SWAP_HORIZ,
        16.0,
        "交换语言",
        false,
        t,
        SlexAppState::swap_languages,
    );

    let dst_labels: Vec<&str> = TARGET_LANG_CHOICES.iter().map(|(_, l)| *l).collect();
    let dst_display = s.target_lang_display();
    let dst_idx = choice_index_for_language(TARGET_LANG_CHOICES, &s.target_lang);
    let dst_select = select_dropdown_labeled_with_side(
        "mini-target-lang",
        &dst_display,
        &dst_labels,
        dst_idx,
        false,
        s.mini_dropdown == Some("mini-target-lang"),
        lang_dropdown_side,
        t,
        layer,
        |st| {
            st.mini_dropdown = if st.mini_dropdown == Some("mini-target-lang") {
                None
            } else {
                Some("mini-target-lang")
            };
        },
        |st| st.mini_dropdown = None,
        |st, idx| {
            if let Some((lang, _)) = TARGET_LANG_CHOICES.get(idx) {
                st.set_mini_target_lang(lang.clone());
            }
            st.mini_dropdown = None;
            st.trigger_translate();
        },
    );

    let pin_icon = if s.mini_pinned {
        &icons::PUSH_PIN_FILLED
    } else {
        &icons::PUSH_PIN
    };

    let active_provider = s.active_provider();

    let mut right_actions = row().items_center().gap(6.0);
    if !s.is_demo_scene {
        if active_provider.is_some_and(|p| p.streaming) {
            right_actions = right_actions.child(
                text("翻译中...")
                    .key("mini-latency-badge")
                    .font(typo::LABEL_SM)
                    .color(t.text_secondary),
            );
        } else if let Some(p) = active_provider.filter(|p| !p.translation.is_empty()) {
            let badge_text = match (p.from_cache, p.latency_ms) {
                (true, Some(0) | None) => Some("缓存".to_string()),
                (true, Some(ms)) => Some(format!("缓存 · {ms} ms")),
                (false, Some(ms)) => Some(format!("{ms} ms")),
                (false, None) => None,
            };
            if let Some(label) = badge_text {
                right_actions = right_actions.child(
                    text(label)
                        .key("mini-latency-badge")
                        .font(typo::LABEL_SM)
                        .color(t.text_secondary),
                );
            }
            if p.from_cache && p.completed && !p.streaming && s.active_request_id.is_some() {
                right_actions = right_actions.child(icon_button(
                    "mini-refresh-provider",
                    &icons::REFRESH,
                    14.0,
                    "绕过缓存重新翻译",
                    false,
                    t,
                    SlexAppState::retry_active_provider,
                ));
            }
        }
    }
    right_actions = right_actions.child(toolbar_copy_button(
        "mini-copy-result",
        s.copied_feedback,
        t,
        SlexAppState::trigger_copy_mini,
    ));
    if s.is_demo_scene {
        right_actions = right_actions.child(icon_button(
            "mini-speak-source",
            &icons::VOLUME_UP,
            16.0,
            "朗读原文",
            false,
            t,
            |_| {},
        ));
    }
    right_actions = right_actions.child(icon_button(
        "mini-clear-source",
        &icons::CLOSE,
        16.0,
        "清空",
        false,
        t,
        SlexAppState::clear_source,
    ));

    if s.is_demo_scene {
        right_actions = right_actions
            .child(el().px(4.0).child(v_divider(16.0, t)))
            .child(icon_button(
                "mini-pin",
                pin_icon,
                16.0,
                "窗口置顶",
                s.mini_pinned,
                t,
                SlexAppState::toggle_mini_pinned,
            ));
    }

    let middle_border = if show_lower {
        [1.0, 0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0, 0.0]
    };

    let middle_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(8.0)
        .px(20.0)
        .py(8.0)
        .fill(t.toolbar_bg)
        .border_sides(middle_border, t.border)
        .child(
            row()
                .items_center()
                .gap(4.0)
                .child(src_select)
                .child(swap_btn)
                .child(dst_select),
        )
        .child(right_actions);

    // Band 3 — Translation Result Area (padding: 24px, min-height: 156px, scrollable + selectable)
    let result_content = active_provider
        .and_then(|p| p.error.as_deref())
        .map_or_else(
            || {
                let (result_str, is_placeholder) = active_provider.map_or(
                    ("未启用任何翻译来源，请在设置中启用", true),
                    |p| {
                        if !p.translation.is_empty() {
                            (p.translation.as_str(), false)
                        } else if p.streaming
                            || s.auto_translate_due_at.is_some()
                            || matches!(
                                s.translation_phase,
                                TranslationPhase::Submitting | TranslationPhase::Streaming
                            )
                        {
                            ("正在翻译...", true)
                        } else {
                            ("等待输入需要翻译的文本...", true)
                        }
                    },
                );
                let text_color = if is_placeholder {
                    t.text_secondary
                } else {
                    t.text_primary
                };
                let mut scroll_box = col()
                    .key("mini-result-scroll")
                    .grow(1.0)
                    .min_w(0.0)
                    .min_h(0.0)
                    .scroll(ScrollSpec::default())
                    .child(
                        text(result_str)
                            .key("mini-result-text")
                            .font(body_font)
                            .color(text_color)
                            .wrap()
                            .selectable(!is_placeholder),
                    );
                if !s.is_demo_scene {
                    scroll_box = scroll_box.h_full();
                }
                scroll_box
            },
            |err| {
                let mut err_box = col()
                    .key("mini-result-scroll")
                    .grow(1.0)
                    .min_w(0.0)
                    .min_h(0.0)
                    .gap(8.0)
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
                    .child(
                        row()
                            .key("mini-retry-provider")
                            .role("button")
                            .label("重试当前翻译源")
                            .focusable(true)
                            .px(10.0)
                            .py(4.0)
                            .radius(6.0)
                            .fill(t.surface_container)
                            .hover_fill(t.hover_bg)
                            .border(1.0, t.border)
                            .motion(motion::SNAPPY)
                            .on_press(SlexAppState::retry_active_provider)
                            .child(text("重试").font(typo::LABEL_LG).color(t.text_primary)),
                    );
                if !s.is_demo_scene {
                    err_box = err_box.h_full();
                }
                err_box
            },
        );

    let result_pane = if s.is_demo_scene {
        row()
            .w_full()
            .min_h(156.0)
            .px(24.0)
            .py(24.0)
            .gap(12.0)
            .items_start()
            .justify_between()
            .fill(t.window_bg)
            .child(result_content)
            .child(icon_button(
                "mini-speak-target",
                &icons::VOLUME_UP,
                16.0,
                "朗读译文",
                false,
                t,
                |_| {},
            ))
    } else {
        row()
            .w_full()
            .grow(1.0)
            .min_h(64.0)
            .px(20.0)
            .py(12.0)
            .items_start()
            .fill(t.window_bg)
            .child(result_content)
    };

    // Band 4 — Bottom Source Switcher Bar
    let visible_providers = s.enabled_providers();
    let active_id = s.active_provider().map(|p| p.id.as_str());
    let mut tabs_row = row().items_center().gap(4.0).pr(16.0);
    let mut prev_group: Option<SourceGroup> = None;
    for p in &visible_providers {
        if prev_group == Some(SourceGroup::Engine) && p.group == SourceGroup::Ai {
            tabs_row = tabs_row.child(el().px(4.0).child(v_divider(14.0, t)));
        }
        prev_group = Some(p.group);
        let active = active_id == Some(p.id.as_str());
        let status = if p.error.is_some() {
            ProviderTabStatus::Error
        } else if p.streaming {
            ProviderTabStatus::Streaming
        } else if p.completed && !p.translation.is_empty() {
            ProviderTabStatus::Ready
        } else {
            ProviderTabStatus::Idle
        };
        let provider_id = p.id.clone();
        let is_llm = p.group == SourceGroup::Ai;
        let dropdown_open =
            s.mini_prompt_dropdown_provider_id.as_deref() == Some(p.id.as_str());
        let prompt_badge = if is_llm {
            s.translation_prompt_name(p.active_prompt_id.as_deref())
        } else {
            None
        };
        tabs_row = tabs_row.child(source_tab_pill_with_menu(
            format!("mini-source-tab-{}", p.id),
            &p.name,
            active,
            status,
            is_llm,
            dropdown_open,
            prompt_badge,
            t,
            move |st| {
                if active && is_llm {
                    st.mini_dropdown = None;
                    st.sources_popover_open = false;
                    st.mini_prompt_dropdown_provider_id =
                        if st.mini_prompt_dropdown_provider_id.as_deref()
                            == Some(provider_id.as_str())
                        {
                            None
                        } else {
                            Some(provider_id.clone())
                        };
                } else {
                    st.select_provider_by_id(&provider_id);
                }
            },
        ));
    }

    if visible_providers.is_empty() {
        tabs_row = tabs_row.child(
            text("暂无已启用来源")
                .font(typo::LABEL_LG)
                .color(t.text_secondary),
        );
    }

    let tabs_scroll = row()
        .key("mini-source-tabs")
        .grow(1.0)
        .min_w(0.0)
        .scroll_x()
        .clip_soft(0.0)
        .child(tabs_row);

    if show_lower
        && let Some(open_pid) = s.mini_prompt_dropdown_provider_id.clone()
        && active_id == Some(open_pid.as_str())
        && let Some(open_provider) = visible_providers
            .iter()
            .find(|p| p.id == open_pid && p.group == SourceGroup::Ai)
    {
        let presets: Vec<(String, String)> = s
            .config
            .prompts
            .translation
            .iter()
            .map(|pr| (pr.id.clone(), pr.name.clone()))
            .collect();
        let resolved_active_prompt = s
            .config
            .prompts
            .resolve_active_translation_prompt_id(open_provider.active_prompt_id.as_deref());
        let anchor_key = format!("mini-source-tab-{open_pid}");
        let pid_for_select = open_pid.clone();
        push_prompt_picker_popover(
            &anchor_key,
            "mini-prompt-picker",
            &presets,
            resolved_active_prompt,
            t,
            layer,
            |st| st.mini_prompt_dropdown_provider_id = None,
            move |st, prompt_id| {
                st.select_translator_prompt_quick(&pid_for_select, prompt_id.as_deref());
            },
            |st, tx| {
                st.mini_prompt_dropdown_provider_id = None;
                windows::open_settings_window(st, SettingsTab::Sources, tx);
            },
        );
    }

    let more_btn = icon_button(
        "mini-more-sources",
        &icons::MORE_HORIZ,
        18.0,
        "更多与管理来源",
        s.sources_popover_open,
        t,
        |st| {
            st.mini_prompt_dropdown_provider_id = None;
            st.sources_popover_open = !st.sources_popover_open;
        },
    );

    if show_lower && s.sources_popover_open {
        layer.push(
            el().key("mini-sources-popover-backdrop")
                .w_full()
                .h_full()
                .anchored_backdrop("mini-more-sources")
                .on_press(|st: &mut SlexAppState| st.sources_popover_open = false),
        );
        layer.push(build_sources_popover(s, t));
    }

    let bottom_bar = row()
        .w_full()
        .items_center()
        .gap(8.0)
        .px(24.0)
        .py(8.0)
        .fill(t.toolbar_bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(tabs_scroll)
        .child(v_divider(16.0, t))
        .child(more_btn);

    // Production frameless translucent window vs Stitch headless demo scene
    if !s.is_demo_scene {
        let drag_header = row()
            .key("mini-titlebar")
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
                    .child(
                        row()
                            .size(18.0, 18.0)
                            .center()
                            .radius(4.0)
                            .fill(t.primary)
                            .child(icon(&icons::APP_LOGO, 14.0).color(t.on_primary)),
                    )
                    .child(text("Slex").font(typo::TITLE_SM).color(t.text_primary)),
            )
            .child(
                row()
                    .items_center()
                    .gap(2.0)
                    .child(icon_button_tx(
                        "mini-open-ocr",
                        &icons::DOCUMENT_SCANNER,
                        15.0,
                        "打开 OCR 窗口",
                        false,
                        t,
                        windows::open_ocr_window,
                    ))
                    .child(icon_button_tx(
                        "mini-open-settings",
                        &icons::TUNE,
                        15.0,
                        "打开设置窗口",
                        false,
                        t,
                        |st, tx| windows::open_settings_window(st, SettingsTab::General, tx),
                    ))
                    .child(icon_button(
                        "mini-pin",
                        pin_icon,
                        15.0,
                        "窗口置顶",
                        s.mini_pinned,
                        t,
                        SlexAppState::toggle_mini_pinned,
                    ))
                    .child(icon_button_tx(
                        "mini-close",
                        &icons::CLOSE,
                        15.0,
                        "关闭窗口",
                        false,
                        t,
                        |st, tx| {
                            if st.has_global_recovery_entry {
                                if let Some(w) = &st.mini_window {
                                    w.hide();
                                }
                            } else {
                                tx.quit();
                            }
                        },
                    )),
            );

        let mut surface = col()
            .key("mini-window-card")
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

        if let Some(notice) = s.mini_banner_notice() {
            surface = surface.child(status_banner(notice, t, SlexAppState::dismiss_mini_notice));
        }

        surface = surface.child(source_pane).child(middle_bar);
        if show_lower {
            let lower_panel = col()
                .key("mini-lower-panel")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .transition(
                    Transition::offset(0.0, -8.0)
                        .combined(Transition::opacity())
                        .springs(motion::pair::SNAP),
                )
                .child(result_pane)
                .child(bottom_bar);
            surface = surface.child(lower_panel);
        }
        return surface;
    }

    // Headless Stitch demo scene layout
    let mut card = col()
        .key("mini-window-card")
        .w_full()
        .max_w(s.mini_max_width())
        .radius(12.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .shadow(t.window_shadow.0, t.window_shadow.1, t.window_shadow.2)
        .clip_rounded(12.0);

    if let Some(notice) = s.mini_banner_notice() {
        card = card.child(status_banner(notice, t, SlexAppState::dismiss_mini_notice));
    }

    card = card
        .child(source_pane)
        .child(middle_bar)
        .child(result_pane)
        .child(bottom_bar);

    col()
        .w_full()
        .h_full()
        .center()
        .px(20.0)
        .py(20.0)
        .fill(t.canvas_bg)
        .child(card)
}

fn build_sources_popover(s: &SlexAppState, t: &SlexTheme) -> El {
    let query = s.sources_search.text.trim().to_lowercase();
    let visible_providers = s.enabled_providers();
    let active_id = s.active_provider().map(|p| p.id.as_str());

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
            text_input(&s.sources_search, typo::LABEL_LG)
                .key("mini-sources-search")
                .label("搜索来源")
                .placeholder("搜索来源...", t.text_secondary)
                .color(t.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .on_edit(|st: &mut SlexAppState| &mut st.sources_search),
        );

    let mut list = col().w_full().gap(2.0);
    let mut matched = 0usize;
    for p in &visible_providers {
        if !query.is_empty() && !p.name.to_lowercase().contains(&query) {
            continue;
        }
        matched += 1;
        let selected = active_id == Some(p.id.as_str());
        let dot_color = if selected { t.primary } else { t.border };
        let row_bg = if selected {
            t.surface_container
        } else {
            Color::TRANSPARENT
        };
        let pid = p.id.clone();
        list = list.child(
            row()
                .key(format!("mini-pop-src-{}", p.id))
                .role("menuitem")
                .label(&p.name)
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
                .on_press(move |st: &mut SlexAppState| st.select_provider_by_id(&pid))
                .child(
                    row()
                        .items_center()
                        .gap(8.0)
                        .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
                        .child(text(&p.name).font(typo::LABEL_LG).color(t.text_primary)),
                )
                .child(
                    text(p.group.badge())
                        .font(typo::LABEL_SM)
                        .color(t.text_secondary),
                ),
        );
    }

    if matched == 0 {
        list = list.child(
            row().w_full().center().py(16.0).child(
                text("无匹配来源")
                    .font(typo::LABEL_LG)
                    .color(t.text_secondary),
            ),
        );
    }

    let list_scroll = col()
        .key("mini-pop-list")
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
            text(format!("共 {} 个来源", visible_providers.len()))
                .font(typo::LABEL_SM)
                .color(t.text_secondary),
        )
        .child(
            row()
                .key("mini-manage-sources")
                .role("button")
                .label("管理排序")
                .focusable(true)
                .px(6.0)
                .py(2.0)
                .radius(4.0)
                .hover_fill(t.hover_bg)
                .on_press(|st: &mut SlexAppState, tx: &mut Tx| {
                    windows::open_settings_window(st, SettingsTab::Sources, tx);
                })
                .child(text("管理排序").font(typo::LABEL_SM).color(t.text_primary)),
        );

    col()
        .key("mini-sources-popover")
        .w(240.0)
        .px(8.0)
        .py(8.0)
        .gap(8.0)
        .radius(12.0)
        .fill(t.window_bg.alpha(1.0))
        .border(1.0, t.border)
        .shadow(t.popover_shadow.0, t.popover_shadow.1, t.popover_shadow.2)
        .anchored("mini-more-sources", Side::Top, Align::End, 8.0)
        .on_escape(|st: &mut SlexAppState, _tx: &mut rune::Tx| st.sources_popover_open = false)
        .child(search_box)
        .child(list_scroll)
        .child(footer)
}
