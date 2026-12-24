use rune::tok::motion;
use rune::{
    Align, Color, El, ScrollSpec, Side, SystemMaterial, col, el, icon, row, text, text_input,
};
use slex_core::{ModelDownloadSource, PaddleOcrModelVariant};

use crate::components::{
    h_divider, icon_button, icon_button_tx, kbd_pill, select_dropdown, select_dropdown_labeled,
    setting_row, settings_group, status_banner, toggle_switch,
};
use crate::icons;
use crate::shell;
use crate::state::{
    ActiveScreen, ConfigSaveState, DraftField, OcrDraftField, OcrDraftKind, OcrPreset,
    OcrPromptField, PaddleApiFlag, SETTINGS_CACHE_TTL_OPTS, SETTINGS_DEFAULT_SOURCE_CHOICES,
    SETTINGS_DEFAULT_TARGET_CHOICES, SETTINGS_FONT_SIZE_OPTS, SETTINGS_LOG_LEVEL_OPTS,
    SETTINGS_MINI_WIDTH_OPTS, SETTINGS_OCR_NATIVE_LANG_LABELS, SETTINGS_OPACITY_OPTS,
    SETTINGS_PROXY_OPTS, SETTINGS_THEME_OPTS, SettingsTab, SlexAppState, TranslatorDraftKind,
    TranslatorPreset, TranslationPromptField, WebDavBusyKind, choice_index_for_language,
    language_label, target_language_label,
};
use crate::theme::{SlexTheme, typo};
use crate::updater::UpdateUiStatus;

