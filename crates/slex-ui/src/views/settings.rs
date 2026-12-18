use rune::tok::motion;
use rune::{Color, El, ScrollSpec, SystemMaterial, col, el, icon, row, text};

use crate::components::{
    h_divider, icon_button_tx, kbd_pill, select_dropdown, select_dropdown_labeled, setting_row,
    settings_group, status_banner, toggle_switch,
};
use crate::icons;
use crate::shell;
use crate::state::{
    ActiveScreen, ConfigSaveState, SETTINGS_DEFAULT_SOURCE_CHOICES,
    SETTINGS_DEFAULT_TARGET_CHOICES, SETTINGS_FONT_SIZE_OPTS, SETTINGS_LOCAL_OCR_OPTS,
    SETTINGS_MINI_WIDTH_OPTS, SETTINGS_OCR_COMBO_OPTS, SETTINGS_PROXY_OPTS, SETTINGS_THEME_OPTS,
    SettingsTab, SlexAppState, choice_index_for_language, language_label,
};
use crate::theme::{SlexTheme, typo};

/// Screens 4–8: Slex — 配置与设置中心 (General, Sources, OCR, Shortcuts, Appearance).
pub fn view_settings(s: &SlexAppState, tab: SettingsTab, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    // Left Sidebar (224px)
    let brand_header = row()
        .w_full()
        .items_center()
        .justify_between()
        .px(8.0)
        .py(8.0)
        .window_drag()
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(
                    row()
                        .size(20.0, 20.0)
                        .center()
                        .radius(4.0)
                        .fill(t.primary)
                        .child(text("S").font(typo::LABEL_SM).color(t.on_primary)),
                )
                .child(text("Slex").font(typo::TITLE_MD).color(t.text_primary)),
        )
        .child(
            text(concat!("v", env!("CARGO_PKG_VERSION")))
                .font(typo::LABEL_SM)
                .color(t.text_secondary),
        );

    let mut nav_list = col().w_full().gap(4.0);
    for item in SettingsTab::ALL {
        let active = item == tab;
        let ic = match item {
            SettingsTab::General => &icons::TUNE,
            SettingsTab::Sources => &icons::TRANSLATE,
            SettingsTab::Ocr => &icons::DOCUMENT_SCANNER,
            SettingsTab::Shortcuts => &icons::KEYBOARD,
            SettingsTab::Appearance => &icons::CONTRAST,
        };
        let fg = if active {
            t.text_primary
        } else {
            t.text_secondary
        };

        let mut btn = row()
            .key(item.key())
            .role("tab")
            .label(item.title())
            .focusable(true)
            .w_full()
            .items_center()
            .justify_between()
            .px(12.0)
            .py(8.0)
            .radius(8.0)
            .motion(motion::SNAPPY)
            .on_press(move |st: &mut SlexAppState| {
                st.settings_dropdown = None;
                st.settings_tab = item;
                if st.is_demo_scene {
                    st.screen = ActiveScreen::Settings(item);
                }
            })
            .child(
                row()
                    .items_center()
                    .gap(10.0)
                    .child(icon(ic, 17.0).color(fg))
                    .child(text(item.title()).font(typo::LABEL_LG).color(fg)),
            );

        if active {
            btn = btn
                .fill(t.active_tab_bg)
                .border(1.0, t.border)
                .shadow(t.tab_shadow.0, t.tab_shadow.1, t.tab_shadow.2)
                .child(el().size(6.0, 6.0).radius(3.0).fill(t.primary));
        } else {
            btn = btn.fill(Color::TRANSPARENT).hover_fill(t.hover_bg);
        }
        nav_list = nav_list.child(btn);
    }

    let platform_name = if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    };

    let sidebar_footer = row()
        .w_full()
        .items_center()
        .justify_between()
        .pt(12.0)
        .px(4.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(
            row()
                .key("settings-reset-defaults")
                .role("button")
                .label("恢复默认")
                .focusable(true)
                .items_center()
                .gap(4.0)
                .px(6.0)
                .py(4.0)
                .radius(4.0)
                .hover_fill(t.hover_bg)
                .on_press(SlexAppState::reset_settings_defaults)
                .child(icon(&icons::RESTART_ALT, 15.0).color(t.text_secondary))
                .child(
                    text("恢复默认")
                        .font(typo::LABEL_SM)
                        .color(t.text_secondary),
                ),
        )
        .child(
            text(platform_name)
                .font(typo::LABEL_SM)
                .color(t.text_secondary),
        );

    let sidebar = col()
        .w(224.0)
        .h_full()
        .px(12.0)
        .py(12.0)
        .justify_between()
        .fill(t.toolbar_bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(col().w_full().gap(16.0).child(brand_header).child(nav_list))
        .child(sidebar_footer);

    // Right Content Area
    let save_label = match s.config_save_state {
        ConfigSaveState::Applying => "应用中...",
        ConfigSaveState::Saved => "已保存",
        ConfigSaveState::Idle | ConfigSaveState::Failed => "保存配置",
    };
    let save_btn = row()
        .key("settings-save")
        .role("button")
        .label(save_label)
        .focusable(true)
        .items_center()
        .gap(5.0)
        .px(12.0)
        .py(6.0)
        .radius(4.0)
        .fill(t.primary)
        .hover_fill(t.primary_hover)
        .motion(motion::SNAPPY)
        .on_press(SlexAppState::save_config)
        .child(text(save_label).font(typo::LABEL_LG).color(t.on_primary));

    let mut header_actions = row().items_center().gap(8.0).child(save_btn);
    if !s.is_demo_scene {
        header_actions = header_actions.child(icon_button_tx(
            "settings-close",
            &icons::CLOSE,
            16.0,
            "关闭设置窗口",
            false,
            t,
            |_st, tx| tx.close_window(),
        ));
    }

    let content_header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(16.0)
        .px(24.0)
        .py(16.0)
        .fill(t.window_bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            col()
                .grow(1.0)
                .gap(2.0)
                .window_drag()
                .child(
                    text(tab.title())
                        .font(typo::HEADLINE_MD)
                        .color(t.text_primary),
                )
                .child(
                    text(tab.subtitle())
                        .font(typo::BODY_MD)
                        .color(t.text_secondary),
                ),
        )
        .child(header_actions);

    let tab_body = match tab {
        SettingsTab::General => view_general_tab(s, t, layer),
        SettingsTab::Sources => view_sources_tab(s, t),
        SettingsTab::Ocr => view_ocr_tab(s, t, layer),
        SettingsTab::Shortcuts => view_shortcuts_tab(s, t),
        SettingsTab::Appearance => view_appearance_tab(s, t, layer),
    };

    let body_scroll = col()
        .key("settings-body-scroll")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec::default())
        .px(24.0)
        .py(20.0)
        .gap(18.0)
        .child(tab_body);

    let mut content_pane = col()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .fill(t.window_bg)
        .child(content_header);

    if let Some(notice) = s.settings_banner_notice() {
        content_pane = content_pane.child(status_banner(
            notice,
            t,
            SlexAppState::dismiss_settings_notice,
        ));
    }

    content_pane = content_pane.child(body_scroll);

    if !s.is_demo_scene {
        return row()
            .key("settings-window-card")
            .w_full()
            .h_full()
            .radius(12.0)
            .fill(t.window_bg)
            .border(1.0, t.border)
            .clip_rounded(12.0)
            .system_material(SystemMaterial::Popover)
            .child(sidebar)
            .child(content_pane);
    }

    let shell = row()
        .key("settings-window-card")
        .w_full()
        .max_w(960.0)
        .h(620.0)
        .radius(12.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .shadow(t.window_shadow.0, t.window_shadow.1, t.window_shadow.2)
        .clip_rounded(12.0)
        .child(sidebar)
        .child(content_pane);

    col()
        .w_full()
        .h_full()
        .center()
        .px(20.0)
        .py(20.0)
        .fill(t.canvas_bg)
        .child(shell)
}

fn view_general_tab(s: &SlexAppState, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    let src_labels: Vec<&str> = SETTINGS_DEFAULT_SOURCE_CHOICES
        .iter()
        .map(|(_, l)| *l)
        .collect();
    let src_idx =
        choice_index_for_language(SETTINGS_DEFAULT_SOURCE_CHOICES, &s.general_source_lang);

    let dst_labels: Vec<&str> = SETTINGS_DEFAULT_TARGET_CHOICES
        .iter()
        .map(|(_, l)| *l)
        .collect();
    let dst_idx =
        choice_index_for_language(SETTINGS_DEFAULT_TARGET_CHOICES, &s.general_target_lang);

    let lang_group = settings_group(
        "语言偏好",
        vec![
            setting_row(
                "默认源语言",
                Some("新建翻译时自动识别输入语种"),
                select_dropdown_labeled(
                    "set-general-source",
                    language_label(&s.general_source_lang),
                    &src_labels,
                    src_idx,
                    true,
                    s.settings_dropdown == Some("set-general-source"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-general-source"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        if let Some((lang, _)) = SETTINGS_DEFAULT_SOURCE_CHOICES.get(idx) {
                            st.general_source_lang = lang.clone();
                        }
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
            setting_row(
                "默认目标语言",
                Some("当源语言为中文时自动切换为英语"),
                select_dropdown_labeled(
                    "set-general-target",
                    language_label(&s.general_target_lang),
                    &dst_labels,
                    dst_idx,
                    true,
                    s.settings_dropdown == Some("set-general-target"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-general-target"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        if let Some((lang, _)) = SETTINGS_DEFAULT_TARGET_CHOICES.get(idx) {
                            st.general_target_lang = lang.clone();
                        }
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
        ],
        t,
    );

    let interaction_group = settings_group(
        "小窗与交互",
        vec![
            setting_row(
                "划词后自动弹出小窗",
                Some("选中文本后在光标旁显示轻量翻译浮窗"),
                toggle_switch(
                    "set-auto-popup",
                    "划词后自动弹出小窗",
                    s.auto_popup_on_select,
                    t,
                    |st| st.auto_popup_on_select = !st.auto_popup_on_select,
                ),
                t,
            ),
            setting_row(
                "翻译完成后自动复制译文",
                Some("将默认首选来源的翻译结果写入系统剪贴板"),
                toggle_switch(
                    "set-auto-copy",
                    "翻译完成后自动复制译文",
                    s.auto_copy_result,
                    t,
                    |st| st.auto_copy_result = !st.auto_copy_result,
                ),
                t,
            ),
            setting_row(
                "失焦自动收起窗口",
                Some("未开启置顶时，点击外部区域自动隐藏小窗"),
                toggle_switch(
                    "set-auto-hide",
                    "失焦自动收起窗口",
                    s.auto_hide_on_blur,
                    t,
                    |st| st.auto_hide_on_blur = !st.auto_hide_on_blur,
                ),
                t,
            ),
        ],
        t,
    );

    let network_group = settings_group(
        "网络与代理",
        vec![setting_row(
            "代理模式",
            Some("用于请求海外翻译引擎与 AI 模型接口"),
            select_dropdown(
                "set-proxy-mode",
                SETTINGS_PROXY_OPTS,
                s.proxy_mode_idx,
                true,
                s.settings_dropdown == Some("set-proxy-mode"),
                t,
                layer,
                |st| toggle_dropdown(st, "set-proxy-mode"),
                |st| st.settings_dropdown = None,
                |st, idx| {
                    st.proxy_mode_idx = idx;
                    st.settings_dropdown = None;
                },
            ),
            t,
        )],
        t,
    );

    col()
        .w_full()
        .gap(18.0)
        .child(lang_group)
        .child(interaction_group)
        .child(network_group)
}

fn view_sources_tab(s: &SlexAppState, t: &SlexTheme) -> El {
    let enabled_count = s.providers.iter().filter(|p| p.enabled).count();
    let total_count = s.providers.len();

    let top_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(16.0)
        .child(
            text(format!(
                "共配置 {total_count} 个来源，已启用 {enabled_count} 个。开关以控制小窗底栏启用的翻译来源。"
            ))
            .font(typo::BODY_MD)
            .color(t.text_secondary)
            .wrap()
            .grow(1.0)
            .min_w(0.0),
        )
        .child(
            row()
                .key("settings-add-source")
                .role("button")
                .label("添加自定义来源")
                .focusable(true)
                .items_center()
                .gap(6.0)
                .px(12.0)
                .py(6.0)
                .radius(4.0)
                .fill(t.toolbar_bg)
                .hover_fill(t.hover_bg)
                .border(1.0, t.border)
                .motion(motion::SNAPPY)
                .on_press(|st: &mut SlexAppState| {
                    let path_str = st.config_path.display().to_string();
                    st.settings_notice = Some(format!(
                        "自定义来源可在 {path_str} 的 [[translators]] 中配置"
                    ));
                })
                .child(icon(&icons::ADD, 15.0).color(t.text_primary))
                .child(text("添加自定义来源").font(typo::LABEL_LG).color(t.text_primary)),
        );

    let mut card = col()
        .w_full()
        .radius(8.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .clip_rounded(8.0);

    // In headless Stitch demo scene, display the 5 canonical featured rows; in production, render ALL configured providers.
    let demo_featured = ["deepl", "google", "openai", "claude", "deepseek"];
    let mut rendered = 0usize;

    for p in &s.providers {
        if s.is_demo_scene && !demo_featured.contains(&p.id.as_str()) {
            continue;
        }
        if rendered > 0 {
            card = card.child(h_divider(t));
        }
        rendered += 1;

        let dot_color = if p.enabled { t.primary } else { t.border };
        let display_name = if s.is_demo_scene && p.id == "google" {
            "Google Translate"
        } else {
            p.name.as_str()
        };
        let pid = p.id.clone();
        let switch_key = format!("src-toggle-{}", p.id);

        let track_bg = if p.enabled { t.primary } else { t.hover_bg };
        let knob_bg = if p.enabled { t.on_primary } else { t.window_bg };
        let knob_x = if p.enabled { 18.0 } else { 2.0 };
        let mut knob = el()
            .key(format!("{switch_key}-knob"))
            .size(20.0, 20.0)
            .radius(10.0)
            .fill(knob_bg)
            .absolute(knob_x, 2.0)
            .motion(motion::SNAPPY);
        if !p.enabled {
            knob = knob.border(1.0, t.border);
        }
        let switch_el = el()
            .key(switch_key)
            .role("switch")
            .label(display_name)
            .checked(p.enabled)
            .focusable(true)
            .size(40.0, 24.0)
            .radius(12.0)
            .fill(track_bg)
            .motion(motion::SNAPPY)
            .on_press(move |st: &mut SlexAppState| st.toggle_provider_enabled(&pid))
            .child(knob);

        card = card.child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(16.0)
                .px(16.0)
                .py(12.0)
                .child(
                    row()
                        .items_center()
                        .gap(12.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .child(el().size(8.0, 8.0).radius(4.0).fill(dot_color))
                        .child(
                            col()
                                .gap(2.0)
                                .grow(1.0)
                                .min_w(0.0)
                                .child(
                                    text(display_name)
                                        .font(typo::TITLE_SM)
                                        .color(t.text_primary),
                                )
                                .child(text(&p.meta).font(typo::LABEL_SM).color(t.text_secondary)),
                        ),
                )
                .child(switch_el),
        );
    }

    col().w_full().gap(16.0).child(top_bar).child(card)
}

fn view_ocr_tab(s: &SlexAppState, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    let local_group = settings_group(
        "本地识别引擎",
        vec![
            setting_row(
                "默认本地 OCR 引擎",
                Some("离线识别截图文本，零延迟响应"),
                select_dropdown(
                    "set-ocr-local",
                    SETTINGS_LOCAL_OCR_OPTS,
                    s.ocr_default_local_idx,
                    true,
                    s.settings_dropdown == Some("set-ocr-local"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-ocr-local"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        st.ocr_default_local_idx = idx;
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
            setting_row(
                "识别后自动翻译",
                Some("截图识别完成后自动切换至译文视图"),
                toggle_switch(
                    "set-ocr-auto-translate",
                    "识别后自动翻译",
                    s.ocr_auto_translate,
                    t,
                    |st| st.ocr_auto_translate = !st.ocr_auto_translate,
                ),
                t,
            ),
            setting_row(
                "智能合并换行段落",
                Some("去除 PDF 与网页截图中的多余硬换行"),
                toggle_switch(
                    "set-ocr-merge-lines",
                    "智能合并换行段落",
                    s.ocr_merge_lines,
                    t,
                    |st| st.ocr_merge_lines = !st.ocr_merge_lines,
                ),
                t,
            ),
        ],
        t,
    );

    let cloud_group = settings_group(
        "云端高精度兜底",
        vec![
            setting_row(
                "低置信度自动切换云端 OCR",
                Some("当本地识别结果包含较多生僻字或公式时自动启用"),
                toggle_switch(
                    "set-ocr-cloud-fallback",
                    "低置信度自动切换云端 OCR",
                    s.ocr_cloud_fallback,
                    t,
                    |st| st.ocr_cloud_fallback = !st.ocr_cloud_fallback,
                ),
                t,
            ),
            setting_row(
                "默认识别语种组合",
                Some("用于优化混排文本与竖排日文识别准确率"),
                select_dropdown(
                    "set-ocr-combo",
                    SETTINGS_OCR_COMBO_OPTS,
                    s.ocr_combo_idx,
                    true,
                    s.settings_dropdown == Some("set-ocr-combo"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-ocr-combo"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        st.ocr_combo_idx = idx;
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
        ],
        t,
    );

    col()
        .w_full()
        .gap(24.0)
        .child(local_group)
        .child(cloud_group)
}

fn view_shortcuts_tab(s: &SlexAppState, t: &SlexTheme) -> El {
    let hk_sel = shell::format_hotkey_display(&s.config.hotkeys.translate_selection);
    let hk_ocr = shell::format_hotkey_display(&s.config.hotkeys.ocr_translate);
    let hk_ocr_silent = shell::format_hotkey_display(&s.config.hotkeys.ocr_silent_copy);
    let hk_input = shell::format_hotkey_display(&s.config.hotkeys.translate_input);

    let global_group = settings_group(
        "全局热键",
        vec![
            setting_row(
                "划词翻译",
                Some("选中任意文本后直接呼出翻译结果"),
                kbd_pill(&hk_sel, t),
                t,
            ),
            setting_row(
                "截图 OCR 识别",
                Some("捕获屏幕并打开独立 OCR 窗口识别翻译"),
                kbd_pill(&hk_ocr, t),
                t,
            ),
            setting_row(
                "静默截图 OCR 复制",
                Some("直接识别并将结果写入系统剪贴板"),
                kbd_pill(&hk_ocr_silent, t),
                t,
            ),
            setting_row(
                "呼出 / 隐藏翻译小窗",
                Some("快速聚焦输入框开始键入文本"),
                kbd_pill(&hk_input, t),
                t,
            ),
        ],
        t,
    );

    let win_src = shell::format_window_shortcut(false, "1~9");
    let win_copy = shell::format_window_shortcut(true, "C");
    let win_pin = shell::format_window_shortcut(false, "P");
    let win_ocr = shell::format_window_shortcut(true, "O");
    let win_set = shell::format_window_shortcut(false, ",");

    let window_group = settings_group(
        "窗口内快捷操作",
        vec![
            setting_row("快速切换翻译来源", None, kbd_pill(&win_src, t), t),
            setting_row("复制当前译文 / 识别结果", None, kbd_pill(&win_copy, t), t),
            setting_row("置顶 / 取消窗口置顶", None, kbd_pill(&win_pin, t), t),
            setting_row("打开独立 OCR 窗口", None, kbd_pill(&win_ocr, t), t),
            setting_row("打开独立设置窗口", None, kbd_pill(&win_set, t), t),
        ],
        t,
    );

    let mut content = col()
        .w_full()
        .gap(24.0)
        .child(global_group)
        .child(window_group);
    if !s.shortcut_errors.is_empty() {
        let err_text = s.shortcut_errors.join("；");
        content = content.child(
            row()
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(6.0)
                .fill(t.error_bg)
                .child(
                    text(format!("部分全局热键注册失败：{err_text}"))
                        .font(typo::BODY_MD)
                        .color(t.error)
                        .wrap(),
                ),
        );
    }
    content
}

fn view_appearance_tab(s: &SlexAppState, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    let theme_group = settings_group(
        "主题与层级",
        vec![
            setting_row(
                "主题外观",
                Some("切换极简浅色、极简深色或跟随系统"),
                select_dropdown(
                    "set-appearance-theme",
                    SETTINGS_THEME_OPTS,
                    s.appearance_theme_idx,
                    true,
                    s.settings_dropdown == Some("set-appearance-theme"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-appearance-theme"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        st.apply_appearance_theme_idx(idx);
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
            setting_row(
                "默认窗口置顶",
                Some("启动翻译小窗与 OCR 面板时默认保持置顶"),
                toggle_switch(
                    "set-default-pinned",
                    "默认窗口置顶",
                    s.default_window_pinned,
                    t,
                    |st| {
                        st.default_window_pinned = !st.default_window_pinned;
                        st.mini_pinned = st.default_window_pinned;
                        if let Some(w) = &st.mini_window {
                            w.set_always_on_top(st.mini_pinned);
                        }
                    },
                ),
                t,
            ),
        ],
        t,
    );

    let typo_group = settings_group(
        "排版与窗口尺寸",
        vec![
            setting_row(
                "译文正文字号",
                Some("调整翻译小窗与 OCR 结果区的阅读字号"),
                select_dropdown(
                    "set-font-size",
                    SETTINGS_FONT_SIZE_OPTS,
                    s.font_size_idx,
                    true,
                    s.settings_dropdown == Some("set-font-size"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-font-size"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        st.font_size_idx = idx;
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
            setting_row(
                "小窗默认宽度",
                Some("控制桌面轻量翻译小窗的初始展开宽度"),
                select_dropdown(
                    "set-mini-width",
                    SETTINGS_MINI_WIDTH_OPTS,
                    s.mini_width_idx,
                    true,
                    s.settings_dropdown == Some("set-mini-width"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-mini-width"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        st.mini_width_idx = idx;
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
        ],
        t,
    );

    col()
        .w_full()
        .gap(24.0)
        .child(theme_group)
        .child(typo_group)
}

fn toggle_dropdown(st: &mut SlexAppState, key: &'static str) {
    st.settings_dropdown = if st.settings_dropdown == Some(key) {
        None
    } else {
        Some(key)
    };
}