const PADDLE_VARIANT_LABELS: [&str; 2] = [
    PaddleOcrModelVariant::Small.display_label(),
    PaddleOcrModelVariant::Tiny.display_label(),
];
const PADDLE_SOURCE_LABELS: [&str; 2] = [
    ModelDownloadSource::ModelScope.display_label(),
    ModelDownloadSource::HuggingFace.display_label(),
];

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
                        .size(22.0, 22.0)
                        .center()
                        .radius(5.0)
                        .fill(t.primary)
                        .child(icon(&icons::APP_LOGO, 18.0).color(t.on_primary)),
                )
                .child(text("Slex").font(typo::TITLE_MD).color(t.text_primary)),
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
                if item == SettingsTab::General {
                    st.request_cache_stats();
                    st.refresh_launch_at_login();
                }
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

    let sidebar = col()
        .w(224.0)
        .h_full()
        .px(12.0)
        .py(12.0)
        .justify_between()
        .fill(t.toolbar_bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(col().w_full().gap(16.0).child(brand_header).child(nav_list))
        .child(view_sidebar_update_footer(s, t));

    // Right Content Area
    let mut header_actions = row().items_center().gap(8.0);
    if s.is_demo_scene {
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
        header_actions = header_actions.child(save_btn);
    } else if s.config_save_state == ConfigSaveState::Failed {
        header_actions = header_actions.child(
            row()
                .key("settings-save")
                .role("button")
                .label("重试保存")
                .focusable(true)
                .items_center()
                .gap(5.0)
                .px(10.0)
                .py(5.0)
                .radius(4.0)
                .fill(t.error_bg)
                .border(1.0, t.error.alpha(0.4))
                .motion(motion::SNAPPY)
                .on_press(SlexAppState::save_config)
                .child(text("重试保存").font(typo::LABEL_LG).color(t.error)),
        );
    } else {
        let status_label = if s.config_save_state == ConfigSaveState::Applying {
            "正在保存..."
        } else if s.auto_save_due_at.is_some() {
            "自动保存中..."
        } else if s.config_save_state == ConfigSaveState::Saved {
            "已自动保存"
        } else {
            "更改自动保存"
        };
        header_actions = header_actions.child(
            row()
                .key("settings-autosave-status")
                .items_center()
                .px(8.0)
                .py(4.0)
                .radius(4.0)
                .fill(t.toolbar_bg)
                .child(
                    text(status_label)
                        .font(typo::LABEL_SM)
                        .color(t.text_secondary),
                ),
        );
    }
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
        SettingsTab::Sources => view_sources_tab(s, t, layer),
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

    let mut banner_slot = col().key("settings-banner-slot").w_full();
    if let Some(notice) = s.settings_banner_notice() {
        banner_slot = banner_slot.child(status_banner(
            notice,
            t,
            SlexAppState::dismiss_settings_notice,
        ));
    }

    let content_pane = col()
        .key("settings-content-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .fill(t.window_bg)
        .child(content_header)
        .child(banner_slot)
        .child(body_scroll);

    if !s.is_demo_scene {
        let mut surface = row()
            .key("settings-window-card")
            .w_full()
            .h_full()
            .fill(t.window_bg);
        if crate::windows::uses_custom_window_frame() {
            surface = surface
                .radius(12.0)
                .border(1.0, t.border)
                .clip_rounded(12.0);
        }
        surface = surface.child(sidebar).child(content_pane);
        if crate::windows::uses_element_system_material() {
            surface = surface.system_material(SystemMaterial::Popover);
        }
        return surface;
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
                    target_language_label(&s.general_target_lang),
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

    let mut interaction_rows = Vec::with_capacity(3);
    if s.launch_at_login_supported || s.is_demo_scene {
        let autostart_subtitle = if s.autostart_in_flight {
            "正在同步系统开机自启状态..."
        } else {
            "登录系统时自动在系统托盘后台静默启动 Slex"
        };
        interaction_rows.push(setting_row(
            "开机自启",
            Some(autostart_subtitle),
            toggle_switch(
                "set-launch-at-login",
                "开机自启",
                s.launch_at_login,
                t,
                SlexAppState::toggle_launch_at_login,
            ),
            t,
        ));
    }
    interaction_rows.push(setting_row(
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
    ));
    interaction_rows.push(setting_row(
        "失焦自动收起窗口",
        Some("未开启置顶且存在托盘/热键恢复入口时，点击外部自动隐藏小窗"),
        toggle_switch(
            "set-auto-hide",
            "失焦自动收起窗口",
            s.auto_hide_on_blur,
            t,
            |st| st.auto_hide_on_blur = !st.auto_hide_on_blur,
        ),
        t,
    ));
    let interaction_group = settings_group("小窗与交互", interaction_rows, t);

    let mut network_rows = vec![setting_row(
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
    )];

    if s.proxy_mode_idx == 2 {
        network_rows.push(setting_row(
            "代理地址",
            Some("支持 http:// 或 https:// 代理地址"),
            styled_text_input(
                "set-proxy-url",
                "代理地址",
                "http://127.0.0.1:7890",
                &s.proxy_url_edit,
                260.0,
                t,
                |st| &mut st.proxy_url_edit,
            ),
            t,
        ));
    }

    let network_group = settings_group("网络与代理", network_rows, t);

    let cache_stats_subtitle = s.cache_stats_summary();
    let cache_ttl_label = s.cache_ttl_display_label();
    let clear_cache_label = if s.cache_clearing {
        "清空中..."
    } else {
        "清空缓存"
    };
    let clear_cache_btn = row()
        .key("set-cache-clear")
        .role("button")
        .label(clear_cache_label)
        .focusable(!s.cache_clearing)
        .items_center()
        .px(12.0)
        .py(6.0)
        .radius(6.0)
        .fill(t.toolbar_bg)
        .hover_fill(t.hover_bg)
        .border(1.0, t.border)
        .motion(motion::SNAPPY)
        .on_press(SlexAppState::clear_cache)
        .child(
            text(clear_cache_label)
                .font(typo::LABEL_LG)
                .color(t.text_primary),
        );
    let cache_storage_actions = row()
        .items_center()
        .gap(6.0)
        .child(icon_button(
            "set-cache-refresh",
            &icons::REFRESH,
            15.0,
            "刷新缓存统计",
            false,
            t,
            SlexAppState::request_cache_stats,
        ))
        .child(clear_cache_btn);

    let cache_group = settings_group(
        "翻译与 OCR 缓存",
        vec![
            setting_row(
                "启用本地缓存",
                Some("使用 SQLite 持久化缓存翻译与 OCR 结果，相同内容毫秒级命中并节省 API 费用"),
                toggle_switch(
                    "set-cache-enabled",
                    "启用本地缓存",
                    s.cache_enabled,
                    t,
                    |st| st.cache_enabled = !st.cache_enabled,
                ),
                t,
            ),
            setting_row(
                "缓存过期时间",
                Some("超过设定时间的缓存条目将自动失效，修改模型或提示词时也会自动重新请求"),
                select_dropdown_labeled(
                    "set-cache-ttl",
                    &cache_ttl_label,
                    SETTINGS_CACHE_TTL_OPTS,
                    s.cache_ttl_idx,
                    true,
                    s.settings_dropdown == Some("set-cache-ttl"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-cache-ttl"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        st.cache_ttl_idx = idx;
                        st.cache_ttl_dirty = true;
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
            setting_row(
                "本地缓存存储",
                Some(&cache_stats_subtitle),
                cache_storage_actions,
                t,
            ),
        ],
        t,
    );

    let webdav_status_subtitle = s.webdav_status_summary();
    let webdav_action_btn = |key: &'static str,
                             label: &'static str,
                             primary: bool,
                             on_press: fn(&mut SlexAppState)| {
        let busy = s.webdav_busy;
        let fill = if busy {
            t.toolbar_bg.alpha(0.55)
        } else if primary {
            t.primary
        } else {
            t.toolbar_bg
        };
        let hover_fill = if primary {
            t.primary_hover
        } else {
            t.hover_bg
        };
        let fg = if busy {
            t.text_secondary.alpha(0.55)
        } else if primary {
            t.on_primary
        } else {
            t.text_primary
        };
        let mut btn = row()
            .key(key)
            .role("button")
            .label(label)
            .focusable(!busy)
            .items_center()
            .px(11.0)
            .py(6.0)
            .radius(6.0)
            .fill(fill)
            .motion(motion::SNAPPY)
            .child(text(label).font(typo::LABEL_LG).color(fg));
        if busy || !primary {
            btn = btn.border(1.0, t.border.alpha(if busy { 0.55 } else { 1.0 }));
        }
        if !busy {
            btn = btn.hover_fill(hover_fill).on_press(on_press);
        }
        btn
    };

    let mut webdav_rows = vec![setting_row(
        "启用 WebDAV 同步",
        Some("通过 WebDAV 跨设备同步配置（明文 TOML），自动排除本机窗口坐标与 WebDAV 凭据"),
        toggle_switch(
            "set-webdav-enabled",
            "启用 WebDAV 同步",
            s.webdav_enabled,
            t,
            |st| st.webdav_enabled = !st.webdav_enabled,
        ),
        t,
    )];

    if s.webdav_enabled {
        webdav_rows.push(setting_row(
            "服务器地址",
            Some("支持坚果云、Nextcloud、Alist 等标准 WebDAV 地址"),
            styled_text_input(
                "set-webdav-url",
                "WebDAV 服务器地址",
                "https://dav.jianguoyun.com/dav/",
                &s.webdav_server_url_edit,
                260.0,
                t,
                |st| &mut st.webdav_server_url_edit,
            ),
            t,
        ));
        webdav_rows.push(setting_row(
            "用户名",
            Some("WebDAV 登录账号或邮箱"),
            styled_text_input(
                "set-webdav-user",
                "WebDAV 用户名",
                "your@email.com",
                &s.webdav_username_edit,
                260.0,
                t,
                |st| &mut st.webdav_username_edit,
            ),
            t,
        ));
        webdav_rows.push(setting_row(
            "密码",
            Some("WebDAV 密码或应用专用密码（仅保存在本机）"),
            styled_secret_input(
                "set-webdav-pass",
                "WebDAV 密码",
                "输入密码或应用专用密码",
                &s.webdav_password_edit,
                260.0,
                t,
                |st| &mut st.webdav_password_edit,
            ),
            t,
        ));
        webdav_rows.push(setting_row(
            "远端文件路径",
            Some("相对于服务器地址的配置保存路径，默认 slex/config.toml"),
            styled_text_input(
                "set-webdav-path",
                "远端文件路径",
                "slex/config.toml",
                &s.webdav_remote_path_edit,
                260.0,
                t,
                |st| &mut st.webdav_remote_path_edit,
            ),
            t,
        ));
        webdav_rows.push(setting_row(
            "配置变更后自动上传",
            Some("翻译来源、OCR、快捷键或外观等业务配置保存后自动上传到 WebDAV"),
            toggle_switch(
                "set-webdav-auto-upload",
                "配置变更后自动上传",
                s.webdav_auto_upload,
                t,
                |st| st.webdav_auto_upload = !st.webdav_auto_upload,
            ),
            t,
        ));
        webdav_rows.push(setting_row(
            "启动时自动检查拉取",
            Some("应用启动后自动拉取远端最新配置（保留本机窗口坐标与 WebDAV 凭据）"),
            toggle_switch(
                "set-webdav-auto-pull",
                "启动时自动检查拉取",
                s.webdav_auto_pull,
                t,
                |st| st.webdav_auto_pull = !st.webdav_auto_pull,
            ),
            t,
        ));

        let test_label = if s.webdav_busy_kind == Some(WebDavBusyKind::Testing) {
            "测试中..."
        } else {
            "测试连接"
        };
        let pull_label = match s.webdav_busy_kind {
            Some(WebDavBusyKind::Downloading) => "拉取中...",
            Some(WebDavBusyKind::Applying) => "应用中...",
            _ => "拉取配置",
        };
        let push_label = if s.webdav_busy_kind == Some(WebDavBusyKind::Uploading) {
            "上传中..."
        } else {
            "上传配置"
        };
        let webdav_actions = row()
            .items_center()
            .gap(6.0)
            .child(webdav_action_btn(
                "set-webdav-test",
                test_label,
                false,
                SlexAppState::webdav_test_connection,
            ))
            .child(webdav_action_btn(
                "set-webdav-pull",
                pull_label,
                false,
                SlexAppState::webdav_download_now,
            ))
            .child(webdav_action_btn(
                "set-webdav-push",
                push_label,
                true,
                SlexAppState::webdav_upload_now,
            ));

        let status_color = if s.webdav_status_is_error {
            t.error
        } else {
            t.text_secondary
        };
        webdav_rows.push(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(16.0)
                .px(16.0)
                .py(12.0)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text("同步操作")
                                .font(typo::LABEL_LG)
                                .color(t.text_primary),
                        )
                        .child(
                            text(&webdav_status_subtitle)
                                .font(typo::LABEL_SM)
                                .color(status_color)
                                .wrap(),
                        ),
                )
                .child(webdav_actions),
        );
    }

    let webdav_group = settings_group("WebDAV 配置同步", webdav_rows, t);

    let log_subtitle = format!(
        "日志自动轮换写入 {}（单文件 5 MB，保留 5 份）",
        s.log_dir_display()
    );
    let logging_group = settings_group(
        "日志与诊断",
        vec![setting_row(
            "日志等级",
            Some(&log_subtitle),
            select_dropdown(
                "set-log-level",
                SETTINGS_LOG_LEVEL_OPTS,
                s.log_level_idx,
                true,
                s.settings_dropdown == Some("set-log-level"),
                t,
                layer,
                |st| toggle_dropdown(st, "set-log-level"),
                |st| st.settings_dropdown = None,
                |st, idx| {
                    st.log_level_idx = idx;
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
        .child(cache_group)
        .child(webdav_group)
        .child(logging_group)
}

fn view_sources_tab(s: &SlexAppState, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    let enabled_count = s.draft_translators.iter().filter(|p| p.enabled).count();
    let total_count = s.draft_translators.len();
    let add_menu_open = s.settings_dropdown == Some("settings-add-source");

    if add_menu_open {
        layer.push(
            el().key("settings-add-source-backdrop")
                .w_full()
                .h_full()
                .anchored_backdrop("settings-add-source")
                .on_press(|st: &mut SlexAppState| st.settings_dropdown = None),
        );
        layer.push(build_add_translator_popover(t));
    }

    let top_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .child(
            text(format!(
                "共配置 {total_count} 个来源，已启用 {enabled_count} 个。可添加多个自定义 OpenAI 兼容接口或传统翻译引擎，更改自动保存。"
            ))
            .font(typo::BODY_MD)
            .color(t.text_secondary)
            .wrap()
            .grow(1.0)
            .min_w(0.0),
        )
        .child(add_menu_trigger_btn(
            "settings-add-source",
            "+ 添加翻译来源",
            add_menu_open,
            t,
            |st| toggle_dropdown(st, "settings-add-source"),
        ));

    let mut card = col()
        .w_full()
        .radius(8.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .clip_rounded(8.0);

    // In headless Stitch demo scene, display canonical featured providers; in production render ALL draft_translators.
    if s.is_demo_scene {
        let demo_featured = ["deepl", "google", "openai", "claude", "deepseek"];
        let mut rendered = 0usize;
        for p in &s.providers {
            if !demo_featured.contains(&p.id.as_str()) {
                continue;
            }
            if rendered > 0 {
                card = card.child(h_divider(t));
            }
            rendered += 1;
            let dot_color = if p.enabled { t.primary } else { t.border };
            let display_name = if p.id == "google" {
                "Google Translate"
            } else {
                p.name.as_str()
            };
            let pid = p.id.clone();
            let switch_el = build_provider_switch(
                format!("src-toggle-{}", p.id),
                display_name,
                p.enabled,
                t,
                move |st| st.toggle_provider_enabled(&pid),
            );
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
                                    .child(
                                        text(&p.meta).font(typo::LABEL_SM).color(t.text_secondary),
                                    ),
                            ),
                    )
                    .child(switch_el),
            );
        }
        return col().w_full().gap(16.0).child(top_bar).child(card);
    }

    for (idx, draft) in s.draft_translators.iter().enumerate() {
        if idx > 0 {
            card = card.child(h_divider(t));
        }

        let dot_color = if draft.enabled { t.primary } else { t.border };
        let display_name = if draft.name.text.trim().is_empty() {
            draft.id.as_str()
        } else {
            draft.name.text.as_str()
        };
        let meta = draft.summary_meta();
        let protocol_badge = draft.protocol_badge();
        let is_editing = s.editing_translator_id.as_deref() == Some(draft.id.as_str());

        let pid_toggle = draft.id.clone();
        let pid_edit = draft.id.clone();
        let pid_up = draft.id.clone();
        let pid_down = draft.id.clone();
        let pid_del = draft.id.clone();

        let switch_el = build_provider_switch(
            format!("src-toggle-{}", draft.id),
            display_name,
            draft.enabled,
            t,
            move |st| st.toggle_provider_enabled(&pid_toggle),
        );

        let mut controls = row().items_center().gap(6.0);
        if idx > 0 {
            controls = controls.child(small_action_btn(
                format!("src-up-{}", draft.id),
                "↑",
                t,
                move |st| st.move_draft_provider(&pid_up, -1),
            ));
        }
        if idx + 1 < total_count {
            controls = controls.child(small_action_btn(
                format!("src-down-{}", draft.id),
                "↓",
                t,
                move |st| st.move_draft_provider(&pid_down, 1),
            ));
        }
        controls = controls
            .child(small_action_btn(
                format!("src-edit-{}", draft.id),
                if is_editing { "收起" } else { "配置" },
                t,
                move |st| {
                    st.settings_dropdown = None;
                    st.editing_translator_id =
                        if st.editing_translator_id.as_deref() == Some(pid_edit.as_str()) {
                            None
                        } else {
                            Some(pid_edit.clone())
                        };
                },
            ))
            .child(switch_el);

        let header_row = row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(12.0)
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
                                row()
                                    .items_center()
                                    .gap(8.0)
                                    .child(
                                        text(display_name)
                                            .font(typo::TITLE_SM)
                                            .color(t.text_primary),
                                    )
                                    .child(protocol_badge_pill(protocol_badge, t)),
                            )
                            .child(text(meta).font(typo::LABEL_SM).color(t.text_secondary)),
                    ),
            )
            .child(controls);

        card = card.child(header_row);

        if is_editing {
            let pid_name = draft.id.clone();
            let mut form = col()
                .w_full()
                .px(16.0)
                .py(12.0)
                .gap(10.0)
                .fill(t.toolbar_bg)
                .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
                .child(form_field_row(
                    "显示名称",
                    styled_text_input(
                        format!("src-name-{}", draft.id),
                        "显示名称",
                        "例如：自定义翻译模型",
                        &draft.name,
                        320.0,
                        t,
                        move |st| st.draft_edit_field_mut(&pid_name, DraftField::Name),
                    ),
                    t,
                ));

            match &draft.kind {
                TranslatorDraftKind::Google { endpoint } => {
                    let pid_ep = draft.id.clone();
                    form = form.child(form_field_row(
                        "接口地址",
                        styled_text_input(
                            format!("src-google-ep-{}", draft.id),
                            "Google 接口地址",
                            "https://translate.googleapis.com/translate_a/single",
                            endpoint,
                            360.0,
                            t,
                            move |st| st.draft_edit_field_mut(&pid_ep, DraftField::EndpointOrUrl),
                        ),
                        t,
                    ));
                }
                TranslatorDraftKind::DeepL {
                    endpoint,
                    api_key,
                    is_deeplx,
                } => {
                    let deeplx_on = *is_deeplx;
                    let pid_ep = draft.id.clone();
                    let pid_key = draft.id.clone();
                    let pid_flag = draft.id.clone();
                    form = form
                        .child(form_field_row(
                            "Endpoint",
                            styled_text_input(
                                format!("src-deepl-ep-{}", draft.id),
                                "DeepL Endpoint",
                                "https://api-free.deepl.com/v2/translate",
                                endpoint,
                                360.0,
                                t,
                                move |st| {
                                    st.draft_edit_field_mut(&pid_ep, DraftField::EndpointOrUrl)
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "API Key",
                            styled_secret_input(
                                format!("src-deepl-key-{}", draft.id),
                                "DeepL API Key",
                                "输入 DeepL Auth Key（DeepLX 可留空）",
                                api_key,
                                360.0,
                                t,
                                move |st| st.draft_edit_field_mut(&pid_key, DraftField::ApiKey),
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "DeepLX 模式",
                            toggle_switch(
                                "src-deeplx-toggle",
                                "DeepLX 兼容协议",
                                deeplx_on,
                                t,
                                move |st| st.toggle_draft_provider_flag(&pid_flag),
                            ),
                            t,
                        ));
                }
                TranslatorDraftKind::OpenAi {
                    base_url,
                    api_key,
                    model,
                    active_prompt_id,
                    stream,
                    ..
                } => {
                    let stream_on = *stream;
                    let pid_url = draft.id.clone();
                    let pid_key = draft.id.clone();
                    let pid_model = draft.id.clone();
                    let pid_flag = draft.id.clone();
                    let pid_prompt = draft.id.clone();

                    let mut prompt_ids: Vec<Option<String>> =
                        Vec::with_capacity(s.draft_translation_prompts.len() + 1);
                    let mut prompt_labels: Vec<String> =
                        Vec::with_capacity(s.draft_translation_prompts.len() + 1);
                    prompt_ids.push(None);
                    prompt_labels.push("默认提示词".to_string());
                    for preset in &s.draft_translation_prompts {
                        let label = if preset.name.text.trim().is_empty() {
                            preset.id.clone()
                        } else {
                            preset.name.text.trim().to_string()
                        };
                        prompt_ids.push(Some(preset.id.clone()));
                        prompt_labels.push(label);
                    }
                    let selected_prompt_idx = active_prompt_id
                        .as_deref()
                        .and_then(|aid| {
                            prompt_ids
                                .iter()
                                .position(|opt| opt.as_deref() == Some(aid))
                        })
                        .unwrap_or(0);
                    let prompt_label_refs: Vec<&str> =
                        prompt_labels.iter().map(String::as_str).collect();
                    let prompt_trigger = prompt_label_refs
                        .get(selected_prompt_idx)
                        .copied()
                        .unwrap_or("默认提示词");

                    form = form
                        .child(form_field_row(
                            "Base URL",
                            styled_text_input(
                                format!("src-oai-url-{}", draft.id),
                                "OpenAI Base URL",
                                "https://your-api-endpoint/v1",
                                base_url,
                                360.0,
                                t,
                                move |st| {
                                    st.draft_edit_field_mut(&pid_url, DraftField::EndpointOrUrl)
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "API Key",
                            styled_secret_input(
                                format!("src-oai-key-{}", draft.id),
                                "OpenAI API Key",
                                "sk-...",
                                api_key,
                                360.0,
                                t,
                                move |st| st.draft_edit_field_mut(&pid_key, DraftField::ApiKey),
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "模型名称",
                            styled_text_input(
                                format!("src-oai-model-{}", draft.id),
                                "模型名称",
                                "输入模型名称，如 model-name",
                                model,
                                360.0,
                                t,
                                move |st| st.draft_edit_field_mut(&pid_model, DraftField::Model),
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "Prompt 预设",
                            select_dropdown_labeled(
                                "set-src-prompt-select",
                                prompt_trigger,
                                &prompt_label_refs,
                                selected_prompt_idx,
                                true,
                                s.settings_dropdown == Some("set-src-prompt-select"),
                                t,
                                layer,
                                |st| toggle_dropdown(st, "set-src-prompt-select"),
                                |st| st.settings_dropdown = None,
                                move |st, idx| {
                                    let chosen = prompt_ids.get(idx).cloned().flatten();
                                    st.set_translator_draft_prompt(&pid_prompt, chosen);
                                    st.settings_dropdown = None;
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "流式输出",
                            toggle_switch(
                                "src-oai-stream-toggle",
                                "启用流式输出",
                                stream_on,
                                t,
                                move |st| st.toggle_draft_provider_flag(&pid_flag),
                            ),
                            t,
                        ));
                }
                TranslatorDraftKind::Mock { .. } => {}
            }

            if total_count > 1 {
                form = form.child(row().w_full().justify_end().child(small_action_btn(
                    format!("src-delete-{}", draft.id),
                    "删除此来源",
                    t,
                    move |st| st.delete_draft_provider(&pid_del),
                )));
            }

            card = card.child(form);
        }
    }

    let prompts_section = build_translation_prompts_section(s, t);

    col()
        .w_full()
        .gap(18.0)
        .child(col().w_full().gap(12.0).child(top_bar).child(card))
        .child(prompts_section)
}

fn view_ocr_tab(s: &SlexAppState, t: &SlexTheme, layer: &mut Vec<El>) -> El {
    let behavior_group = settings_group(
        "通用行为",
        vec![
            setting_row(
                "识别后自动翻译",
                Some("截图识别完成后自动在后台翻译识别结果"),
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

    let enabled_count = s.draft_ocr_engines.iter().filter(|e| e.enabled).count();
    let total_count = s.draft_ocr_engines.len();
    let add_menu_open = s.settings_dropdown == Some("settings-add-ocr");

    if add_menu_open {
        layer.push(
            el().key("settings-add-ocr-backdrop")
                .w_full()
                .h_full()
                .anchored_backdrop("settings-add-ocr")
                .on_press(|st: &mut SlexAppState| st.settings_dropdown = None),
        );
        layer.push(build_add_ocr_popover(t));
    }

    let sources_header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .child(
            text(format!(
                "共配置 {total_count} 个 OCR 来源，已启用 {enabled_count} 个。排在首位的已启用来源为默认识别引擎，在 OCR 面板可按需切换其他来源。"
            ))
            .font(typo::BODY_MD)
            .color(t.text_secondary)
            .wrap()
            .grow(1.0)
            .min_w(0.0),
        )
        .child(add_menu_trigger_btn(
            "settings-add-ocr",
            "+ 添加 OCR 来源",
            add_menu_open,
            t,
            |st| toggle_dropdown(st, "settings-add-ocr"),
        ));

    let mut card = col()
        .w_full()
        .radius(8.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .clip_rounded(8.0);

    for (idx, draft) in s.draft_ocr_engines.iter().enumerate() {
        if idx > 0 {
            card = card.child(h_divider(t));
        }

        let dot_color = if draft.enabled { t.primary } else { t.border };
        let display_name = if draft.name.text.trim().is_empty() {
            draft.id.as_str()
        } else {
            draft.name.text.as_str()
        };
        let meta = draft.summary_meta();
        let protocol_badge = draft.protocol_badge();
        let is_editing = s.editing_ocr_engine_id.as_deref() == Some(draft.id.as_str());

        let eid_toggle = draft.id.clone();
        let eid_edit = draft.id.clone();
        let eid_up = draft.id.clone();
        let eid_down = draft.id.clone();
        let eid_del = draft.id.clone();

        let switch_el = build_provider_switch(
            format!("ocr-toggle-{}", draft.id),
            display_name,
            draft.enabled,
            t,
            move |st| st.toggle_ocr_engine_enabled(&eid_toggle),
        );

        let mut controls = row().items_center().gap(6.0);
        if idx > 0 {
            controls = controls.child(small_action_btn(
                format!("ocr-up-{}", draft.id),
                "↑",
                t,
                move |st| st.move_draft_ocr_engine(&eid_up, -1),
            ));
        }
        if idx + 1 < total_count {
            controls = controls.child(small_action_btn(
                format!("ocr-down-{}", draft.id),
                "↓",
                t,
                move |st| st.move_draft_ocr_engine(&eid_down, 1),
            ));
        }
        controls = controls
            .child(small_action_btn(
                format!("ocr-edit-{}", draft.id),
                if is_editing { "收起" } else { "配置" },
                t,
                move |st| {
                    st.settings_dropdown = None;
                    st.editing_ocr_engine_id =
                        if st.editing_ocr_engine_id.as_deref() == Some(eid_edit.as_str()) {
                            None
                        } else {
                            Some(eid_edit.clone())
                        };
                },
            ))
            .child(switch_el);

        let header_row = row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(12.0)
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
                                row()
                                    .items_center()
                                    .gap(8.0)
                                    .child(
                                        text(display_name)
                                            .font(typo::TITLE_SM)
                                            .color(t.text_primary),
                                    )
                                    .child(protocol_badge_pill(protocol_badge, t)),
                            )
                            .child(text(meta).font(typo::LABEL_SM).color(t.text_secondary)),
                    ),
            )
            .child(controls);

        card = card.child(header_row);

        if is_editing {
            let eid_name = draft.id.clone();
            let mut form = col()
                .w_full()
                .px(16.0)
                .py(12.0)
                .gap(10.0)
                .fill(t.toolbar_bg)
                .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
                .child(form_field_row(
                    "显示名称",
                    styled_text_input(
                        format!("ocr-name-{}", draft.id),
                        "显示名称",
                        "例如：自定义视觉识别模型",
                        &draft.name,
                        320.0,
                        t,
                        move |st| st.ocr_draft_edit_field_mut(&eid_name, OcrDraftField::Name),
                    ),
                    t,
                ));

            match &draft.kind {
                OcrDraftKind::SystemNative {
                    language_hint_idx, ..
                } => {
                    let eid_lang = draft.id.clone();
                    form = form.child(form_field_row(
                        "首选识别语种",
                        select_dropdown(
                            "set-ocr-native-lang",
                            SETTINGS_OCR_NATIVE_LANG_LABELS,
                            *language_hint_idx,
                            true,
                            s.settings_dropdown == Some("set-ocr-native-lang"),
                            t,
                            layer,
                            |st| toggle_dropdown(st, "set-ocr-native-lang"),
                            |st| st.settings_dropdown = None,
                            move |st, lang_idx| st.set_ocr_draft_native_lang(&eid_lang, lang_idx),
                        ),
                        t,
                    ));
                }
                OcrDraftKind::VlmOpenAi {
                    base_url,
                    api_key,
                    model,
                    prompt,
                    active_prompt_id,
                } => {
                    let eid_url = draft.id.clone();
                    let eid_key = draft.id.clone();
                    let eid_model = draft.id.clone();
                    let eid_prompt = draft.id.clone();
                    let eid_preset = draft.id.clone();

                    let mut prompt_ids: Vec<Option<String>> =
                        Vec::with_capacity(s.draft_ocr_prompts.len() + 1);
                    let mut prompt_labels: Vec<String> =
                        Vec::with_capacity(s.draft_ocr_prompts.len() + 1);
                    prompt_ids.push(None);
                    prompt_labels.push("默认提示词".to_string());
                    for preset in &s.draft_ocr_prompts {
                        let label = if preset.name.text.trim().is_empty() {
                            preset.id.clone()
                        } else {
                            preset.name.text.trim().to_string()
                        };
                        prompt_ids.push(Some(preset.id.clone()));
                        prompt_labels.push(label);
                    }
                    let selected_prompt_idx = active_prompt_id
                        .as_deref()
                        .and_then(|aid| {
                            prompt_ids
                                .iter()
                                .position(|opt| opt.as_deref() == Some(aid))
                        })
                        .unwrap_or(0);
                    let prompt_label_refs: Vec<&str> =
                        prompt_labels.iter().map(String::as_str).collect();
                    let prompt_trigger = prompt_label_refs
                        .get(selected_prompt_idx)
                        .copied()
                        .unwrap_or("默认提示词");

                    form = form
                        .child(form_field_row(
                            "Base URL",
                            styled_text_input(
                                format!("ocr-vlm-url-{}", draft.id),
                                "VLM Base URL",
                                "https://your-api-endpoint/v1",
                                base_url,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_draft_edit_field_mut(&eid_url, OcrDraftField::BaseUrl)
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "API Key",
                            styled_secret_input(
                                format!("ocr-vlm-key-{}", draft.id),
                                "VLM API Key",
                                "sk-...",
                                api_key,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_draft_edit_field_mut(&eid_key, OcrDraftField::ApiKey)
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "视觉模型",
                            styled_text_input(
                                format!("ocr-vlm-model-{}", draft.id),
                                "视觉模型",
                                "输入视觉模型名称，如 vision-model",
                                model,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_draft_edit_field_mut(&eid_model, OcrDraftField::Model)
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "Prompt 预设",
                            select_dropdown_labeled(
                                "set-ocr-prompt-select",
                                prompt_trigger,
                                &prompt_label_refs,
                                selected_prompt_idx,
                                true,
                                s.settings_dropdown == Some("set-ocr-prompt-select"),
                                t,
                                layer,
                                |st| toggle_dropdown(st, "set-ocr-prompt-select"),
                                |st| st.settings_dropdown = None,
                                move |st, idx| {
                                    let chosen = prompt_ids.get(idx).cloned().flatten();
                                    st.set_ocr_draft_prompt(&eid_preset, chosen);
                                    st.settings_dropdown = None;
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "默认提取提示词",
                            styled_text_input(
                                format!("ocr-vlm-prompt-{}", draft.id),
                                "默认提取提示词",
                                "Extract all visible text...",
                                prompt,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_draft_edit_field_mut(&eid_prompt, OcrDraftField::Prompt)
                                },
                            ),
                            t,
                        ));
                }
                OcrDraftKind::PaddleOcrLocal {
                    variant,
                    download_source,
                } => {
                    let eid_variant = draft.id.clone();
                    let eid_source = draft.id.clone();
                    let variant_val = *variant;
                    let source_val = *download_source;

                    let variant_idx = match variant_val {
                        PaddleOcrModelVariant::Small => 0,
                        PaddleOcrModelVariant::Tiny => 1,
                    };

                    let source_idx = match source_val {
                        ModelDownloadSource::ModelScope => 0,
                        ModelDownloadSource::HuggingFace => 1,
                    };

                    let v_status = s.paddle_models_status.variant_status(variant_val);
                    let runnable = s.paddle_models_status.is_variant_runnable(variant_val);
                    let active_dl = s.paddle_download_active.as_ref();

                    let status_text = active_dl.map_or_else(
                        || {
                            if runnable {
                                format!(
                                    "已就绪 · 模型 {} + ONNX Runtime {}",
                                    format_model_bytes(v_status.size_bytes),
                                    format_model_bytes(s.paddle_models_status.runtime_size_bytes)
                                )
                            } else if v_status.ready && !s.paddle_models_status.runtime_ready {
                                "模型已下载，缺少已校验的 ONNX Runtime 运行时（点击下载自动补齐）"
                                    .into()
                            } else if v_status.size_bytes > 0 {
                                format!(
                                    "检测到不完整或损坏的模型文件（{}），请重新下载或删除后重试",
                                    format_model_bytes(v_status.size_bytes)
                                )
                            } else {
                                "未下载 · 首次使用前请点击「下载模型」自动获取模型与 ONNX Runtime"
                                    .into()
                            }
                        },
                        |dl| {
                            if dl.cancelling {
                                return dl.stage.clone();
                            }
                            let prefix = if dl.variant == variant_val {
                                "正在下载"
                            } else {
                                "另一规格正在下载"
                            };
                            let progress = match dl.total_bytes {
                                Some(total) if total > 0 => {
                                    let pct = (dl.downloaded_bytes.saturating_mul(100)) / total;
                                    format!(
                                        "{} ({} / {}, {}%)",
                                        dl.stage,
                                        format_model_bytes(dl.downloaded_bytes),
                                        format_model_bytes(total),
                                        pct.min(100)
                                    )
                                }
                                _ if dl.downloaded_bytes > 0 => {
                                    format!(
                                        "{} ({})",
                                        dl.stage,
                                        format_model_bytes(dl.downloaded_bytes)
                                    )
                                }
                                _ => dl.stage.clone(),
                            };
                            format!("{prefix}：{progress}")
                        },
                    );

                    let mut action_btns = row().items_center().gap(8.0);
                    if let Some(dl) = active_dl {
                        if !dl.cancelling {
                            action_btns = action_btns.child(small_action_btn(
                                format!("ocr-paddle-cancel-dl-{}", draft.id),
                                "取消下载",
                                t,
                                SlexAppState::cancel_paddle_model_download,
                            ));
                        }
                    } else {
                        if !runnable {
                            action_btns = action_btns.child(small_action_btn(
                                format!("ocr-paddle-download-{}", draft.id),
                                "下载模型",
                                t,
                                move |st| st.start_paddle_model_download(variant_val, source_val),
                            ));
                        }
                        if v_status.ready || v_status.size_bytes > 0 {
                            action_btns = action_btns.child(small_action_btn(
                                format!("ocr-paddle-delete-{}", draft.id),
                                "删除模型",
                                t,
                                move |st| st.delete_paddle_model(variant_val),
                            ));
                        }
                        action_btns = action_btns.child(small_action_btn(
                            format!("ocr-paddle-refresh-{}", draft.id),
                            "刷新状态",
                            t,
                            SlexAppState::request_paddle_model_status,
                        ));
                    }

                    form = form
                        .child(form_field_row(
                            "识别模型",
                            select_dropdown(
                                "set-ocr-paddle-variant",
                                &PADDLE_VARIANT_LABELS,
                                variant_idx,
                                true,
                                s.settings_dropdown == Some("set-ocr-paddle-variant"),
                                t,
                                layer,
                                |st| toggle_dropdown(st, "set-ocr-paddle-variant"),
                                |st| st.settings_dropdown = None,
                                move |st, idx| {
                                    let chosen = if idx == 1 {
                                        PaddleOcrModelVariant::Tiny
                                    } else {
                                        PaddleOcrModelVariant::Small
                                    };
                                    st.set_ocr_draft_paddle_variant(&eid_variant, chosen);
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "下载源",
                            select_dropdown(
                                "set-ocr-paddle-source",
                                &PADDLE_SOURCE_LABELS,
                                source_idx,
                                true,
                                s.settings_dropdown == Some("set-ocr-paddle-source"),
                                t,
                                layer,
                                |st| toggle_dropdown(st, "set-ocr-paddle-source"),
                                |st| st.settings_dropdown = None,
                                move |st, idx| {
                                    let chosen = if idx == 1 {
                                        ModelDownloadSource::HuggingFace
                                    } else {
                                        ModelDownloadSource::ModelScope
                                    };
                                    st.set_ocr_draft_paddle_download_source(&eid_source, chosen);
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "本地资源",
                            col()
                                .gap(6.0)
                                .items_end()
                                .child(
                                    text(status_text)
                                        .font(typo::LABEL_SM)
                                        .color(if runnable {
                                            t.text_primary
                                        } else {
                                            t.text_secondary
                                        })
                                        .wrap(),
                                )
                                .child(action_btns),
                            t,
                        ));

                    if let Some((err_variant, dl_err)) = &s.paddle_download_error
                        && *err_variant == variant_val
                    {
                        form = form.child(
                            text(dl_err.as_str())
                                .font(typo::LABEL_SM)
                                .color(t.error)
                                .wrap(),
                        );
                    }
                }
                OcrDraftKind::PaddleOcrApi {
                    api_url,
                    token,
                    model,
                    use_doc_orientation_classify,
                    use_doc_unwarping,
                    use_textline_orientation,
                } => {
                    let eid_url = draft.id.clone();
                    let eid_token = draft.id.clone();
                    let eid_model = draft.id.clone();
                    let eid_orient = draft.id.clone();
                    let eid_unwarp = draft.id.clone();
                    let eid_line = draft.id.clone();

                    form = form
                        .child(form_field_row(
                            "API URL",
                            styled_text_input(
                                format!("ocr-paddle-api-url-{}", draft.id),
                                "PaddleOCR API URL",
                                "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs 或同步服务 URL",
                                api_url,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_draft_edit_field_mut(
                                        &eid_url,
                                        OcrDraftField::PaddleApiUrl,
                                    )
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "模型名称",
                            styled_text_input(
                                format!("ocr-paddle-api-model-{}", draft.id),
                                "模型名称",
                                "如 PaddleOCR-VL-1.5 / PaddleOCR-VL-1.8 / PP-OCRv5 / PP-StructureV3",
                                model,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_draft_edit_field_mut(
                                        &eid_model,
                                        OcrDraftField::PaddleModel,
                                    )
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "Access Token",
                            styled_secret_input(
                                format!("ocr-paddle-api-token-{}", draft.id),
                                "AI Studio Access Token",
                                "填写 AI Studio Access Token（本地服务可留空）",
                                token,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_draft_edit_field_mut(
                                        &eid_token,
                                        OcrDraftField::PaddleToken,
                                    )
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "文档方向矫正",
                            build_provider_switch(
                                format!("ocr-paddle-orient-{}", draft.id),
                                "文档方向矫正",
                                *use_doc_orientation_classify,
                                t,
                                move |st| {
                                    st.toggle_ocr_draft_paddle_api_flag(
                                        &eid_orient,
                                        PaddleApiFlag::DocOrientation,
                                    );
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "图像扭曲矫正",
                            build_provider_switch(
                                format!("ocr-paddle-unwarp-{}", draft.id),
                                "图像扭曲矫正",
                                *use_doc_unwarping,
                                t,
                                move |st| {
                                    st.toggle_ocr_draft_paddle_api_flag(
                                        &eid_unwarp,
                                        PaddleApiFlag::DocUnwarping,
                                    );
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "文本行方向矫正",
                            build_provider_switch(
                                format!("ocr-paddle-line-orient-{}", draft.id),
                                "文本行方向矫正",
                                *use_textline_orientation,
                                t,
                                move |st| {
                                    st.toggle_ocr_draft_paddle_api_flag(
                                        &eid_line,
                                        PaddleApiFlag::TextlineOrientation,
                                    );
                                },
                            ),
                            t,
                        ));
                }
                OcrDraftKind::Mock { .. } => {}
            }

            if total_count > 1 {
                form = form.child(row().w_full().justify_end().child(small_action_btn(
                    format!("ocr-delete-{}", draft.id),
                    "删除此来源",
                    t,
                    move |st| st.delete_draft_ocr_engine(&eid_del),
                )));
            }

            card = card.child(form);
        }
    }

    let ocr_prompts_section = build_ocr_prompts_section(s, t);

    col()
        .w_full()
        .gap(18.0)
        .child(behavior_group)
        .child(col().w_full().gap(12.0).child(sources_header).child(card))
        .child(ocr_prompts_section)
}

fn view_shortcuts_tab(s: &SlexAppState, t: &SlexTheme) -> El {
    let hk_sel_preview = shell::format_hotkey_display(&s.hk_selection_edit.text);
    let hk_ocr_preview = shell::format_hotkey_display(&s.hk_ocr_edit.text);
    let hk_ocr_silent_preview = shell::format_hotkey_display(&s.hk_ocr_silent_edit.text);
    let hk_input_preview = shell::format_hotkey_display(&s.hk_input_edit.text);

    let global_group = settings_group(
        "全局热键（修改后自动保存并立即生效）",
        vec![
            setting_row(
                "呼出 / 隐藏翻译小窗",
                Some("快速聚焦输入框开始键入文本（如 Alt+A、Ctrl+Alt+Space）"),
                row()
                    .items_center()
                    .gap(8.0)
                    .child(styled_text_input(
                        "set-hk-input",
                        "呼出翻译小窗热键",
                        "Alt+A",
                        &s.hk_input_edit,
                        140.0,
                        t,
                        |st| &mut st.hk_input_edit,
                    ))
                    .child(kbd_pill(&hk_input_preview, t)),
                t,
            ),
            setting_row(
                "划词翻译",
                Some("选中任意文本后直接呼出翻译结果"),
                row()
                    .items_center()
                    .gap(8.0)
                    .child(styled_text_input(
                        "set-hk-selection",
                        "划词翻译热键",
                        "Alt+D",
                        &s.hk_selection_edit,
                        140.0,
                        t,
                        |st| &mut st.hk_selection_edit,
                    ))
                    .child(kbd_pill(&hk_sel_preview, t)),
                t,
            ),
            setting_row(
                "截图 OCR 识别",
                Some("捕获屏幕并打开独立 OCR 窗口识别翻译"),
                row()
                    .items_center()
                    .gap(8.0)
                    .child(styled_text_input(
                        "set-hk-ocr",
                        "截图 OCR 热键",
                        "Alt+S",
                        &s.hk_ocr_edit,
                        140.0,
                        t,
                        |st| &mut st.hk_ocr_edit,
                    ))
                    .child(kbd_pill(&hk_ocr_preview, t)),
                t,
            ),
            setting_row(
                "静默截图 OCR 复制",
                Some("直接识别并将结果写入系统剪贴板"),
                row()
                    .items_center()
                    .gap(8.0)
                    .child(styled_text_input(
                        "set-hk-ocr-silent",
                        "静默 OCR 热键",
                        "Alt+Shift+S",
                        &s.hk_ocr_silent_edit,
                        140.0,
                        t,
                        |st| &mut st.hk_ocr_silent_edit,
                    ))
                    .child(kbd_pill(&hk_ocr_silent_preview, t)),
                t,
            ),
            setting_row(
                "全屏时禁用全局热键",
                Some("检测到前台应用处于全屏状态（如游戏、全屏视频或演示）时不触发全局快捷键"),
                toggle_switch(
                    "set-hk-disable-fullscreen",
                    "全屏时禁用全局热键",
                    s.disable_hotkeys_in_fullscreen,
                    t,
                    |st| st.disable_hotkeys_in_fullscreen = !st.disable_hotkeys_in_fullscreen,
                ),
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
        "主题与半透明材质",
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
                "窗口半透明度",
                Some("调整无边框毛玻璃窗口的通透程度"),
                select_dropdown(
                    "set-window-opacity",
                    SETTINGS_OPACITY_OPTS,
                    s.window_opacity_idx,
                    true,
                    s.settings_dropdown == Some("set-window-opacity"),
                    t,
                    layer,
                    |st| toggle_dropdown(st, "set-window-opacity"),
                    |st| st.settings_dropdown = None,
                    |st, idx| {
                        st.window_opacity_idx = idx;
                        st.ui_opacity_dirty = true;
                        st.draft_revision = st.draft_revision.wrapping_add(1);
                        st.settings_dropdown = None;
                    },
                ),
                t,
            ),
            setting_row(
                "默认窗口置顶",
                Some("启动翻译小窗时默认保持置顶"),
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
                        st.ui_font_dirty = true;
                        st.draft_revision = st.draft_revision.wrapping_add(1);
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
                        st.ui_width_dirty = true;
                        st.draft_revision = st.draft_revision.wrapping_add(1);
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

fn styled_text_input<F>(
    key: impl rune::IntoMemoKey,
    label: &str,
    placeholder: &str,
    edit: &rune::TextEdit,
    width: f32,
    t: &SlexTheme,
    on_edit: F,
) -> El
where
    F: Fn(&mut SlexAppState) -> &mut rune::TextEdit + 'static,
{
    row()
        .w(width)
        .px(8.0)
        .py(5.0)
        .radius(6.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .child(
            text_input(edit, typo::LABEL_LG)
                .key(key)
                .label(label)
                .placeholder(placeholder, t.text_secondary)
                .color(t.text_primary)
                .w_full()
                .on_edit(on_edit),
        )
}

fn styled_multiline_input<F>(
    key: impl rune::IntoMemoKey,
    label: &str,
    placeholder: &str,
    edit: &rune::TextEdit,
    width: f32,
    t: &SlexTheme,
    on_edit: F,
) -> El
where
    F: Fn(&mut SlexAppState) -> &mut rune::TextEdit + 'static,
{
    col()
        .w(width)
        .min_h(60.0)
        .max_h(120.0)
        .px(8.0)
        .py(6.0)
        .radius(6.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .scroll(ScrollSpec::default())
        .child(
            text_input(edit, typo::LABEL_LG)
                .key(key)
                .label(label)
                .placeholder(placeholder, t.text_secondary)
                .color(t.text_primary)
                .w_full()
                .min_h(48.0)
                .on_edit(on_edit),
        )
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let single_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn build_translation_prompts_section(s: &SlexAppState, t: &SlexTheme) -> El {
    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .child(
            col()
                .gap(2.0)
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text("翻译 Prompt 预设")
                        .font(typo::TITLE_SM)
                        .color(t.text_secondary),
                )
                .child(
                    text("所有 OpenAI 兼容翻译来源共用此预设列表，可在翻译小窗选中态再次点击来源快速切换。")
                        .font(typo::BODY_MD)
                        .color(t.text_secondary)
                        .wrap(),
                ),
        )
        .child(small_action_btn(
            "settings-add-trans-prompt",
            "+ 新建 Prompt",
            t,
            SlexAppState::add_translation_prompt_preset,
        ));

    let mut card = col()
        .w_full()
        .radius(8.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .clip_rounded(8.0);

    if s.draft_translation_prompts.is_empty() {
        card = card.child(
            row().w_full().px(16.0).py(14.0).child(
                text("暂无自定义翻译 Prompt，当前所有 LLM 来源使用默认提示词。点击右上角「+ 新建 Prompt」添加。")
                    .font(typo::BODY_MD)
                    .color(t.text_secondary)
                    .wrap(),
            ),
        );
    } else {
        for (idx, preset) in s.draft_translation_prompts.iter().enumerate() {
            if idx > 0 {
                card = card.child(h_divider(t));
            }
            let display_name = if preset.name.text.trim().is_empty() {
                preset.id.as_str()
            } else {
                preset.name.text.as_str()
            };
            let preview = truncate_preview(&preset.system_prompt.text, 64);
            let is_editing =
                s.editing_translation_prompt_id.as_deref() == Some(preset.id.as_str());
            let pid_edit = preset.id.clone();
            let pid_del = preset.id.clone();

            card = card.child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(12.0)
                    .px(16.0)
                    .py(12.0)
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
                            .child(
                                text(preview)
                                    .font(typo::LABEL_SM)
                                    .color(t.text_secondary),
                            ),
                    )
                    .child(
                        row()
                            .items_center()
                            .gap(6.0)
                            .child(small_action_btn(
                                format!("trans-prompt-edit-{}", preset.id),
                                if is_editing { "收起" } else { "编辑" },
                                t,
                                move |st| {
                                    st.editing_translation_prompt_id =
                                        if st.editing_translation_prompt_id.as_deref()
                                            == Some(pid_edit.as_str())
                                        {
                                            None
                                        } else {
                                            Some(pid_edit.clone())
                                        };
                                },
                            ))
                            .child(small_action_btn(
                                format!("trans-prompt-del-{}", preset.id),
                                "删除",
                                t,
                                move |st| st.delete_translation_prompt_preset(&pid_del),
                            )),
                    ),
            );

            if is_editing {
                let pid_name = preset.id.clone();
                let pid_sys = preset.id.clone();
                let pid_user = preset.id.clone();
                card = card.child(
                    col()
                        .w_full()
                        .px(16.0)
                        .py(12.0)
                        .gap(10.0)
                        .fill(t.toolbar_bg)
                        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
                        .child(form_field_row(
                            "预设名称",
                            styled_text_input(
                                format!("trans-prompt-name-{}", preset.id),
                                "预设名称",
                                "例如：学术论文翻译",
                                &preset.name,
                                360.0,
                                t,
                                move |st| {
                                    st.translation_prompt_field_mut(
                                        &pid_name,
                                        TranslationPromptField::Name,
                                    )
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "System Prompt",
                            styled_multiline_input(
                                format!("trans-prompt-sys-{}", preset.id),
                                "System Prompt",
                                "You are a professional translator...",
                                &preset.system_prompt,
                                360.0,
                                t,
                                move |st| {
                                    st.translation_prompt_field_mut(
                                        &pid_sys,
                                        TranslationPromptField::SystemPrompt,
                                    )
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "User Prompt 模板",
                            col()
                                .gap(4.0)
                                .child(styled_multiline_input(
                                    format!("trans-prompt-user-{}", preset.id),
                                    "User Prompt 模板",
                                    "Translate from {source} to {target}:\n\n{text}",
                                    &preset.user_prompt_template,
                                    360.0,
                                    t,
                                    move |st| {
                                        st.translation_prompt_field_mut(
                                            &pid_user,
                                            TranslationPromptField::UserPromptTemplate,
                                        )
                                    },
                                ))
                                .child(
                                    text("支持占位符：{source}（源语言）、{target}（目标语言）、{text}（必填，待译文本）")
                                        .font(typo::LABEL_SM)
                                        .color(t.text_secondary),
                                ),
                            t,
                        )),
                );
            }
        }
    }

    col().w_full().gap(10.0).child(header).child(card)
}

fn build_ocr_prompts_section(s: &SlexAppState, t: &SlexTheme) -> El {
    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .child(
            col()
                .gap(2.0)
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text("OCR Prompt 预设")
                        .font(typo::TITLE_SM)
                        .color(t.text_secondary),
                )
                .child(
                    text("所有视觉大模型（VLM）OCR 来源共用此预设列表，可在 OCR 面板选中态再次点击来源快速切换。")
                        .font(typo::BODY_MD)
                        .color(t.text_secondary)
                        .wrap(),
                ),
        )
        .child(small_action_btn(
            "settings-add-ocr-prompt",
            "+ 新建 Prompt",
            t,
            SlexAppState::add_ocr_prompt_preset,
        ));

    let mut card = col()
        .w_full()
        .radius(8.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .clip_rounded(8.0);

    if s.draft_ocr_prompts.is_empty() {
        card = card.child(
            row().w_full().px(16.0).py(14.0).child(
                text("暂无自定义 OCR Prompt，当前 VLM 来源使用默认提取提示词。点击右上角「+ 新建 Prompt」添加。")
                    .font(typo::BODY_MD)
                    .color(t.text_secondary)
                    .wrap(),
            ),
        );
    } else {
        for (idx, preset) in s.draft_ocr_prompts.iter().enumerate() {
            if idx > 0 {
                card = card.child(h_divider(t));
            }
            let display_name = if preset.name.text.trim().is_empty() {
                preset.id.as_str()
            } else {
                preset.name.text.as_str()
            };
            let preview = truncate_preview(&preset.prompt.text, 64);
            let is_editing = s.editing_ocr_prompt_id.as_deref() == Some(preset.id.as_str());
            let pid_edit = preset.id.clone();
            let pid_del = preset.id.clone();

            card = card.child(
                row()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(12.0)
                    .px(16.0)
                    .py(12.0)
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
                            .child(
                                text(preview)
                                    .font(typo::LABEL_SM)
                                    .color(t.text_secondary),
                            ),
                    )
                    .child(
                        row()
                            .items_center()
                            .gap(6.0)
                            .child(small_action_btn(
                                format!("ocr-prompt-edit-{}", preset.id),
                                if is_editing { "收起" } else { "编辑" },
                                t,
                                move |st| {
                                    st.editing_ocr_prompt_id =
                                        if st.editing_ocr_prompt_id.as_deref()
                                            == Some(pid_edit.as_str())
                                        {
                                            None
                                        } else {
                                            Some(pid_edit.clone())
                                        };
                                },
                            ))
                            .child(small_action_btn(
                                format!("ocr-prompt-del-{}", preset.id),
                                "删除",
                                t,
                                move |st| st.delete_ocr_prompt_preset(&pid_del),
                            )),
                    ),
            );

            if is_editing {
                let pid_name = preset.id.clone();
                let pid_prompt = preset.id.clone();
                card = card.child(
                    col()
                        .w_full()
                        .px(16.0)
                        .py(12.0)
                        .gap(10.0)
                        .fill(t.toolbar_bg)
                        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
                        .child(form_field_row(
                            "预设名称",
                            styled_text_input(
                                format!("ocr-prompt-name-{}", preset.id),
                                "预设名称",
                                "例如：纯文本 / 仅公式与代码",
                                &preset.name,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_prompt_field_mut(&pid_name, OcrPromptField::Name)
                                },
                            ),
                            t,
                        ))
                        .child(form_field_row(
                            "提取 Prompt",
                            styled_multiline_input(
                                format!("ocr-prompt-body-{}", preset.id),
                                "提取 Prompt",
                                "Extract all visible content from this image...",
                                &preset.prompt,
                                360.0,
                                t,
                                move |st| {
                                    st.ocr_prompt_field_mut(&pid_prompt, OcrPromptField::Prompt)
                                },
                            ),
                            t,
                        )),
                );
            }
        }
    }

    col().w_full().gap(10.0).child(header).child(card)
}

fn styled_secret_input<F>(
    key: impl rune::IntoMemoKey,
    label: &str,
    placeholder: &str,
    edit: &rune::TextEdit,
    width: f32,
    t: &SlexTheme,
    on_edit: F,
) -> El
where
    F: Fn(&mut SlexAppState) -> &mut rune::TextEdit + 'static,
{
    row()
        .w(width)
        .px(8.0)
        .py(5.0)
        .radius(6.0)
        .fill(t.window_bg)
        .border(1.0, t.border)
        .child(
            text_input(edit, typo::LABEL_LG)
                .key(key)
                .label(label)
                .placeholder(placeholder, t.text_secondary)
                .color(t.text_primary)
                .secure()
                .w_full()
                .on_edit(on_edit),
        )
}

fn small_action_btn<F>(key: impl rune::IntoMemoKey, label: &str, t: &SlexTheme, on_press: F) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .items_center()
        .px(8.0)
        .py(4.0)
        .radius(4.0)
        .fill(t.toolbar_bg)
        .hover_fill(t.hover_bg)
        .border(1.0, t.border)
        .motion(motion::SNAPPY)
        .on_press(move |st: &mut SlexAppState| on_press(st))
        .child(text(label).font(typo::LABEL_SM).color(t.text_primary))
}

fn build_provider_switch<F>(
    key: String,
    label: &str,
    enabled: bool,
    t: &SlexTheme,
    on_press: F,
) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    let track_bg = if enabled { t.primary } else { t.hover_bg };
    let knob_bg = if enabled { t.on_primary } else { t.window_bg };
    let knob_x = if enabled { 18.0 } else { 2.0 };
    let mut knob = el()
        .key(format!("{key}-knob"))
        .size(20.0, 20.0)
        .radius(10.0)
        .fill(knob_bg)
        .absolute(knob_x, 2.0)
        .motion(motion::SNAPPY);
    if !enabled {
        knob = knob.border(1.0, t.border);
    }
    el().key(key)
        .role("switch")
        .label(label)
        .checked(enabled)
        .focusable(true)
        .size(40.0, 24.0)
        .radius(12.0)
        .fill(track_bg)
        .motion(motion::SNAPPY)
        .on_press(move |st: &mut SlexAppState| on_press(st))
        .child(knob)
}

fn form_field_row(label: &str, control: El, t: &SlexTheme) -> El {
    row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(12.0)
        .child(text(label).font(typo::LABEL_LG).color(t.text_secondary))
        .child(control)
}

fn protocol_badge_pill(label: &str, t: &SlexTheme) -> El {
    row()
        .items_center()
        .px(6.0)
        .py(2.0)
        .radius(4.0)
        .fill(t.toolbar_bg)
        .border(1.0, t.border)
        .child(text(label).font(typo::LABEL_SM).color(t.text_secondary))
}

fn add_menu_trigger_btn<F>(
    key: &'static str,
    label: &str,
    open: bool,
    t: &SlexTheme,
    on_press: F,
) -> El
where
    F: Fn(&mut SlexAppState) + 'static,
{
    let bg = if open { t.primary_hover } else { t.primary };
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .items_center()
        .gap(4.0)
        .px(10.0)
        .py(6.0)
        .radius(6.0)
        .fill(bg)
        .hover_fill(t.primary_hover)
        .motion(motion::SNAPPY)
        .on_press(move |st: &mut SlexAppState| on_press(st))
        .child(text(label).font(typo::LABEL_LG).color(t.on_primary))
}

fn build_add_translator_popover(t: &SlexTheme) -> El {
    let mut list = col().w_full().gap(2.0);
    let openai_presets = TranslatorPreset::ALL
        .into_iter()
        .filter(|p| p.is_openai_compatible());
    let traditional_presets = TranslatorPreset::ALL
        .into_iter()
        .filter(|p| !p.is_openai_compatible());

    let preset_item = |preset: TranslatorPreset| {
        row()
            .key(format!("add-tr-preset-{}", preset.id_prefix()))
            .role("menuitem")
            .label(preset.menu_label())
            .focusable(true)
            .w_full()
            .items_center()
            .px(8.0)
            .py(6.0)
            .radius(6.0)
            .fill(Color::TRANSPARENT)
            .hover_fill(t.hover_bg)
            .motion(motion::SNAPPY)
            .on_press(move |st: &mut SlexAppState| st.add_translator_from_preset(preset))
            .child(
                text(preset.menu_label())
                    .font(typo::LABEL_LG)
                    .color(t.text_primary),
            )
    };

    list = list.child(popover_section_header("OpenAI 兼容协议", t));
    for preset in openai_presets {
        list = list.child(preset_item(preset));
    }
    list = list.child(el().py(4.0).child(h_divider(t)));
    list = list.child(popover_section_header("传统翻译引擎", t));
    for preset in traditional_presets {
        list = list.child(preset_item(preset));
    }

    col()
        .key("settings-add-source-popover")
        .w(260.0)
        .px(6.0)
        .py(6.0)
        .radius(10.0)
        .fill(t.window_bg.alpha(1.0))
        .border(1.0, t.border)
        .shadow(t.popover_shadow.0, t.popover_shadow.1, t.popover_shadow.2)
        .anchored("settings-add-source", Side::Bottom, Align::End, 6.0)
        .on_escape(|st: &mut SlexAppState, _tx: &mut rune::Tx| st.settings_dropdown = None)
        .child(list)
}

fn format_model_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    #[allow(clippy::cast_precision_loss)]
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn build_add_ocr_popover(t: &SlexTheme) -> El {
    let mut list = col().w_full().gap(2.0);
    let local_presets = OcrPreset::ALL.into_iter().filter(|p| p.is_local());
    let api_presets = OcrPreset::ALL
        .into_iter()
        .filter(|p| !p.is_local() && !p.is_vlm());
    let vlm_presets = OcrPreset::ALL.into_iter().filter(|p| p.is_vlm());

    let preset_item = |preset: OcrPreset| {
        row()
            .key(format!("add-ocr-preset-{}", preset.id_prefix()))
            .role("menuitem")
            .label(preset.menu_label())
            .focusable(true)
            .w_full()
            .items_center()
            .px(8.0)
            .py(6.0)
            .radius(6.0)
            .fill(Color::TRANSPARENT)
            .hover_fill(t.hover_bg)
            .motion(motion::SNAPPY)
            .on_press(move |st: &mut SlexAppState| st.add_ocr_from_preset(preset))
            .child(
                text(preset.menu_label())
                    .font(typo::LABEL_LG)
                    .color(t.text_primary),
            )
    };

    list = list.child(popover_section_header("本地离线引擎", t));
    for preset in local_presets {
        list = list.child(preset_item(preset));
    }
    list = list.child(el().py(4.0).child(h_divider(t)));
    list = list.child(popover_section_header("官方 OCR API", t));
    for preset in api_presets {
        list = list.child(preset_item(preset));
    }
    list = list.child(el().py(4.0).child(h_divider(t)));
    list = list.child(popover_section_header("OpenAI 兼容视觉模型 (VLM)", t));
    for preset in vlm_presets {
        list = list.child(preset_item(preset));
    }

    col()
        .key("settings-add-ocr-popover")
        .w(280.0)
        .px(6.0)
        .py(6.0)
        .radius(10.0)
        .fill(t.window_bg.alpha(1.0))
        .border(1.0, t.border)
        .shadow(t.popover_shadow.0, t.popover_shadow.1, t.popover_shadow.2)
        .anchored("settings-add-ocr", Side::Bottom, Align::End, 6.0)
        .on_escape(|st: &mut SlexAppState, _tx: &mut rune::Tx| st.settings_dropdown = None)
        .child(list)
}

fn popover_section_header(title: &str, t: &SlexTheme) -> El {
    row()
        .w_full()
        .px(8.0)
        .py(4.0)
        .child(text(title).font(typo::LABEL_SM).color(t.text_secondary))
}

fn toggle_dropdown(st: &mut SlexAppState, key: &'static str) {
    st.settings_dropdown = if st.settings_dropdown == Some(key) {
        None
    } else {
        Some(key)
    };
}

fn view_sidebar_update_footer(s: &SlexAppState, t: &SlexTheme) -> El {
    let (status_label, status_color) = match &s.update_status {
        UpdateUiStatus::Starting => ("初始化中".to_owned(), t.text_secondary),
        UpdateUiStatus::Disabled => ("未启用更新".to_owned(), t.text_secondary),
        UpdateUiStatus::Idle => ("稳定版".to_owned(), t.text_secondary),
        UpdateUiStatus::Checking => ("检查中...".to_owned(), t.text_secondary),
        UpdateUiStatus::Downloading {
            percent: Some(p), ..
        } => (format!("下载中 {p}%"), t.text_primary),
        UpdateUiStatus::Downloading { percent: None, .. } => {
            ("下载中...".to_owned(), t.text_primary)
        }
        UpdateUiStatus::UpToDate => ("已是最新".to_owned(), t.text_secondary),
        UpdateUiStatus::Ready { version } | UpdateUiStatus::DownloadRequired { version } => {
            (format!("v{version} 可用"), t.text_primary)
        }
        UpdateUiStatus::Installed { version } => (format!("已安装 v{version}"), t.text_primary),
        UpdateUiStatus::OpeningDownload { .. } => ("打开下载页...".to_owned(), t.text_primary),
        UpdateUiStatus::Installing { .. } => ("正在更新...".to_owned(), t.text_primary),
        UpdateUiStatus::Error { summary } => ((*summary).to_owned(), t.error),
    };

    let version_row = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(6.0)
        .child(
            text(concat!("v", env!("CARGO_PKG_VERSION")))
                .font(typo::LABEL_SM)
                .color(t.text_primary),
        )
        .child(text(status_label).font(typo::LABEL_SM).color(status_color));

    let mut card = col()
        .key("settings-sidebar-update-footer")
        .w_full()
        .gap(8.0)
        .px(10.0)
        .py(10.0)
        .radius(8.0)
        .fill(t.active_tab_bg)
        .border(1.0, t.border)
        .child(version_row);

    if let UpdateUiStatus::Downloading {
        percent: Some(p), ..
    } = &s.update_status
    {
        let filled = u32::from(*p);
        let remaining = 100_u32.saturating_sub(filled);
        let mut bar = row()
            .w_full()
            .h(3.0)
            .radius(2.0)
            .fill(t.surface_container);
        if filled > 0 {
            #[allow(clippy::cast_precision_loss)]
            let flex_fill = filled as f32;
            bar = bar.child(el().h(3.0).grow(flex_fill).radius(2.0).fill(t.primary));
        }
        if remaining > 0 {
            #[allow(clippy::cast_precision_loss)]
            let flex_rem = remaining as f32;
            bar = bar.child(el().h(3.0).grow(flex_rem));
        }
        card = card.child(bar);
    }

    if let Some(feedback) = s.updater_feedback_error {
        card = card.child(text(feedback).font(typo::LABEL_SM).color(t.error));
    }

    match &s.update_status {
        UpdateUiStatus::Idle | UpdateUiStatus::UpToDate | UpdateUiStatus::Error { .. } => {
            let label = if matches!(s.update_status, UpdateUiStatus::Error { .. }) {
                "重试检查"
            } else {
                "检查更新"
            };
            card = card.child(
                row()
                    .key("settings-check-update")
                    .role("button")
                    .label(label)
                    .focusable(true)
                    .w_full()
                    .center()
                    .px(10.0)
                    .py(6.0)
                    .radius(6.0)
                    .fill(t.surface_container)
                    .hover_fill(t.hover_bg)
                    .border(1.0, t.border)
                    .motion(motion::SNAPPY)
                    .on_press(SlexAppState::check_for_updates)
                    .child(text(label).font(typo::LABEL_LG).color(t.text_primary)),
            );
        }
        UpdateUiStatus::Ready { .. } => {
            card = card.child(
                row()
                    .key("settings-install-update")
                    .role("button")
                    .label("重启以更新")
                    .focusable(true)
                    .w_full()
                    .center()
                    .px(10.0)
                    .py(6.0)
                    .radius(6.0)
                    .fill(t.primary)
                    .hover_fill(t.primary_hover)
                    .motion(motion::SNAPPY)
                    .on_press(SlexAppState::install_update)
                    .child(text("重启以更新").font(typo::LABEL_LG).color(t.on_primary)),
            );
        }
        UpdateUiStatus::Installed { .. } => {
            card = card.child(
                row()
                    .key("settings-restart-installed-update")
                    .role("button")
                    .label("立即重启应用")
                    .focusable(true)
                    .w_full()
                    .center()
                    .px(10.0)
                    .py(6.0)
                    .radius(6.0)
                    .fill(t.primary)
                    .hover_fill(t.primary_hover)
                    .motion(motion::SNAPPY)
                    .on_press(|st: &mut SlexAppState, tx: &mut rune::Tx| {
                        st.restart_for_installed_update(tx);
                    })
                    .child(text("立即重启应用").font(typo::LABEL_LG).color(t.on_primary)),
            );
        }
        UpdateUiStatus::DownloadRequired { .. } => {
            card = card.child(
                row()
                    .key("settings-download-update")
                    .role("button")
                    .label("前往下载")
                    .focusable(true)
                    .w_full()
                    .center()
                    .px(10.0)
                    .py(6.0)
                    .radius(6.0)
                    .fill(t.primary)
                    .hover_fill(t.primary_hover)
                    .motion(motion::SNAPPY)
                    .on_press(SlexAppState::install_update)
                    .child(text("前往下载").font(typo::LABEL_LG).color(t.on_primary)),
            );
        }
        UpdateUiStatus::Checking
        | UpdateUiStatus::Downloading { .. }
        | UpdateUiStatus::OpeningDownload { .. }
        | UpdateUiStatus::Installing { .. }
        | UpdateUiStatus::Starting => {
            let hint = match s.update_status {
                UpdateUiStatus::Installing { .. } => "正在准备重启...",
                UpdateUiStatus::OpeningDownload { .. } => "正在打开下载页...",
                UpdateUiStatus::Downloading { .. } => "正在下载更新包...",
                _ => "请稍候...",
            };
            card = card.child(
                row()
                    .w_full()
                    .center()
                    .px(10.0)
                    .py(6.0)
                    .radius(6.0)
                    .fill(t.surface_container)
                    .child(text(hint).font(typo::LABEL_SM).color(t.text_secondary)),
            );
        }
        UpdateUiStatus::Disabled => {}
    }

    card
}
