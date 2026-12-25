use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rune::{AppHandle, ColorScheme, Live, Pixels, TextEdit, Tray, Tx, Waker, WindowHandle};
use rune_update::machine::View as UpdateView;
use rune_update::service::{Answer as UpdateAnswer, Ticket as UpdateTicket, UpdaterService};
use slex_core::cache::{ocr_config_fingerprint, translator_config_fingerprint};
use slex_core::config::{
    OcrBackendConfig, OcrEngineConfig, OcrPromptPreset, PromptConfig, TranslationPromptPreset,
    TranslatorConfig, TranslatorKind, default_llm_system_prompt, default_llm_user_prompt,
    default_system_ocr_name, default_vlm_ocr_prompt, default_webdav_remote_path,
};
use slex_core::webdav::{WebDavTargetIdentity, parse_and_merge_pulled_toml, syncable_config_hash};
use slex_core::{
    AppConfig, AttemptId, BackendCommand, BackendEvent, BackendHandle, CacheOpKind, CacheStats,
    ConfigStore, DetectedCode, ImageData, Language, LogLevel, ModelDownloadSource, OcrMode,
    OcrOutputView, OperationSlot, PaddleOcrModelVariant, PaddleOcrModelsSnapshot, ProxyMode, Rect,
    RequestId, SavedWindowPlacement, ThemePreference, TriggerSource, WebDavConfig, WebDavOpKind,
    validate_http_url,
};
use slex_platform::{PlatformServices, ScreenFrame};

use crate::shell::{self, RegisteredHotkeys, ShellLifecycle};
use crate::updater::{self, UpdateUiStatus};
use crate::windows;

const AUTO_SAVE_DEBOUNCE_SECS: f64 = 0.85;
const PLACEMENT_SAVE_DEBOUNCE_SECS: f64 = 0.50;
pub const AUTO_TRANSLATE_DEBOUNCE_SECS: f64 = 0.45;
const MINI_RESIZE_IGNORE_SECS: f64 = 0.65;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowSlot {
    Mini,
    Ocr,
    Settings,
}

pub const SOURCE_LANG_CHOICES: &[(Language, &str)] = &[
    (Language::Auto, "自动检测"),
    (Language::En, "英语"),
    (Language::ZhCn, "简体中文"),
    (Language::Ja, "日语"),
    (Language::Fr, "法语"),
];

pub const TARGET_LANG_CHOICES: &[(Language, &str)] = &[
    (Language::Auto, "自动切换"),
    (Language::ZhCn, "简体中文"),
    (Language::En, "英语"),
    (Language::Ja, "日语"),
    (Language::ZhTw, "繁體中文"),
];

pub const OCR_LANG_OPTIONS: &[&str] = &["跟随设置", "简体中文", "英语", "日语", "韩语"];
pub const OCR_LANG_HINTS: &[Option<&str>] =
    &[None, Some("zh-Hans"), Some("en"), Some("ja"), Some("ko")];

fn ocr_lang_hint_to_idx(hint: Option<&str>) -> usize {
    let Some(h) = hint.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    OCR_LANG_HINTS
        .iter()
        .position(|opt| opt.is_some_and(|v| v.eq_ignore_ascii_case(h)))
        .unwrap_or(0)
}

pub const SETTINGS_DEFAULT_SOURCE_CHOICES: &[(Language, &str)] = &[
    (Language::Auto, "自动检测"),
    (Language::En, "英语"),
    (Language::ZhCn, "简体中文"),
    (Language::Ja, "日语"),
];

pub const SETTINGS_DEFAULT_TARGET_CHOICES: &[(Language, &str)] = &[
    (Language::Auto, "自动切换"),
    (Language::ZhCn, "简体中文"),
    (Language::En, "英语"),
    (Language::ZhTw, "繁體中文"),
    (Language::Ja, "日语"),
];

pub const SETTINGS_PROXY_OPTS: &[&str] = &["跟随系统代理", "直连", "自定义 HTTP / HTTPS"];
pub const SETTINGS_OCR_NATIVE_LANG_LABELS: &[&str] =
    &["自动识别", "简体中文", "英语", "日语", "韩语"];
pub const SETTINGS_OCR_NATIVE_LANG_CHOICES: &[(Option<&str>, &str)] = &[
    (None, "自动识别"),
    (Some("zh-Hans"), "简体中文"),
    (Some("en"), "英语"),
    (Some("ja"), "日语"),
    (Some("ko"), "韩语"),
];
pub const SETTINGS_THEME_OPTS: &[&str] = &["跟随系统", "极简浅色", "极简深色"];
pub const SETTINGS_FONT_SIZE_OPTS: &[&str] = &["13 px · 紧凑", "14 px · 标准", "16 px · 舒适"];
pub const SETTINGS_MINI_WIDTH_OPTS: &[&str] = &["540 px", "600 px", "680 px"];
pub const SETTINGS_OPACITY_OPTS: &[&str] = &["70% · 轻透", "84% · 标准磨砂", "95% · 高对比"];
pub const SETTINGS_LOG_LEVEL_OPTS: &[&str] = &[
    "Error（仅错误）",
    "Warn（警告）",
    "Info（默认）",
    "Debug（调试）",
    "Trace（详细）",
];
pub const SETTINGS_CACHE_TTL_OPTS: &[&str] =
    &["24 小时（1 天）", "7 天（默认）", "30 天", "永不过期"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveScreen {
    TranslatorMini,
    OcrPanel,
    Settings(SettingsTab),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Sources,
    Ocr,
    Shortcuts,
    Appearance,
}

impl SettingsTab {
    pub const ALL: [Self; 5] = [
        Self::General,
        Self::Sources,
        Self::Ocr,
        Self::Shortcuts,
        Self::Appearance,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::General => "通用设置",
            Self::Sources => "翻译来源",
            Self::Ocr => "OCR 引擎",
            Self::Shortcuts => "快捷键",
            Self::Appearance => "外观与窗口",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::General => "配置默认语言、小窗弹出行为与网络选项",
            Self::Sources => "管理传统翻译引擎与 AI 模型接口及启用顺序",
            Self::Ocr => "设置默认本地识别引擎、视觉大模型与文本处理",
            Self::Shortcuts => "自定义全局划词、截图识别与来源切换热键",
            Self::Appearance => "调整主题配色模式、置顶行为与阅读排版字号",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::General => "settings-tab-general",
            Self::Sources => "settings-tab-sources",
            Self::Ocr => "settings-tab-ocr",
            Self::Shortcuts => "settings-tab-shortcuts",
            Self::Appearance => "settings-tab-appearance",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceGroup {
    Engine,
    Ai,
}

impl SourceGroup {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Engine => "引擎",
            Self::Ai => "AI",
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug)]
pub struct ProviderItem {
    pub id: String,
    pub name: String,
    pub group: SourceGroup,
    pub enabled: bool,
    pub meta: String,
    pub active_prompt_id: Option<String>,
    pub config_fingerprint: Option<String>,
    pub active_attempt_id: Option<AttemptId>,
    pub min_expected_attempt_id: Option<AttemptId>,
    pub pending_retry_seq: Option<u64>,
    pub translation: String,
    pub streaming: bool,
    pub completed: bool,
    pub error: Option<String>,
    pub latency_ms: Option<u64>,
    pub from_cache: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrGroup {
    Local,
    CloudApi,
    Vlm,
}

impl OcrGroup {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Local => "本地",
            Self::CloudApi => "云端",
            Self::Vlm => "VLM",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OcrTranslationResult {
    pub provider_id: String,
    pub provider_name: String,
    pub text: String,
    pub error: Option<String>,
    pub streaming: bool,
    pub completed: bool,
    pub from_cache: bool,
}

#[derive(Clone, Debug)]
pub struct OcrEngineItem {
    pub id: String,
    pub name: String,
    pub group: OcrGroup,
    pub active_prompt_id: Option<String>,
    pub config_fingerprint: String,
    pub default_language_hint: Option<String>,
    pub recognized_text: String,
    pub translated_text: String,
    pub translations: Vec<OcrTranslationResult>,
    pub recognized_for_image_seq: Option<u64>,
    pub recognized_lang_hint: Option<String>,
    pub ocr_from_cache: bool,
    pub ocr_latency_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrOutputMode {
    Original,
    Translated,
}

/// Identity of the OCR result text currently bound to `ocr_result_edit`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OcrEditTarget {
    engine_id: String,
    mode: OcrOutputMode,
    provider_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslationPhase {
    Idle,
    Submitting,
    Streaming,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeTarget {
    Mini,
    Ocr,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigSaveState {
    Idle,
    Applying,
    Saved,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebDavBusyKind {
    Testing,
    Uploading,
    Downloading,
    Applying,
}

#[derive(Clone, Debug)]
pub struct WebDavPullSnapshot {
    pub base_committed_hash: Option<String>,
    pub base_candidate_hash: Option<String>,
    pub base_draft_revision: u64,
}

#[derive(Clone, Debug)]
pub struct ActiveWebDavRequest {
    pub request_id: u64,
    pub kind: WebDavBusyKind,
    pub target: WebDavTargetIdentity,
    pub is_auto: bool,
    pub pull_snapshot: Option<WebDavPullSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PromptChangeTarget {
    Translator(String),
    OcrEngine(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPromptChange {
    pub target: PromptChangeTarget,
    pub prompt_id: Option<String>,
    pub notice_target: NoticeTarget,
    pub from_settings: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InFlightPromptTx {
    pub tx_id: u64,
    pub target: PromptChangeTarget,
    pub prompt_id: Option<String>,
    pub notice_target: NoticeTarget,
    pub captured_request_id: Option<RequestId>,
    pub captured_image_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeferredPromptRefresh {
    pub target: PromptChangeTarget,
    pub captured_request_id: Option<RequestId>,
    pub captured_image_seq: u64,
}

#[derive(Clone, Debug)]
pub enum PendingConfigOp {
    Save {
        tx_id: u64,
        candidate: Box<AppConfig>,
    },
    WebDavPull {
        tx_id: u64,
        candidate: Box<AppConfig>,
        synced_hash: String,
        target: WebDavTargetIdentity,
        target_fp: (bool, WebDavTargetIdentity, String),
        is_startup: bool,
        pull_snapshot: Option<WebDavPullSnapshot>,
    },
    Rollback {
        tx_id: u64,
        disk_error: String,
        webdav_pull_target_fp: Option<(bool, WebDavTargetIdentity, String)>,
        prompt_rollback_notice: Option<(NoticeTarget, PromptChangeTarget)>,
        is_conflict: bool,
    },
}

impl PendingConfigOp {
    pub const fn tx_id(&self) -> u64 {
        match self {
            Self::Save { tx_id, .. }
            | Self::WebDavPull { tx_id, .. }
            | Self::Rollback { tx_id, .. } => *tx_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftField {
    Name,
    EndpointOrUrl,
    ApiKey,
    Model,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrDraftField {
    Name,
    BaseUrl,
    ApiKey,
    Model,
    Prompt,
    PaddleApiUrl,
    PaddleToken,
    PaddleModel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaddleApiFlag {
    DocOrientation,
    DocUnwarping,
    TextlineOrientation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaddleOcrDownloadUiState {
    pub op_id: u64,
    pub variant: PaddleOcrModelVariant,
    pub stage: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub cancelling: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslationPromptField {
    Name,
    SystemPrompt,
    UserPromptTemplate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrPromptField {
    Name,
    Prompt,
}

#[derive(Clone, Debug)]
pub struct TranslationPromptDraft {
    pub id: String,
    pub name: TextEdit,
    pub system_prompt: TextEdit,
    pub user_prompt_template: TextEdit,
}

impl TranslationPromptDraft {
    pub fn from_config(cfg: &TranslationPromptPreset) -> Self {
        Self {
            id: cfg.id.clone(),
            name: TextEdit::new(&cfg.name),
            system_prompt: TextEdit::new(&cfg.system_prompt),
            user_prompt_template: TextEdit::new(&cfg.user_prompt_template),
        }
    }

    pub fn to_config(&self) -> TranslationPromptPreset {
        let trimmed_name = self.name.text.trim();
        TranslationPromptPreset {
            id: self.id.clone(),
            name: if trimmed_name.is_empty() {
                self.id.clone()
            } else {
                trimmed_name.to_string()
            },
            system_prompt: self.system_prompt.text.clone(),
            user_prompt_template: self.user_prompt_template.text.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct OcrPromptDraft {
    pub id: String,
    pub name: TextEdit,
    pub prompt: TextEdit,
}

impl OcrPromptDraft {
    pub fn from_config(cfg: &OcrPromptPreset) -> Self {
        Self {
            id: cfg.id.clone(),
            name: TextEdit::new(&cfg.name),
            prompt: TextEdit::new(&cfg.prompt),
        }
    }

    pub fn to_config(&self) -> OcrPromptPreset {
        let trimmed_name = self.name.text.trim();
        OcrPromptPreset {
            id: self.id.clone(),
            name: if trimmed_name.is_empty() {
                self.id.clone()
            } else {
                trimmed_name.to_string()
            },
            prompt: self.prompt.text.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslatorPreset {
    OpenAiCustom,
    GoogleTranslate,
    DeepL,
}

impl TranslatorPreset {
    pub const ALL: [Self; 3] = [Self::OpenAiCustom, Self::GoogleTranslate, Self::DeepL];

    pub const fn menu_label(self) -> &'static str {
        match self {
            Self::OpenAiCustom => "自定义 OpenAI 兼容接口",
            Self::GoogleTranslate => "Google Translate · 传统引擎",
            Self::DeepL => "DeepL / DeepLX · 传统引擎",
        }
    }

    pub const fn default_name(self) -> &'static str {
        match self {
            Self::OpenAiCustom => "OpenAI 兼容",
            Self::GoogleTranslate => "Google Translate",
            Self::DeepL => "DeepL",
        }
    }

    pub const fn id_prefix(self) -> &'static str {
        match self {
            Self::OpenAiCustom => "openai_custom",
            Self::GoogleTranslate => "google",
            Self::DeepL => "deepl",
        }
    }

    pub const fn is_openai_compatible(self) -> bool {
        matches!(self, Self::OpenAiCustom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrPreset {
    SystemNative,
    PaddleOcrLocal,
    PaddleOcrApi,
    CustomVlm,
}

impl OcrPreset {
    pub const ALL: [Self; 4] = [
        Self::SystemNative,
        Self::PaddleOcrLocal,
        Self::PaddleOcrApi,
        Self::CustomVlm,
    ];

    pub const fn menu_label(self) -> &'static str {
        match self {
            Self::SystemNative => "系统原生 OCR（离线）",
            Self::PaddleOcrLocal => "PP-OCRv6 本地离线（Small / Tiny）",
            Self::PaddleOcrApi => "PaddleOCR 官方 API（百度 AI Studio）",
            Self::CustomVlm => "自定义视觉模型 · OpenAI 兼容 VLM",
        }
    }

    pub const fn default_name(self) -> &'static str {
        match self {
            Self::SystemNative => default_system_ocr_name(),
            Self::PaddleOcrLocal => "PP-OCRv6 本地",
            Self::PaddleOcrApi => "PaddleOCR 官方 API",
            Self::CustomVlm => "VLM OCR",
        }
    }

    pub const fn id_prefix(self) -> &'static str {
        match self {
            Self::SystemNative => "system_native",
            Self::PaddleOcrLocal => "paddle_ocr_local",
            Self::PaddleOcrApi => "paddle_ocr_api",
            Self::CustomVlm => "vlm_custom",
        }
    }

    pub const fn is_local(self) -> bool {
        matches!(self, Self::SystemNative | Self::PaddleOcrLocal)
    }

    pub const fn is_vlm(self) -> bool {
        matches!(self, Self::CustomVlm)
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum OcrDraftKind {
    SystemNative {
        language_hint_idx: usize,
        custom_language_hint: Option<String>,
    },
    VlmOpenAi {
        base_url: TextEdit,
        api_key: TextEdit,
        model: TextEdit,
        prompt: TextEdit,
        active_prompt_id: Option<String>,
    },
    PaddleOcrLocal {
        variant: PaddleOcrModelVariant,
        download_source: ModelDownloadSource,
    },
    PaddleOcrApi {
        api_url: TextEdit,
        token: TextEdit,
        model: TextEdit,
        use_doc_orientation_classify: bool,
        use_doc_unwarping: bool,
        use_textline_orientation: bool,
    },
    Mock {
        fixed_text: String,
    },
}

#[derive(Clone, Debug)]
pub struct OcrEngineDraft {
    pub id: String,
    pub name: TextEdit,
    pub enabled: bool,
    pub kind: OcrDraftKind,
}

impl OcrEngineDraft {
    pub fn from_config(cfg: &OcrEngineConfig) -> Self {
        let kind = match &cfg.kind {
            OcrBackendConfig::SystemNative { language_hint } => {
                let matched_idx = SETTINGS_OCR_NATIVE_LANG_CHOICES
                    .iter()
                    .position(|(code, _)| code.map(str::to_string) == *language_hint);
                let (language_hint_idx, custom_language_hint) =
                    matched_idx.map_or_else(|| (0, language_hint.clone()), |idx| (idx, None));
                OcrDraftKind::SystemNative {
                    language_hint_idx,
                    custom_language_hint,
                }
            }
            OcrBackendConfig::VlmOpenAi {
                base_url,
                api_key,
                model,
                prompt,
                active_prompt_id,
            } => OcrDraftKind::VlmOpenAi {
                base_url: TextEdit::new(base_url),
                api_key: TextEdit::new(api_key),
                model: TextEdit::new(model),
                prompt: TextEdit::new(prompt),
                active_prompt_id: active_prompt_id.clone(),
            },
            OcrBackendConfig::PaddleOcrLocal {
                variant,
                download_source,
            } => OcrDraftKind::PaddleOcrLocal {
                variant: *variant,
                download_source: *download_source,
            },
            OcrBackendConfig::PaddleOcrApi {
                api_url,
                token,
                model,
                use_doc_orientation_classify,
                use_doc_unwarping,
                use_textline_orientation,
            } => OcrDraftKind::PaddleOcrApi {
                api_url: TextEdit::new(api_url),
                token: TextEdit::new(token),
                model: TextEdit::new(model),
                use_doc_orientation_classify: *use_doc_orientation_classify,
                use_doc_unwarping: *use_doc_unwarping,
                use_textline_orientation: *use_textline_orientation,
            },
            OcrBackendConfig::Mock { fixed_text } => OcrDraftKind::Mock {
                fixed_text: fixed_text.clone(),
            },
        };
        Self {
            id: cfg.id.clone(),
            name: TextEdit::new(&cfg.name),
            enabled: cfg.enabled,
            kind,
        }
    }

    pub fn to_config(&self) -> OcrEngineConfig {
        let kind = match &self.kind {
            OcrDraftKind::SystemNative {
                language_hint_idx,
                custom_language_hint,
            } => {
                let language_hint = custom_language_hint.clone().or_else(|| {
                    SETTINGS_OCR_NATIVE_LANG_CHOICES
                        .get(*language_hint_idx)
                        .and_then(|(code, _)| code.map(str::to_string))
                });
                OcrBackendConfig::SystemNative { language_hint }
            }
            OcrDraftKind::VlmOpenAi {
                base_url,
                api_key,
                model,
                prompt,
                active_prompt_id,
            } => {
                let trimmed_prompt = prompt.text.trim();
                OcrBackendConfig::VlmOpenAi {
                    base_url: base_url.text.trim().to_string(),
                    api_key: api_key.text.trim().to_string(),
                    model: model.text.trim().to_string(),
                    prompt: if trimmed_prompt.is_empty() {
                        default_vlm_ocr_prompt()
                    } else {
                        trimmed_prompt.to_string()
                    },
                    active_prompt_id: active_prompt_id.clone(),
                }
            }
            OcrDraftKind::PaddleOcrLocal {
                variant,
                download_source,
            } => OcrBackendConfig::PaddleOcrLocal {
                variant: *variant,
                download_source: *download_source,
            },
            OcrDraftKind::PaddleOcrApi {
                api_url,
                token,
                model,
                use_doc_orientation_classify,
                use_doc_unwarping,
                use_textline_orientation,
            } => OcrBackendConfig::PaddleOcrApi {
                api_url: api_url.text.trim().to_string(),
                token: token.text.trim().to_string(),
                model: model.text.trim().to_string(),
                use_doc_orientation_classify: *use_doc_orientation_classify,
                use_doc_unwarping: *use_doc_unwarping,
                use_textline_orientation: *use_textline_orientation,
            },
            OcrDraftKind::Mock { fixed_text } => OcrBackendConfig::Mock {
                fixed_text: fixed_text.clone(),
            },
        };
        let trimmed_name = self.name.text.trim();
        OcrEngineConfig {
            id: self.id.clone(),
            name: if trimmed_name.is_empty() {
                self.id.clone()
            } else {
                trimmed_name.to_string()
            },
            enabled: self.enabled,
            kind,
        }
    }

    pub const fn protocol_badge(&self) -> &'static str {
        match &self.kind {
            OcrDraftKind::SystemNative { .. } => "系统原生",
            OcrDraftKind::VlmOpenAi { .. } => "VLM · OpenAI 兼容",
            OcrDraftKind::PaddleOcrLocal { .. } => "PP-OCRv6 本地",
            OcrDraftKind::PaddleOcrApi { .. } => "PaddleOCR 官方 API",
            OcrDraftKind::Mock { .. } => "Mock",
        }
    }

    pub fn summary_meta(&self) -> String {
        match &self.kind {
            OcrDraftKind::SystemNative {
                language_hint_idx,
                custom_language_hint,
            } => {
                let lang = custom_language_hint.as_deref().unwrap_or_else(|| {
                    SETTINGS_OCR_NATIVE_LANG_LABELS
                        .get(*language_hint_idx)
                        .copied()
                        .unwrap_or("自动识别")
                });
                format!("离线本地引擎 · 首选语种：{lang}")
            }
            OcrDraftKind::VlmOpenAi {
                api_key,
                model,
                base_url,
                ..
            } => {
                let model_s = model.text.trim();
                let model_disp = if model_s.is_empty() {
                    "未填写模型"
                } else {
                    model_s
                };
                let url_s = base_url.text.trim();
                if url_s.is_empty() {
                    return format!("{model_disp} · 未填写 Base URL");
                }
                let is_local = url_s.contains("127.0.0.1") || url_s.contains("localhost");
                if api_key.text.trim().is_empty() {
                    if is_local {
                        format!("{model_disp} · 本地接口")
                    } else {
                        format!("{model_disp} · 未配置 API Key")
                    }
                } else {
                    format!("{model_disp} · Key {}", mask_key(&api_key.text))
                }
            }
            OcrDraftKind::PaddleOcrLocal {
                variant,
                download_source,
            } => format!(
                "离线 ONNX · {} · 源：{}",
                variant.short_label(),
                match download_source {
                    ModelDownloadSource::ModelScope => "ModelScope",
                    ModelDownloadSource::HuggingFace => "HuggingFace",
                }
            ),
            OcrDraftKind::PaddleOcrApi {
                api_url,
                token,
                model,
                ..
            } => {
                let url_s = api_url.text.trim();
                let model_s = model.text.trim();
                let prefix = if model_s.is_empty() {
                    "PaddleOCR API".to_string()
                } else {
                    format!("PaddleOCR · {model_s}")
                };
                if url_s.is_empty() {
                    return format!("{prefix} · 未填写 API URL");
                }
                if token.text.trim().is_empty() {
                    format!("{prefix} · 无 Token")
                } else {
                    format!("{prefix} · Token {}", mask_key(&token.text))
                }
            }
            OcrDraftKind::Mock { .. } => "测试引擎 · Mock OCR".into(),
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum TranslatorDraftKind {
    Google {
        endpoint: TextEdit,
    },
    DeepL {
        endpoint: TextEdit,
        api_key: TextEdit,
        is_deeplx: bool,
    },
    OpenAi {
        base_url: TextEdit,
        api_key: TextEdit,
        model: TextEdit,
        system_prompt: String,
        user_prompt_template: String,
        active_prompt_id: Option<String>,
        temperature: f32,
        stream: bool,
    },
    Mock {
        latency_ms: u64,
        chunk_delay_ms: u64,
        simulate_error: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct TranslatorDraft {
    pub id: String,
    pub name: TextEdit,
    pub enabled: bool,
    pub kind: TranslatorDraftKind,
}

impl TranslatorDraft {
    pub fn from_config(cfg: &TranslatorConfig) -> Self {
        let kind = match &cfg.kind {
            TranslatorKind::Google { endpoint } => TranslatorDraftKind::Google {
                endpoint: TextEdit::new(endpoint),
            },
            TranslatorKind::DeepL {
                endpoint,
                api_key,
                is_deeplx,
            } => TranslatorDraftKind::DeepL {
                endpoint: TextEdit::new(endpoint),
                api_key: TextEdit::new(api_key),
                is_deeplx: *is_deeplx,
            },
            TranslatorKind::OpenAi {
                base_url,
                api_key,
                model,
                system_prompt,
                user_prompt_template,
                active_prompt_id,
                temperature,
                stream,
            } => TranslatorDraftKind::OpenAi {
                base_url: TextEdit::new(base_url),
                api_key: TextEdit::new(api_key),
                model: TextEdit::new(model),
                system_prompt: system_prompt.clone(),
                user_prompt_template: user_prompt_template.clone(),
                active_prompt_id: active_prompt_id.clone(),
                temperature: *temperature,
                stream: *stream,
            },
            TranslatorKind::Mock {
                latency_ms,
                chunk_delay_ms,
                simulate_error,
            } => TranslatorDraftKind::Mock {
                latency_ms: *latency_ms,
                chunk_delay_ms: *chunk_delay_ms,
                simulate_error: simulate_error.clone(),
            },
        };
        Self {
            id: cfg.id.clone(),
            name: TextEdit::new(&cfg.name),
            enabled: cfg.enabled,
            kind,
        }
    }

    pub fn to_config(&self) -> TranslatorConfig {
        let kind = match &self.kind {
            TranslatorDraftKind::Google { endpoint } => TranslatorKind::Google {
                endpoint: endpoint.text.trim().to_string(),
            },
            TranslatorDraftKind::DeepL {
                endpoint,
                api_key,
                is_deeplx,
            } => TranslatorKind::DeepL {
                endpoint: endpoint.text.trim().to_string(),
                api_key: api_key.text.trim().to_string(),
                is_deeplx: *is_deeplx,
            },
            TranslatorDraftKind::OpenAi {
                base_url,
                api_key,
                model,
                system_prompt,
                user_prompt_template,
                active_prompt_id,
                temperature,
                stream,
            } => TranslatorKind::OpenAi {
                base_url: base_url.text.trim().to_string(),
                api_key: api_key.text.trim().to_string(),
                model: model.text.trim().to_string(),
                system_prompt: system_prompt.clone(),
                user_prompt_template: user_prompt_template.clone(),
                active_prompt_id: active_prompt_id.clone(),
                temperature: *temperature,
                stream: *stream,
            },
            TranslatorDraftKind::Mock {
                latency_ms,
                chunk_delay_ms,
                simulate_error,
            } => TranslatorKind::Mock {
                latency_ms: *latency_ms,
                chunk_delay_ms: *chunk_delay_ms,
                simulate_error: simulate_error.clone(),
            },
        };
        let trimmed_name = self.name.text.trim();
        TranslatorConfig {
            id: self.id.clone(),
            name: if trimmed_name.is_empty() {
                self.id.clone()
            } else {
                trimmed_name.to_string()
            },
            enabled: self.enabled,
            kind,
        }
    }

    pub const fn protocol_badge(&self) -> &'static str {
        match &self.kind {
            TranslatorDraftKind::Google { .. } => "Google",
            TranslatorDraftKind::DeepL { is_deeplx, .. } => {
                if *is_deeplx {
                    "DeepLX"
                } else {
                    "DeepL"
                }
            }
            TranslatorDraftKind::OpenAi { .. } => "OpenAI 兼容",
            TranslatorDraftKind::Mock { .. } => "Mock",
        }
    }

    pub fn summary_meta(&self) -> String {
        match &self.kind {
            TranslatorDraftKind::Google { .. } => "内置免密钥通道".into(),
            TranslatorDraftKind::DeepL {
                api_key, is_deeplx, ..
            } => {
                if *is_deeplx {
                    "DeepLX 兼容通道".into()
                } else if api_key.text.trim().is_empty() {
                    "未配置 API Key".into()
                } else {
                    format!("API Key 已配置 ({})", mask_key(&api_key.text))
                }
            }
            TranslatorDraftKind::OpenAi {
                api_key,
                model,
                base_url,
                ..
            } => {
                let model_s = model.text.trim();
                let model_disp = if model_s.is_empty() {
                    "未填写模型"
                } else {
                    model_s
                };
                let url_s = base_url.text.trim();
                if url_s.is_empty() {
                    return format!("{model_disp} · 未填写 Base URL");
                }
                let is_local = url_s.contains("127.0.0.1") || url_s.contains("localhost");
                if api_key.text.trim().is_empty() {
                    if is_local {
                        format!("{model_disp} · 本地接口")
                    } else {
                        format!("{model_disp} · 未配置 API Key")
                    }
                } else {
                    format!("{model_disp} · Key {}", mask_key(&api_key.text))
                }
            }
            TranslatorDraftKind::Mock { latency_ms, .. } => {
                format!("测试引擎 · Mock ({latency_ms} ms)")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureWindowSnapshot {
    pub mini_was_visible: bool,
    pub ocr_was_open: bool,
}

#[derive(Clone, Debug)]
pub struct RegionCaptureState {
    pub generation: u64,
    pub frame_image: ImageData,
    pub frame_pixels: Pixels,
    pub mode: OcrMode,
    pub snapshot: CaptureWindowSnapshot,
    pub drag_start: Option<(f32, f32)>,
    pub drag_current: Option<(f32, f32)>,
    pub surface_size: (f32, f32),
    pub scale_factor: f32,
}

#[derive(Clone, Debug, Default)]
pub enum CaptureLifecycle {
    #[default]
    Idle,
    Capturing {
        generation: u64,
        mode: OcrMode,
        snapshot: CaptureWindowSnapshot,
    },
    Selecting(RegionCaptureState),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeCopyAction {
    Payload,
    WifiPassword,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug)]
pub struct OcrSession {
    pub request_id: Option<RequestId>,
    pub image_seq: u64,
    pub target_engine_id: Option<String>,
    pub target_engine_fingerprint: Option<String>,
    pub target_lang_hint: Option<String>,
    pub translation_provider_id: Option<String>,
    pub image_size: Option<(u32, u32)>,
    pub last_image: Option<ImageData>,
    pub preview_pixels: Option<Pixels>,
    pub preview_scale: f32,
    pub preview_zoom: Live<f32>,
    pub preview_pan: Live<[f32; 2]>,
    pub preview_dragging: bool,
    pub preview_drag_start_pan: [f32; 2],
    pub preview_viewport_size: (f32, f32),
    pub detected_codes: Vec<DetectedCode>,
    pub hovered_code_idx: Option<usize>,
    pub selected_code_idx: Option<usize>,
    pub codes_expanded: bool,
    pub code_copied_action: Option<(usize, CodeCopyAction)>,
    pub code_copied_clear_at: Option<f64>,
    pub ocr_recognizing: bool,
    pub running: bool,
    pub error: Option<String>,
}

impl Default for OcrSession {
    fn default() -> Self {
        Self {
            request_id: None,
            image_seq: 0,
            target_engine_id: None,
            target_engine_fingerprint: None,
            target_lang_hint: None,
            translation_provider_id: None,
            image_size: None,
            last_image: None,
            preview_pixels: None,
            preview_scale: 1.0,
            preview_zoom: Live::new(1.0),
            preview_pan: Live::new([0.0, 0.0]),
            preview_dragging: false,
            preview_drag_start_pan: [0.0, 0.0],
            preview_viewport_size: (0.0, 0.0),
            detected_codes: Vec::new(),
            hovered_code_idx: None,
            selected_code_idx: None,
            codes_expanded: false,
            code_copied_action: None,
            code_copied_clear_at: None,
            ocr_recognizing: false,
            running: false,
            error: None,
        }
    }
}

impl OcrSession {
    pub const PREVIEW_MIN_ZOOM: f32 = 0.5;
    pub const PREVIEW_MAX_ZOOM: f32 = 8.0;

    pub fn reset_preview_transform(&mut self) {
        self.preview_zoom.set(1.0);
        self.preview_pan.set([0.0, 0.0]);
        self.preview_dragging = false;
        self.preview_drag_start_pan = [0.0, 0.0];
    }

    /// Scales the OCR preview by `factor` around viewport point `(anchor_x, anchor_y)`.
    /// Also shifts `preview_drag_start_pan` if a drag is currently active so panning stays smooth.
    /// Returns `true` if the zoom level changed.
    pub fn zoom_preview_at(&mut self, factor: f32, anchor_x: f32, anchor_y: f32) -> bool {
        if !factor.is_finite() || factor <= 0.0 {
            return false;
        }
        let old_zoom = self.preview_zoom.get();
        let new_zoom = (old_zoom * factor).clamp(Self::PREVIEW_MIN_ZOOM, Self::PREVIEW_MAX_ZOOM);
        if (new_zoom - old_zoom).abs() <= f32::EPSILON {
            return false;
        }
        let ratio = new_zoom / old_zoom;
        let [old_x, old_y] = self.preview_pan.get();
        let new_x = (anchor_x - old_x).mul_add(-ratio, anchor_x);
        let new_y = (anchor_y - old_y).mul_add(-ratio, anchor_y);
        self.preview_zoom.set(new_zoom);
        self.preview_pan.set([new_x, new_y]);
        if self.preview_dragging {
            self.preview_drag_start_pan[0] += new_x - old_x;
            self.preview_drag_start_pan[1] += new_y - old_y;
        }
        true
    }
}

#[allow(clippy::struct_excessive_bools)]
pub struct SlexAppState {
    /// Used only by headless `--scene` fixtures to select which demo view to render.
    pub screen: ActiveScreen,
    /// Currently selected tab in the independent Settings window.
    pub settings_tab: SettingsTab,
    pub theme_mode: ThemeMode,
    pub mini_pinned: bool,
    pub ocr_pinned: bool,
    pub is_demo_scene: bool,

    // Native window handles & lifecycle (multi-window architecture)
    pub app_handle: Option<AppHandle<Self>>,
    pub mini_window: Option<WindowHandle>,
    pub ocr_window: Option<WindowHandle>,
    pub settings_window: Option<WindowHandle>,
    pub capture_window: Option<WindowHandle>,
    pub capture_lifecycle: CaptureLifecycle,
    pub capture_generation: u64,
    pub mini_focused: bool,
    pub shell_lifecycle: ShellLifecycle,
    pub tray: Option<Tray>,
    pub tray_host_shown: Option<bool>,
    pub registered_hotkeys: RegisteredHotkeys,
    pub shortcut_errors: Vec<String>,
    pub selection_capture_in_flight: bool,
    /// True once a confirmed tray icon or `toggle_mini` global hotkey can recover a hidden Mini window.
    pub has_global_recovery_entry: bool,
    pub updater: Option<UpdaterService>,
    pub update_status: UpdateUiStatus,
    pub updater_ticket: Option<UpdateTicket>,
    pub updater_opening_external: bool,
    pub updater_feedback_error: Option<&'static str>,

    // Translator Mini state
    pub source_lang: Language,
    pub target_lang: Language,
    pub source_input: TextEdit,
    pub last_submitted_text: String,
    pub last_observed_source_text: String,
    pub auto_translate_due_at: Option<f64>,
    pub mini_result_expanded: bool,
    pub mini_window_expanded: bool,
    pub mini_logical_width: f32,
    pub mini_expanded_height_logical: f32,
    pub mini_resize_ignore_until: Option<Instant>,
    pub mini_height_animation_pending: bool,
    pub mini_submit_seq: u64,
    pub mini_dropdown: Option<&'static str>,
    pub mini_prompt_dropdown_provider_id: Option<String>,
    pub providers: Vec<ProviderItem>,
    pub active_provider_id: Option<String>,
    pub translation_phase: TranslationPhase,
    pub sources_popover_open: bool,
    pub sources_search: TextEdit,
    pub copied_feedback: bool,
    pub copied_clear_at: Option<f64>,

    // OCR Panel state
    pub ocr_lang_idx: usize,
    pub ocr_lang_dirty: bool,
    pub ocr_mode: OcrOutputMode,
    pub ocr_render_markdown: bool,
    pub math_client: rune_kit::math::Client,
    pub ocr_translation_provider_id: Option<String>,
    pub ocr_dropdown: Option<&'static str>,
    pub ocr_prompt_dropdown_engine_id: Option<String>,
    pub ocr_submit_seq: u64,
    pub ocr_engines: Vec<OcrEngineItem>,
    pub active_ocr_engine_idx: usize,
    pub ocr_popover_open: bool,
    pub ocr_search: TextEdit,
    pub ocr_session: OcrSession,
    pub ocr_copied_feedback: bool,
    pub ocr_copied_clear_at: Option<f64>,
    pub ocr_result_edit: TextEdit,
    ocr_result_edit_target: Option<OcrEditTarget>,
    ocr_result_edit_synced_text: String,

    // Settings state (hydrated from AppConfig & persisted on save)
    pub settings_dropdown: Option<&'static str>,
    pub queued_prompt_changes: Vec<QueuedPromptChange>,
    pub in_flight_prompt_tx: Option<InFlightPromptTx>,
    pub deferred_prompt_refreshes: Vec<DeferredPromptRefresh>,
    pub mini_prompt_notice_source: Option<(PromptChangeTarget, String)>,
    pub ocr_prompt_notice_source: Option<(PromptChangeTarget, String)>,
    pub settings_prompt_notice_source: Option<(PromptChangeTarget, String)>,
    pub next_retry_seq: u64,
    pub config_save_state: ConfigSaveState,
    pub saved_clear_at: Option<f64>,
    pub general_source_lang: Language,
    pub general_target_lang: Language,
    pub launch_at_login: bool,
    pub launch_at_login_supported: bool,
    pub autostart_in_flight: bool,
    pub autostart_pending_refresh: bool,
    pub autostart_notice_text: Option<String>,
    pub auto_copy_result: bool,
    pub auto_hide_on_blur: bool,
    pub proxy_mode_idx: usize,
    pub proxy_url_edit: TextEdit,
    pub draft_translators: Vec<TranslatorDraft>,
    pub draft_ocr_engines: Vec<OcrEngineDraft>,
    pub draft_translation_prompts: Vec<TranslationPromptDraft>,
    pub draft_ocr_prompts: Vec<OcrPromptDraft>,
    pub draft_revision: u64,
    pub saving_draft_revision: u64,
    pub editing_translator_id: Option<String>,
    pub editing_ocr_engine_id: Option<String>,
    pub editing_translation_prompt_id: Option<String>,
    pub editing_ocr_prompt_id: Option<String>,
    pub scratch_edit: TextEdit,
    pub ocr_auto_translate: bool,
    pub ocr_merge_lines: bool,
    pub hk_input_edit: TextEdit,
    pub hk_selection_edit: TextEdit,
    pub hk_ocr_edit: TextEdit,
    pub hk_ocr_silent_edit: TextEdit,
    pub disable_hotkeys_in_fullscreen: bool,
    pub appearance_theme_idx: usize,
    pub default_window_pinned: bool,
    pub font_size_idx: usize,
    pub mini_width_idx: usize,
    pub window_opacity_idx: usize,
    pub log_level_idx: usize,
    pub cache_enabled: bool,
    pub cache_ttl_idx: usize,
    pub cache_ttl_dirty: bool,
    pub cache_stats: Option<CacheStats>,
    pub cache_stats_error: Option<String>,
    pub cache_clearing: bool,
    pub last_cache_event_seq: u64,
    pub webdav_enabled: bool,
    pub webdav_server_url_edit: TextEdit,
    pub webdav_username_edit: TextEdit,
    pub webdav_password_edit: TextEdit,
    pub webdav_remote_path_edit: TextEdit,
    pub webdav_auto_upload: bool,
    pub webdav_auto_pull: bool,
    pub webdav_busy: bool,
    pub webdav_busy_kind: Option<WebDavBusyKind>,
    pub webdav_status_text: Option<String>,
    pub webdav_status_is_error: bool,
    pub next_webdav_request_id: u64,
    pub active_webdav_request: Option<ActiveWebDavRequest>,
    pub pending_auto_upload_config: Option<AppConfig>,
    pub last_synced_state: Option<(WebDavTargetIdentity, String)>,
    pub last_observed_webdav_fingerprint: (bool, WebDavTargetIdentity, String),
    pub last_observed_webdav_auto_upload: bool,
    pub next_config_tx_id: u64,
    pub quick_pref_disk_dirty: bool,
    pub webdav_conflicted_targets: Vec<WebDavTargetIdentity>,
    pub ui_font_dirty: bool,
    pub ui_width_dirty: bool,
    pub ui_opacity_dirty: bool,

    // Persisted window placements (position & size per window)
    pub saved_mini_placement: Option<SavedWindowPlacement>,
    pub saved_ocr_placement: Option<SavedWindowPlacement>,
    pub saved_settings_placement: Option<SavedWindowPlacement>,
    pub placement_save_due_at: Option<f64>,

    // Backend, platform & persistence
    pub config: AppConfig,
    pub last_observed_candidate: AppConfig,
    pub last_failed_candidate: Option<AppConfig>,
    pub config_rollback_failed: bool,
    pub auto_save_due_at: Option<f64>,
    pub auto_save_pending_after_apply: bool,
    pub pending_config_op: Option<PendingConfigOp>,
    pub config_path: PathBuf,
    pub config_load_error: Option<String>,
    pub platform: PlatformServices,
    pub backend: Option<BackendHandle>,
    pub active_request_id: Option<RequestId>,
    pub global_notice: Option<String>,
    pub mini_notice: Option<String>,
    pub ocr_notice: Option<String>,
    pub settings_notice: Option<String>,
    pub paddle_models_status: PaddleOcrModelsSnapshot,
    pub paddle_status_seq: u64,
    pub next_paddle_op_id: u64,
    pub paddle_download_active: Option<PaddleOcrDownloadUiState>,
    pub paddle_download_error: Option<(PaddleOcrModelVariant, String)>,
    pub clock_now: f64,
}

impl Default for SlexAppState {
    fn default() -> Self {
        Self::new()
    }
}

impl SlexAppState {
    pub fn new() -> Self {
        Self::from_config_and_platform(default_config_path(), slex_platform::native_services())
    }

    pub fn from_config_and_platform(config_path: PathBuf, platform: PlatformServices) -> Self {
        let (config, config_load_error) = match ConfigStore::load_or_default(&config_path) {
            Ok(cfg) => (cfg, None),
            Err(err) => (
                AppConfig::default(),
                Some(format!("配置文件加载失败，已只读回退至默认配置：{err}")),
            ),
        };

        let providers = providers_from_config(&config.translators, &config.prompts);
        let active_provider_id = config
            .ui
            .active_translator_id
            .as_deref()
            .filter(|id| providers.iter().any(|p| p.enabled && p.id == *id))
            .map(str::to_string)
            .or_else(|| first_enabled_provider_id(&providers));
        let source_lang = config
            .ui
            .mini_source_lang
            .clone()
            .unwrap_or_else(|| config.language.default_source.clone());
        let target_lang = config
            .ui
            .mini_target_lang
            .clone()
            .unwrap_or_else(|| config.language.default_target.clone());
        let general_source_lang = config.language.default_source.clone();
        let general_target_lang = config.language.default_target.clone();
        let ocr_engines = production_ocr_engines_from_config(&config.ocr.engines, &config.prompts);
        let active_ocr_engine_idx = config
            .ocr
            .resolve_default_engine_id()
            .and_then(|id| ocr_engines.iter().position(|e| e.id == id))
            .unwrap_or(0);
        let ocr_lang_idx = ocr_lang_hint_to_idx(config.ocr.preferred_language.as_deref());
        let proxy_mode_idx = match config.network.effective_proxy_mode() {
            ProxyMode::System => 0,
            ProxyMode::Direct => 1,
            ProxyMode::Custom => 2,
        };
        let proxy_url_str = config.network.proxy_url.clone().unwrap_or_default();
        let draft_translators: Vec<TranslatorDraft> = config
            .translators
            .iter()
            .map(TranslatorDraft::from_config)
            .collect();
        let draft_ocr_engines: Vec<OcrEngineDraft> = config
            .ocr
            .engines
            .iter()
            .map(OcrEngineDraft::from_config)
            .collect();
        let draft_translation_prompts: Vec<TranslationPromptDraft> = config
            .prompts
            .translation
            .iter()
            .map(TranslationPromptDraft::from_config)
            .collect();
        let draft_ocr_prompts: Vec<OcrPromptDraft> = config
            .prompts
            .ocr
            .iter()
            .map(OcrPromptDraft::from_config)
            .collect();
        let ocr_auto_translate = matches!(config.ocr.default_mode, OcrMode::TranslateAndShow);
        let ocr_mode = match config.ocr.output_view {
            OcrOutputView::Original => OcrOutputMode::Original,
            OcrOutputView::Translated => OcrOutputMode::Translated,
        };
        let ocr_render_markdown = config.ocr.render_markdown;
        let ocr_merge_lines = config.text_clean.merge_line_breaks;
        let global_notice = config_load_error.clone();

        let (appearance_theme_idx, theme_mode) = match config.ui.theme {
            ThemePreference::System => (0, ThemeMode::System),
            ThemePreference::Light => (1, ThemeMode::Light),
            ThemePreference::Dark => (2, ThemeMode::Dark),
        };
        let font_size_idx = font_size_to_idx(config.ui.font_size);
        let mini_width_idx = mini_width_to_idx(config.ui.mini_width);
        let window_opacity_idx = opacity_pct_to_idx(config.ui.window_opacity_pct);
        let log_level_idx = log_level_to_idx(config.ui.log_level);
        let cache_enabled = config.cache.enabled;
        let cache_ttl_idx = cache_ttl_to_idx(config.cache.ttl_hours);
        let webdav_enabled = config.webdav.enabled;
        let webdav_server_url_edit = TextEdit::new(&config.webdav.server_url);
        let webdav_username_edit = TextEdit::new(&config.webdav.username);
        let webdav_password_edit = TextEdit::new(&config.webdav.password);
        let webdav_remote_path_edit = TextEdit::new(&config.webdav.remote_path);
        let webdav_auto_upload = config.webdav.auto_upload_on_change;
        let webdav_auto_pull = config.webdav.auto_pull_on_startup;
        let last_observed_webdav_fingerprint = (
            config.webdav.enabled,
            WebDavTargetIdentity::from_config(&config.webdav),
            config.webdav.password.clone(),
        );
        let default_window_pinned = config.ui.default_pinned;
        let auto_copy_result = config.ui.auto_copy_result;
        let auto_hide_on_blur = config.ui.auto_hide_on_blur;
        let launch_at_login_supported = platform.autostart.is_supported();
        // Keep construction non-blocking; `init_desktop_shell_once` and Settings opening/focusing
        // asynchronously query the live OS state off the UI thread.
        let launch_at_login = false;
        let initial_autostart_notice = None;

        let hk_input_edit = TextEdit::new(&config.hotkeys.translate_input);
        let hk_selection_edit = TextEdit::new(&config.hotkeys.translate_selection);
        let hk_ocr_edit = TextEdit::new(&config.hotkeys.ocr_translate);
        let hk_ocr_silent_edit = TextEdit::new(&config.hotkeys.ocr_silent_copy);
        let disable_hotkeys_in_fullscreen = config.hotkeys.disable_in_fullscreen;

        let (mini_logical_width, mini_expanded_height_logical) =
            config
                .ui
                .mini_window
                .map_or(windows::MINI_DEFAULT_SIZE, |saved| {
                    let scale = if saved.scale.is_finite() && saved.scale > 0.0 {
                        saved.scale
                    } else {
                        1.0
                    };
                    #[allow(clippy::cast_possible_truncation)]
                    let w = ((f64::from(saved.width) / scale) as f32).max(windows::MINI_MIN_SIZE.0);
                    #[allow(clippy::cast_possible_truncation)]
                    let h =
                        ((f64::from(saved.height) / scale) as f32).max(windows::MINI_MIN_SIZE.1);
                    (w, h)
                });

        let mut st = Self {
            screen: ActiveScreen::TranslatorMini,
            settings_tab: SettingsTab::General,
            theme_mode,
            mini_pinned: default_window_pinned,
            ocr_pinned: false,
            is_demo_scene: false,

            app_handle: None,
            mini_window: None,
            ocr_window: None,
            settings_window: None,
            capture_window: None,
            capture_lifecycle: CaptureLifecycle::Idle,
            capture_generation: 0,
            mini_focused: true,
            shell_lifecycle: ShellLifecycle::Uninitialized,
            tray: None,
            tray_host_shown: None,
            registered_hotkeys: RegisteredHotkeys::default(),
            shortcut_errors: Vec::new(),
            selection_capture_in_flight: false,
            has_global_recovery_entry: false,
            updater: None,
            update_status: UpdateUiStatus::Idle,
            updater_ticket: None,
            updater_opening_external: false,
            updater_feedback_error: None,

            source_lang,
            target_lang,
            source_input: TextEdit::new(""),
            last_submitted_text: String::new(),
            last_observed_source_text: String::new(),
            auto_translate_due_at: None,
            mini_result_expanded: false,
            mini_window_expanded: false,
            mini_logical_width,
            mini_expanded_height_logical,
            mini_resize_ignore_until: None,
            mini_height_animation_pending: false,
            mini_submit_seq: 0,
            mini_dropdown: None,
            mini_prompt_dropdown_provider_id: None,
            providers,
            active_provider_id,
            translation_phase: TranslationPhase::Idle,
            sources_popover_open: false,
            sources_search: TextEdit::new(""),
            copied_feedback: false,
            copied_clear_at: None,

            ocr_lang_idx,
            ocr_lang_dirty: false,
            ocr_mode,
            ocr_render_markdown,
            math_client: rune_kit::math::Client::default(),
            ocr_translation_provider_id: None,
            ocr_dropdown: None,
            ocr_prompt_dropdown_engine_id: None,
            ocr_submit_seq: 0,
            ocr_engines,
            active_ocr_engine_idx,
            ocr_popover_open: false,
            ocr_search: TextEdit::new(""),
            ocr_session: OcrSession::default(),
            ocr_copied_feedback: false,
            ocr_copied_clear_at: None,
            ocr_result_edit: TextEdit::new(""),
            ocr_result_edit_target: None,
            ocr_result_edit_synced_text: String::new(),

            settings_dropdown: None,
            queued_prompt_changes: Vec::new(),
            in_flight_prompt_tx: None,
            deferred_prompt_refreshes: Vec::new(),
            mini_prompt_notice_source: None,
            ocr_prompt_notice_source: None,
            settings_prompt_notice_source: None,
            next_retry_seq: 0,
            config_save_state: ConfigSaveState::Idle,
            saved_clear_at: None,
            general_source_lang,
            general_target_lang,
            launch_at_login,
            launch_at_login_supported,
            autostart_in_flight: false,
            autostart_pending_refresh: false,
            autostart_notice_text: initial_autostart_notice.clone(),
            auto_copy_result,
            auto_hide_on_blur,
            proxy_mode_idx,
            proxy_url_edit: TextEdit::new(proxy_url_str),
            draft_translators,
            draft_ocr_engines,
            draft_translation_prompts,
            draft_ocr_prompts,
            draft_revision: 0,
            saving_draft_revision: 0,
            editing_translator_id: None,
            editing_ocr_engine_id: None,
            editing_translation_prompt_id: None,
            editing_ocr_prompt_id: None,
            scratch_edit: TextEdit::new(""),
            ocr_auto_translate,
            ocr_merge_lines,
            hk_input_edit,
            hk_selection_edit,
            hk_ocr_edit,
            hk_ocr_silent_edit,
            disable_hotkeys_in_fullscreen,
            appearance_theme_idx,
            default_window_pinned,
            font_size_idx,
            mini_width_idx,
            window_opacity_idx,
            log_level_idx,
            cache_enabled,
            cache_ttl_idx,
            cache_ttl_dirty: false,
            cache_stats: None,
            cache_stats_error: None,
            cache_clearing: false,
            last_cache_event_seq: 0,
            webdav_enabled,
            webdav_server_url_edit,
            webdav_username_edit,
            webdav_password_edit,
            webdav_remote_path_edit,
            webdav_auto_upload,
            webdav_auto_pull,
            webdav_busy: false,
            webdav_busy_kind: None,
            webdav_status_text: None,
            webdav_status_is_error: false,
            next_webdav_request_id: 1,
            active_webdav_request: None,
            pending_auto_upload_config: None,
            last_synced_state: None,
            last_observed_webdav_fingerprint,
            last_observed_webdav_auto_upload: webdav_auto_upload,
            next_config_tx_id: 1,
            quick_pref_disk_dirty: false,
            webdav_conflicted_targets: Vec::new(),
            ui_font_dirty: false,
            ui_width_dirty: false,
            ui_opacity_dirty: false,

            saved_mini_placement: config.ui.mini_window,
            saved_ocr_placement: config.ui.ocr_window,
            saved_settings_placement: config.ui.settings_window,
            placement_save_due_at: None,

            last_observed_candidate: config.clone(),
            last_failed_candidate: None,
            config_rollback_failed: false,
            auto_save_due_at: None,
            auto_save_pending_after_apply: false,
            config,
            pending_config_op: None,
            config_path,
            config_load_error,
            platform,
            backend: None,
            active_request_id: None,
            global_notice,
            mini_notice: None,
            ocr_notice: None,
            settings_notice: initial_autostart_notice,
            paddle_models_status: PaddleOcrModelsSnapshot::default(),
            paddle_status_seq: 0,
            next_paddle_op_id: 1,
            paddle_download_active: None,
            paddle_download_error: None,
            clock_now: 0.0,
        };
        st.last_observed_candidate = st.build_candidate_config();
        st
    }

    /// Populates Stitch design-system fixture data strictly for headless visual `--scene` snapshots.
    pub fn load_stitch_demo_fixture(&mut self) {
        self.is_demo_scene = true;
        self.launch_at_login = false;
        self.launch_at_login_supported = true;
        self.autostart_notice_text = None;
        self.global_notice = None;
        self.mini_notice = None;
        self.ocr_notice = None;
        self.settings_notice = None;
        self.config_load_error = None;
        self.source_lang = Language::Auto;
        self.target_lang = Language::ZhCn;
        let sample = "Design systems work best when every surface, border, and typographic step serves clarity rather than decoration.";
        self.source_input = TextEdit::new(sample);
        self.last_submitted_text = sample.into();
        self.last_observed_source_text = sample.into();
        self.auto_translate_due_at = None;
        self.mini_result_expanded = true;
        self.mini_window_expanded = true;
        self.providers = demo_provider_items();
        self.active_provider_id = Some("deepl".into());
        self.translation_phase = TranslationPhase::Completed;
        self.ocr_engines = demo_ocr_engines();
        self.active_ocr_engine_idx = 0;
        self.ocr_translation_provider_id = Some("deepl".into());
        self.ocr_session = OcrSession {
            image_size: Some((842, 236)),
            ..OcrSession::default()
        };
        self.sync_ocr_result_edit_from_active();
    }

    pub const fn is_dark(&self, system_dark: bool) -> bool {
        match self.theme_mode {
            ThemeMode::System => system_dark,
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
        }
    }

    pub const fn mini_body_font_size(&self) -> f32 {
        match self.font_size_idx {
            0 => 14.0,
            1 => 16.0,
            _ => 18.0,
        }
    }

    pub const fn mini_max_width(&self) -> f32 {
        match self.mini_width_idx {
            0 => 540.0,
            2 => 680.0,
            _ => 600.0,
        }
    }

    pub const fn window_opacity_alpha(&self) -> f32 {
        match self.window_opacity_idx {
            0 => 0.70,
            2 => 0.95,
            _ => 0.84,
        }
    }

    pub fn toggle_mini_pinned(&mut self) {
        self.mini_pinned = !self.mini_pinned;
        if let Some(w) = &self.mini_window {
            w.set_always_on_top(self.mini_pinned);
        }
    }

    pub fn toggle_ocr_pinned(&mut self) {
        self.ocr_pinned = !self.ocr_pinned;
        if let Some(w) = &self.ocr_window {
            w.set_always_on_top(self.ocr_pinned);
        }
    }

    pub fn sync_color_scheme(&self) {
        if let Some(app) = &self.app_handle {
            let scheme = match self.theme_mode {
                ThemeMode::System => ColorScheme::System,
                ThemeMode::Light => ColorScheme::Light,
                ThemeMode::Dark => ColorScheme::Dark,
            };
            app.set_color_scheme(scheme);
        }
    }

    pub fn recompute_global_recovery_entry(&mut self) {
        let was_recoverable = self.has_global_recovery_entry;
        // On Linux SNI, tray host attachment is async so require confirmed `Some(true)`;
        // on macOS/Windows, `Tray::host_shown()` is immediately known or active when tray exists.
        let tray_reachable = if cfg!(target_os = "linux") {
            self.tray.is_some() && self.tray_host_shown == Some(true)
        } else {
            self.tray.is_some() && self.tray_host_shown != Some(false)
        };
        let hotkey_reachable = self.registered_hotkeys.can_recover_mini();
        self.has_global_recovery_entry = tray_reachable || hotkey_reachable;

        // Invariant: if the last recovery entry disappears while Mini is hidden (and not shutting down),
        // immediately restore Mini so the user is never stranded with an unreachable background process.
        if was_recoverable
            && !self.has_global_recovery_entry
            && self.shell_lifecycle != ShellLifecycle::ShuttingDown
            && let Some(app) = &self.app_handle
            && !app.is_visible()
        {
            app.open();
        }
    }

    pub fn init_desktop_shell_once(&mut self) {
        if self.shell_lifecycle != ShellLifecycle::Uninitialized || self.is_demo_scene {
            return;
        }
        let Some(app) = self.app_handle.clone() else {
            return;
        };
        self.shell_lifecycle = ShellLifecycle::Running;

        match shell::spawn_tray(app.clone()) {
            Ok(tray) => {
                self.tray_host_shown = tray.host_shown();
                self.tray = Some(tray);
            }
            Err(e) => {
                tracing::warn!("system tray unavailable: {e}");
            }
        }

        self.shortcut_errors =
            shell::sync_runtime_hotkeys(&app, &mut self.registered_hotkeys, &self.config.hotkeys);
        self.recompute_global_recovery_entry();
        self.refresh_launch_at_login();
    }

    pub fn shutdown_desktop_shell(&mut self) {
        self.shell_lifecycle = ShellLifecycle::ShuttingDown;
        if let Some(app) = &self.app_handle {
            self.registered_hotkeys.unregister_all(app);
        }
        self.tray = None;
        self.tray_host_shown = None;
        self.has_global_recovery_entry = false;
    }

    fn set_autostart_notice(&mut self, msg: String) {
        self.autostart_notice_text = Some(msg.clone());
        self.settings_notice = Some(msg);
    }

    fn clear_autostart_notice(&mut self) {
        if self.autostart_notice_text.is_some()
            && self.settings_notice == self.autostart_notice_text
        {
            self.settings_notice = None;
        }
        self.autostart_notice_text = None;
    }

    fn apply_autostart_refresh_result(&mut self, res: slex_platform::PlatformResult<bool>) {
        match res {
            Ok(enabled) => {
                self.launch_at_login = enabled;
                self.clear_autostart_notice();
            }
            Err(e) => {
                tracing::warn!("failed to refresh OS auto-start state: {e}");
                self.set_autostart_notice(format!("读取开机自启状态失败：{e}"));
            }
        }
    }

    fn apply_autostart_toggle_result(
        &mut self,
        target: bool,
        res: Result<
            slex_platform::PlatformResult<bool>,
            (slex_platform::PlatformError, Option<bool>),
        >,
    ) {
        match res {
            Ok(Ok(actual)) if actual == target => {
                self.launch_at_login = actual;
                self.clear_autostart_notice();
            }
            Ok(Ok(actual)) => {
                self.launch_at_login = actual;
                self.set_autostart_notice(
                    "开机自启状态未生效，请检查系统启动项权限或任务管理器设置".into(),
                );
            }
            Ok(Err(e)) => {
                tracing::warn!(target, "failed to verify OS auto-start after write: {e}");
                self.set_autostart_notice(format!("已写入开机自启，但状态复核失败：{e}"));
            }
            Err((e, actual)) => {
                tracing::warn!(target, "failed to update OS auto-start: {e}");
                if let Some(a) = actual {
                    self.launch_at_login = a;
                }
                self.set_autostart_notice(format!("设置开机自启失败：{e}"));
            }
        }
    }

    /// Synchronizes `launch_at_login` from live OS state (e.g. Task Manager or `LaunchAgents`).
    ///
    /// Offloads OS I/O onto a background worker thread when `app_handle` is active so the UI
    /// thread never blocks on registry locks or `launchctl`, coalescing overlapping refreshes.
    pub fn refresh_launch_at_login(&mut self) {
        if self.is_demo_scene {
            return;
        }
        self.launch_at_login_supported = self.platform.autostart.is_supported();
        if !self.launch_at_login_supported {
            self.launch_at_login = false;
            return;
        }
        let Some(app_handle) = self.app_handle.clone() else {
            let res = self.platform.autostart.is_enabled();
            self.apply_autostart_refresh_result(res);
            return;
        };
        if self.autostart_in_flight {
            self.autostart_pending_refresh = true;
            return;
        }
        self.autostart_in_flight = true;
        let autostart = std::sync::Arc::clone(&self.platform.autostart);
        let spawn_res = std::thread::Builder::new()
            .name("slex-autostart-refresh".into())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    autostart.is_enabled()
                }));
                app_handle.update(move |st, _| {
                    st.autostart_in_flight = false;
                    match res {
                        Ok(r) => st.apply_autostart_refresh_result(r),
                        Err(_) => st.set_autostart_notice("读取开机自启状态发生内部异常".into()),
                    }
                    if st.autostart_pending_refresh {
                        st.autostart_pending_refresh = false;
                        st.refresh_launch_at_login();
                    }
                });
            });
        if let Err(e) = spawn_res {
            self.autostart_in_flight = false;
            self.set_autostart_notice(format!("读取开机自启状态线程启动失败：{e}"));
        }
    }

    /// Toggles OS-native launch-at-login off the UI thread without touching `config.toml`.
    pub fn toggle_launch_at_login(&mut self) {
        if self.is_demo_scene {
            self.launch_at_login = !self.launch_at_login;
            return;
        }
        if !self.launch_at_login_supported {
            self.set_autostart_notice("当前平台暂不支持开机自启".into());
            return;
        }
        if self.autostart_in_flight {
            self.set_autostart_notice("正在同步开机自启状态，请稍候再试".into());
            return;
        }
        let target = !self.launch_at_login;
        let Some(app_handle) = self.app_handle.clone() else {
            let res = match self.platform.autostart.set_enabled(target) {
                Ok(()) => Ok(self.platform.autostart.is_enabled()),
                Err(e) => Err((e, self.platform.autostart.is_enabled().ok())),
            };
            self.apply_autostart_toggle_result(target, res);
            return;
        };
        self.autostart_in_flight = true;
        let autostart = std::sync::Arc::clone(&self.platform.autostart);
        let spawn_res = std::thread::Builder::new()
            .name("slex-autostart-toggle".into())
            .spawn(move || {
                let res =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        match autostart.set_enabled(target) {
                            Ok(()) => Ok(autostart.is_enabled()),
                            Err(e) => Err((e, autostart.is_enabled().ok())),
                        }
                    }));
                app_handle.update(move |st, _| {
                    st.autostart_in_flight = false;
                    match res {
                        Ok(r) => st.apply_autostart_toggle_result(target, r),
                        Err(_) => st.set_autostart_notice("设置开机自启发生内部异常".into()),
                    }
                    if st.autostart_pending_refresh {
                        st.autostart_pending_refresh = false;
                        st.refresh_launch_at_login();
                    }
                });
            });
        if let Err(e) = spawn_res {
            self.autostart_in_flight = false;
            self.set_autostart_notice(format!("设置开机自启线程启动失败：{e}"));
        }
    }

    pub fn init_updater(&mut self, waker: Waker) {
        if self.updater.is_some() || self.is_demo_scene {
            return;
        }
        let service = updater::start_updater(waker);
        self.update_status = UpdateUiStatus::from_snapshot(service.snapshot(), false);
        self.updater = Some(service);
    }

    pub fn check_for_updates(&mut self) {
        self.updater_feedback_error = None;
        self.updater_opening_external = false;
        if self.is_demo_scene {
            self.update_status = UpdateUiStatus::UpToDate;
            return;
        }
        if let Some(service) = self.updater.as_mut() {
            if let Some(old) = self.updater_ticket.take() {
                service.forget(old);
            }
            self.updater_ticket = Some(service.check());
            self.update_status = UpdateUiStatus::from_snapshot(service.snapshot(), false);
        }
    }

    pub fn install_update(&mut self) {
        self.updater_feedback_error = None;
        if self.is_demo_scene {
            return;
        }
        let opening_external =
            matches!(self.update_status, UpdateUiStatus::DownloadRequired { .. });
        self.updater_opening_external = opening_external;
        if let Some(service) = self.updater.as_mut() {
            if let Some(old) = self.updater_ticket.take() {
                service.forget(old);
            }
            self.updater_ticket = Some(service.install());
            self.update_status =
                UpdateUiStatus::from_snapshot(service.snapshot(), self.updater_opening_external);
        }
    }

    pub fn restart_for_installed_update(&mut self, tx: &mut Tx) {
        self.updater_feedback_error = None;
        if self.is_demo_scene {
            return;
        }
        self.flush_pending_auto_save_on_quit();
        if self.pending_config_op.is_some()
            || self.config_save_state == ConfigSaveState::Applying
            || self.config_save_state == ConfigSaveState::Failed
            || self.config_rollback_failed
        {
            self.updater_feedback_error = Some("配置尚未保存，已取消重启");
            return;
        }
        match updater::relaunch_current_app() {
            Ok(()) => tx.quit(),
            Err(err) => {
                tracing::warn!("failed to relaunch installed update: {err}");
                self.updater_feedback_error = Some("重启应用失败");
            }
        }
    }

    pub fn poll_updater(&mut self, tx: Option<&mut Tx>) -> bool {
        if self.updater.is_none() {
            return false;
        }
        let (mut dirty, pending_attempt, answer, raw_error, next_status, handoff_quit) = {
            let Some(service) = self.updater.as_mut() else {
                return false;
            };
            let dirty = service.poll();
            let pending_attempt = service.pending_quit_consent();
            let answer = self
                .updater_ticket
                .and_then(|ticket| service.take_answer(ticket));
            if answer.is_some() {
                self.updater_ticket = None;
            }
            let snapshot = service.snapshot();
            let raw_error = match &snapshot.state {
                UpdateView::Error(msg) => Some(msg.clone()),
                _ => None,
            };
            let next_status =
                UpdateUiStatus::from_snapshot(snapshot, self.updater_opening_external);
            let handoff_quit = service.take_handoff_quit();
            (
                dirty,
                pending_attempt,
                answer,
                raw_error,
                next_status,
                handoff_quit,
            )
        };

        if let Some(attempt) = pending_attempt {
            self.flush_pending_auto_save_on_quit();
            let in_flight = self.pending_config_op.is_some()
                || self.config_save_state == ConfigSaveState::Applying;
            let save_failed =
                self.config_save_state == ConfigSaveState::Failed || self.config_rollback_failed;
            if let Some(service) = self.updater.as_mut() {
                if in_flight {
                    service.defer_quit(attempt);
                } else if save_failed {
                    service.cancel_quit(attempt);
                    self.updater_feedback_error = Some("配置尚未保存，已取消重启");
                } else {
                    service.approve_quit(attempt);
                }
            }
            dirty = true;
        }

        if let Some(ans) = answer {
            dirty = true;
            match ans {
                UpdateAnswer::Installed(Ok(())) => {
                    self.updater_feedback_error = None;
                    self.updater_opening_external = false;
                }
                UpdateAnswer::Installed(Err(err)) => {
                    tracing::warn!("update install rejected/failed: {err}");
                    self.updater_feedback_error = Some(updater::classify_error_summary(&err));
                    self.updater_opening_external = false;
                }
                UpdateAnswer::Checked(UpdateView::Error(err)) => {
                    tracing::warn!("update check failed: {err}");
                    self.updater_feedback_error = Some(updater::classify_error_summary(&err));
                }
                UpdateAnswer::Checked(_) => {
                    self.updater_feedback_error = None;
                }
            }
        }

        if next_status != self.update_status {
            if let Some(err) = raw_error {
                tracing::warn!("updater entered error state: {err}");
            }
            if !matches!(
                next_status,
                UpdateUiStatus::Installing { .. } | UpdateUiStatus::OpeningDownload { .. }
            ) {
                self.updater_opening_external = false;
            }
            self.update_status = next_status;
            dirty = true;
        }

        if handoff_quit {
            dirty = true;
            if let Some(tx) = tx {
                tx.quit();
            }
        }
        dirty
    }

    pub fn shutdown_updater(&mut self) {
        if let Some(service) = self.updater.as_mut() {
            if let Some(ticket) = self.updater_ticket.take() {
                service.forget(ticket);
            }
            let _ = service.quitting();
            service.finish_quit();
        }
    }

    pub fn enabled_providers(&self) -> Vec<&ProviderItem> {
        if self.is_demo_scene {
            return self.providers.iter().collect();
        }
        self.providers.iter().filter(|p| p.enabled).collect()
    }

    pub fn active_provider(&self) -> Option<&ProviderItem> {
        if let Some(id) = &self.active_provider_id
            && let Some(p) = self.providers.iter().find(|p| p.id == *id)
        {
            return Some(p);
        }
        self.enabled_providers().into_iter().next()
    }

    pub fn active_ocr_engine(&self) -> Option<&OcrEngineItem> {
        self.ocr_engines.get(self.active_ocr_engine_idx)
    }

    /// Returns `(provider_id, provider_name)` choices available for OCR translation output.
    #[must_use]
    pub fn ocr_translation_provider_options(&self) -> Vec<(String, String)> {
        let mut options: Vec<(String, String)> = self
            .enabled_providers()
            .into_iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        if let Some(engine) = self.active_ocr_engine() {
            for tr in &engine.translations {
                if !options.iter().any(|(id, _)| id == &tr.provider_id) {
                    let name = if tr.provider_name.is_empty() {
                        tr.provider_id.clone()
                    } else {
                        tr.provider_name.clone()
                    };
                    options.push((tr.provider_id.clone(), name));
                }
            }
        }
        options
    }

    #[must_use]
    pub fn active_ocr_translation_provider_id(&self) -> Option<String> {
        let options = self.ocr_translation_provider_options();
        if options.is_empty() {
            return self
                .ocr_translation_provider_id
                .clone()
                .or_else(|| self.ocr_session.translation_provider_id.clone())
                .or_else(|| self.active_provider_id.clone());
        }
        let has = |id: &str| options.iter().any(|(opt_id, _)| opt_id == id);
        if let Some(id) = self.ocr_translation_provider_id.as_deref()
            && has(id)
        {
            return Some(id.to_string());
        }
        if let Some(id) = self.ocr_session.translation_provider_id.as_deref()
            && has(id)
        {
            return Some(id.to_string());
        }
        if let Some(id) = self.active_provider_id.as_deref()
            && has(id)
        {
            return Some(id.to_string());
        }
        options.first().map(|(id, _)| id.clone())
    }

    fn active_ocr_translation_entry<'a>(
        &self,
        engine: &'a OcrEngineItem,
    ) -> Option<&'a OcrTranslationResult> {
        let active_id = self.active_ocr_translation_provider_id()?;
        engine
            .translations
            .iter()
            .find(|tr| tr.provider_id == active_id)
    }

    pub fn select_ocr_translation_provider(&mut self, idx: usize) {
        let options = self.ocr_translation_provider_options();
        if let Some((id, _)) = options.get(idx) {
            self.select_ocr_translation_provider_by_id(id);
        } else {
            self.ocr_dropdown = None;
        }
    }

    pub fn select_ocr_translation_provider_by_id(&mut self, id: &str) {
        self.reconcile_ocr_result_edit();
        self.ocr_translation_provider_id = Some(id.to_string());
        self.ocr_session.translation_provider_id = Some(id.to_string());
        self.ocr_dropdown = None;
        if let Some(eng) = self.ocr_engines.get_mut(self.active_ocr_engine_idx)
            && !eng.translations.is_empty()
        {
            eng.translated_text = eng
                .translations
                .iter()
                .find(|tr| tr.provider_id == id)
                .map_or_else(String::new, |tr| tr.text.clone());
        }
        self.sync_ocr_result_edit_from_active();
    }

    pub fn current_ocr_display_text(&self) -> &str {
        let Some(engine) = self.active_ocr_engine() else {
            return "";
        };
        match self.ocr_mode {
            OcrOutputMode::Original => &engine.recognized_text,
            OcrOutputMode::Translated => {
                if engine.translations.is_empty() {
                    &engine.translated_text
                } else {
                    self.active_ocr_translation_entry(engine)
                        .map_or("", |tr| tr.text.as_str())
                }
            }
        }
    }

    fn current_ocr_edit_target(&self) -> Option<OcrEditTarget> {
        let engine = self.active_ocr_engine()?;
        Some(OcrEditTarget {
            engine_id: engine.id.clone(),
            mode: self.ocr_mode,
            provider_id: match self.ocr_mode {
                OcrOutputMode::Original => None,
                OcrOutputMode::Translated => self.active_ocr_translation_provider_id(),
            },
        })
    }

    fn write_ocr_result_text(&mut self, target: &OcrEditTarget, text: &str) {
        if let Some(eng) = self.ocr_engines.iter_mut().find(|e| e.id == target.engine_id) {
            match target.mode {
                OcrOutputMode::Original => eng.recognized_text = text.to_string(),
                OcrOutputMode::Translated => {
                    eng.translated_text = text.to_string();
                    if let Some(tr) = eng.translations.iter_mut().find(|t| {
                        target
                            .provider_id
                            .as_deref()
                            .is_some_and(|pid| t.provider_id == pid)
                    }) {
                        tr.text = text.to_string();
                    }
                }
            }
        }
    }

    /// Writes pending `ocr_result_edit` edits back to the bound OCR result fields.
    fn flush_ocr_result_edit(&mut self) {
        if self.ocr_result_edit.text == self.ocr_result_edit_synced_text {
            return;
        }
        let text = self.ocr_result_edit.text.clone();
        if let Some(target) = self.ocr_result_edit_target.clone() {
            self.write_ocr_result_text(&target, &text);
        }
        self.ocr_result_edit_synced_text = text;
    }

    /// Reloads `ocr_result_edit` from the active engine / mode / translation source.
    fn sync_ocr_result_edit_from_active(&mut self) {
        let target = self.current_ocr_edit_target();
        let text = self.current_ocr_display_text().to_string();
        self.ocr_result_edit = TextEdit::new(&text);
        self.ocr_result_edit_synced_text = text;
        self.ocr_result_edit_target = target;
    }

    /// Reconciles the live `ocr_result_edit` draft with the underlying OCR result state:
    /// flush pending edits, otherwise re-sync when the active target or display text changed.
    fn reconcile_ocr_result_edit(&mut self) {
        if self.ocr_result_edit.text != self.ocr_result_edit_synced_text {
            self.flush_ocr_result_edit();
            return;
        }
        let target_mismatch = self.ocr_result_edit_target != self.current_ocr_edit_target();
        let text_mismatch =
            self.current_ocr_display_text() != self.ocr_result_edit_synced_text.as_str();
        if target_mismatch || text_mismatch {
            self.sync_ocr_result_edit_from_active();
        }
    }

    fn apply_ocr_text_transform(&mut self, transform: impl FnOnce(&str) -> String) {
        if self.current_ocr_display_error().is_some()
            || self.ocr_session.ocr_recognizing
            || (self.ocr_mode == OcrOutputMode::Translated
                && self.is_active_ocr_translation_streaming())
        {
            return;
        }
        self.flush_ocr_result_edit();
        let current = self.current_ocr_display_text().to_string();
        if current.trim().is_empty() {
            return;
        }
        let transformed = transform(&current);
        if let Some(target) = self.current_ocr_edit_target() {
            self.write_ocr_result_text(&target, &transformed);
        }
        self.sync_ocr_result_edit_from_active();
    }

    pub fn apply_ocr_remove_line_breaks(&mut self) {
        self.apply_ocr_text_transform(slex_core::remove_line_breaks);
    }

    pub fn apply_ocr_remove_spaces(&mut self) {
        self.apply_ocr_text_transform(slex_core::remove_redundant_spaces);
    }

    /// Returns the error relevant to the currently visible OCR output view.
    /// OCR recognition errors apply to both Original and Translated views;
    /// translation provider errors only apply to the Translated view for that provider.
    #[must_use]
    pub fn current_ocr_display_error(&self) -> Option<&str> {
        if let Some(err) = self.ocr_session.error.as_deref() {
            return Some(err);
        }
        if self.ocr_mode == OcrOutputMode::Translated {
            return self
                .active_ocr_engine()
                .and_then(|e| self.active_ocr_translation_entry(e))
                .and_then(|tr| tr.error.as_deref());
        }
        None
    }

    #[must_use]
    pub fn is_active_ocr_translation_streaming(&self) -> bool {
        if !self.ocr_session.running {
            return false;
        }
        let Some(engine) = self.active_ocr_engine() else {
            return false;
        };
        if engine.translations.is_empty() {
            return true;
        }
        self.active_ocr_translation_entry(engine)
            .is_none_or(|tr| tr.streaming)
    }

    /// Returns `true` when the in-flight OCR translation targets the currently active engine.
    fn active_ocr_engine_is_translation_target(&self) -> bool {
        self.ocr_session.target_engine_id.as_deref()
            == self.active_ocr_engine().map(|e| e.id.as_str())
    }

    pub fn select_provider_by_id(&mut self, id: &str) {
        if self.providers.iter().any(|p| p.id == id) {
            let changed = self.active_provider_id.as_deref() != Some(id);
            self.active_provider_id = Some(id.to_string());
            self.sources_popover_open = false;
            self.mini_prompt_dropdown_provider_id = None;
            if changed {
                let id_owned = id.to_string();
                self.persist_quick_preference_update(|cfg| {
                    if cfg
                        .translators
                        .iter()
                        .any(|t| t.enabled && t.id == id_owned)
                    {
                        cfg.ui.active_translator_id = Some(id_owned);
                    }
                });
            }
        }
    }

    pub fn select_enabled_provider_index(&mut self, visible_idx: usize) {
        let id = self
            .enabled_providers()
            .get(visible_idx)
            .map(|p| p.id.clone());
        if let Some(id) = id {
            let changed = self.active_provider_id.as_deref() != Some(id.as_str());
            self.active_provider_id = Some(id.clone());
            self.sources_popover_open = false;
            if changed {
                self.persist_quick_preference_update(|cfg| {
                    if cfg.translators.iter().any(|t| t.enabled && t.id == id) {
                        cfg.ui.active_translator_id = Some(id);
                    }
                });
            }
        }
    }

    pub fn set_mini_source_lang(&mut self, lang: Language) {
        let changed = self.source_lang != lang;
        self.source_lang = lang.clone();
        if changed {
            self.persist_quick_preference_update(|cfg| {
                cfg.ui.mini_source_lang = Some(lang);
            });
        }
    }

    pub fn set_mini_target_lang(&mut self, lang: Language) {
        let changed = self.target_lang != lang;
        self.target_lang = lang.clone();
        if changed {
            self.persist_quick_preference_update(|cfg| {
                cfg.ui.mini_target_lang = Some(lang);
            });
        }
    }

    pub fn set_ocr_output_mode(&mut self, mode: OcrOutputMode) {
        self.reconcile_ocr_result_edit();
        let changed = self.ocr_mode != mode;
        self.ocr_mode = mode;
        if changed {
            let view = match mode {
                OcrOutputMode::Original => OcrOutputView::Original,
                OcrOutputMode::Translated => OcrOutputView::Translated,
            };
            self.persist_quick_preference_update(|cfg| {
                cfg.ocr.output_view = view;
            });
        }
        self.sync_ocr_result_edit_from_active();
    }

    pub fn toggle_ocr_render_markdown(&mut self) {
        self.reconcile_ocr_result_edit();
        self.ocr_render_markdown = !self.ocr_render_markdown;
        let enabled = self.ocr_render_markdown;
        self.persist_quick_preference_update(|cfg| {
            cfg.ocr.render_markdown = enabled;
        });
    }

    pub fn select_ocr_engine(&mut self, idx: usize) {
        if idx >= self.ocr_engines.len() {
            return;
        }
        self.reconcile_ocr_result_edit();
        let changed = self.active_ocr_engine_idx != idx;
        self.active_ocr_engine_idx = idx;
        self.ocr_popover_open = false;
        self.ocr_prompt_dropdown_engine_id = None;
        self.sync_ocr_result_edit_from_active();

        if self.is_demo_scene || !changed {
            return;
        }

        if let Some(engine_id) = self.ocr_engines.get(idx).map(|e| e.id.clone()) {
            self.persist_quick_preference_update(|cfg| {
                if cfg
                    .ocr
                    .engines
                    .iter()
                    .any(|e| e.enabled && e.id == engine_id)
                {
                    cfg.ocr.default_engine_id = Some(engine_id);
                }
            });
        }

        // On-demand execution + per-engine result cache for the current screenshot:
        // if an image is loaded and the newly selected engine has not yet recognized it
        // with the effective language hint (UI override or engine default), run OCR on demand.
        let current_image_seq = self.ocr_session.image_seq;
        let effective_lang_hint = self.ocr_engines.get(idx).and_then(|e| {
            self.current_ocr_language_hint()
                .or_else(|| e.default_language_hint.clone())
        });
        let already_cached = self.ocr_engines.get(idx).is_some_and(|e| {
            e.recognized_for_image_seq == Some(current_image_seq)
                && e.recognized_lang_hint == effective_lang_hint
        });

        if already_cached {
            if self.ocr_session.running {
                self.cancel_pending_ocr();
                let _ = self.send_backend_cmd_to(BackendCommand::CancelOcr, NoticeTarget::Ocr);
            }
            self.ocr_session.error = self.ocr_engines.get(idx).and_then(|e| e.error.clone());
            return;
        }

        if let Some(img) = self.ocr_session.last_image.clone() {
            let mode = if self.ocr_auto_translate {
                OcrMode::TranslateAndShow
            } else {
                OcrMode::SilentCopyToClipboard
            };
            self.rerun_ocr_for_active_engine(img, mode, false);
        }
    }

    pub fn source_lang_display(&self) -> String {
        if self.source_lang == Language::Auto {
            let trimmed = self.source_input.text.trim();
            if trimmed.is_empty() {
                return "自动检测".into();
            }
            let detected = Language::detect_heuristic(trimmed);
            return format!("自动 · {}", language_label(&detected));
        }
        language_label(&self.source_lang).to_string()
    }

    pub fn target_lang_display(&self) -> String {
        if self.target_lang == Language::Auto {
            let trimmed = self.source_input.text.trim();
            if self.source_lang == Language::Auto && trimmed.is_empty() {
                return "自动切换".into();
            }
            let (_, resolved_target) = Language::resolve_pair(
                &self.source_lang,
                &self.target_lang,
                &self.config.language.primary_target,
                &self.config.language.secondary_target,
                trimmed,
            );
            return format!("自动 · {}", language_label(&resolved_target));
        }
        target_language_label(&self.target_lang).to_string()
    }

    pub fn swap_languages(&mut self) {
        let trimmed = self.source_input.text.trim();
        let effective_source = if self.source_lang == Language::Auto {
            if trimmed.is_empty() {
                if self.target_lang == Language::Auto
                    || self.target_lang == self.config.language.primary_target
                {
                    self.config.language.secondary_target.clone()
                } else {
                    self.config.language.primary_target.clone()
                }
            } else {
                Language::detect_heuristic(trimmed)
            }
        } else {
            self.source_lang.clone()
        };

        let effective_target = if self.target_lang == Language::Auto {
            let (_, resolved_target) = Language::resolve_pair(
                &effective_source,
                &Language::Auto,
                &self.config.language.primary_target,
                &self.config.language.secondary_target,
                trimmed,
            );
            resolved_target
        } else {
            self.target_lang.clone()
        };

        let new_source = effective_target;
        let new_target = if effective_source == new_source {
            if new_source == Language::ZhCn {
                Language::En
            } else {
                Language::ZhCn
            }
        } else {
            effective_source
        };

        self.source_lang = new_source.clone();
        self.target_lang = new_target.clone();
        self.persist_quick_preference_update(|cfg| {
            cfg.ui.mini_source_lang = Some(new_source);
            cfg.ui.mini_target_lang = Some(new_target);
        });

        // Only promote a genuinely completed, non-error translation into source_input.
        let active_translation = self
            .active_provider()
            .filter(|p| {
                p.completed && !p.streaming && p.error.is_none() && !p.translation.trim().is_empty()
            })
            .map(|p| p.translation.clone());

        self.invalidate_translations();
        if let Some(translated) = active_translation {
            self.source_input = TextEdit::new(translated);
        }
        self.auto_translate_due_at = None;
        self.last_observed_source_text = self.source_input.text.trim().to_string();
        if self.last_observed_source_text.is_empty() {
            self.mini_result_expanded = false;
            self.sources_popover_open = false;
            self.sync_mini_window_height_if_changed(false, None);
        } else {
            self.trigger_translate();
        }
    }

    pub fn mini_banner_notice(&self) -> Option<&str> {
        self.mini_notice
            .as_deref()
            .or(self.global_notice.as_deref())
    }

    pub fn dismiss_mini_notice(&mut self) {
        if self.mini_notice.is_some() {
            self.mini_notice = None;
        } else {
            self.global_notice = None;
        }
    }

    pub fn ocr_banner_notice(&self) -> Option<&str> {
        self.ocr_notice.as_deref().or(self.global_notice.as_deref())
    }

    pub fn dismiss_ocr_notice(&mut self) {
        if self.ocr_notice.is_some() {
            self.ocr_notice = None;
        } else {
            self.global_notice = None;
        }
    }

    pub fn settings_banner_notice(&self) -> Option<&str> {
        self.settings_notice
            .as_deref()
            .or(self.global_notice.as_deref())
    }

    pub fn dismiss_settings_notice(&mut self) {
        if self.settings_notice.is_some() {
            self.settings_notice = None;
        } else {
            self.global_notice = None;
        }
    }

    pub fn cancel_pending_ocr(&mut self) {
        let was_running = self.ocr_session.running;
        self.ocr_submit_seq = self.ocr_submit_seq.wrapping_add(1);
        self.ocr_session.running = false;
        self.ocr_session.ocr_recognizing = false;
        self.ocr_session.request_id = None;
        self.ocr_session.translation_provider_id = None;
        if was_running
            && let Some(target_id) = self.ocr_session.target_engine_id.as_deref()
            && let Some(eng) = self.ocr_engines.iter_mut().find(|e| e.id == target_id)
        {
            eng.translated_text.clear();
            eng.translations.clear();
        }
        self.sync_ocr_result_edit_from_active();
    }

    pub fn cancel_pending_mini_translation(&mut self) {
        self.mini_submit_seq = self.mini_submit_seq.wrapping_add(1);
        self.active_request_id = None;
        if matches!(
            self.translation_phase,
            TranslationPhase::Submitting | TranslationPhase::Streaming
        ) {
            self.translation_phase = TranslationPhase::Cancelled;
        }
        for p in &mut self.providers {
            p.streaming = false;
            if !p.completed {
                p.translation.clear();
            }
        }
    }

    pub fn invalidate_translations(&mut self) {
        self.active_request_id = None;
        self.translation_phase = TranslationPhase::Idle;
        for p in &mut self.providers {
            p.translation.clear();
            p.streaming = false;
            p.completed = false;
            p.error = None;
            p.latency_ms = None;
            p.from_cache = false;
        }
    }

    pub fn should_show_mini_lower_panel(&self) -> bool {
        if self.is_demo_scene {
            return true;
        }
        if self.source_input.text.trim().is_empty() {
            return false;
        }
        self.mini_result_expanded
            || !matches!(
                self.translation_phase,
                TranslationPhase::Idle | TranslationPhase::Cancelled
            )
            || self
                .providers
                .iter()
                .any(|p| p.streaming || !p.translation.is_empty() || p.error.is_some())
    }

    pub fn sync_mini_window_height(&mut self, instant: bool) {
        if self.is_demo_scene {
            return;
        }
        let expanded = self.should_show_mini_lower_panel();
        self.mini_window_expanded = expanded;
        let Some(w) = &self.mini_window else {
            return;
        };
        let width = w
            .outer_size()
            .map(|(ow, _)| ow)
            .filter(|ow| ow.is_finite() && *ow >= windows::MINI_MIN_SIZE.0)
            .unwrap_or(self.mini_logical_width)
            .max(windows::MINI_MIN_SIZE.0);
        let (min_size, target_height) = if expanded {
            (
                windows::MINI_MIN_SIZE,
                self.mini_expanded_height_logical
                    .max(windows::MINI_MIN_SIZE.1),
            )
        } else {
            (windows::MINI_COMPACT_MIN_SIZE, windows::MINI_COMPACT_HEIGHT)
        };
        self.mini_resize_ignore_until =
            Some(Instant::now() + Duration::from_secs_f64(MINI_RESIZE_IGNORE_SECS));
        w.set_size_limits(Some(min_size), None);
        if instant {
            w.resize_instant((width, target_height));
        } else {
            w.resize((width, target_height));
        }
    }

    fn sync_mini_window_height_if_changed(&mut self, instant: bool, tx: Option<&mut Tx>) -> bool {
        if self.is_demo_scene {
            return false;
        }
        let expanded = self.should_show_mini_lower_panel();
        if expanded == self.mini_window_expanded {
            return false;
        }
        self.sync_mini_window_height(instant);
        if !instant {
            if let Some(tx) = tx {
                tx.animated();
                self.mini_height_animation_pending = false;
            } else {
                self.mini_height_animation_pending = true;
            }
        }
        true
    }

    pub fn clear_source(&mut self) {
        self.mini_submit_seq = self.mini_submit_seq.wrapping_add(1);
        self.source_input = TextEdit::new("");
        self.last_submitted_text.clear();
        self.last_observed_source_text.clear();
        self.auto_translate_due_at = None;
        self.mini_result_expanded = false;
        self.sources_popover_open = false;
        self.mini_prompt_dropdown_provider_id = None;
        self.invalidate_translations();
        self.translation_phase = TranslationPhase::Cancelled;
        self.sync_mini_window_height_if_changed(false, None);
        let _ = self.send_backend_cmd_to(BackendCommand::CancelTranslation, NoticeTarget::Mini);
    }

    pub fn recompute_translation_phase(&mut self) {
        if self.providers.iter().any(|p| p.streaming) {
            self.translation_phase = TranslationPhase::Streaming;
            return;
        }
        let any_ok = self.providers.iter().any(|p| p.enabled && p.completed);
        let any_err = self
            .providers
            .iter()
            .any(|p| p.enabled && p.error.is_some());
        self.translation_phase = match (any_ok, any_err) {
            (true, _) => TranslationPhase::Completed,
            (false, true) => TranslationPhase::Failed,
            (false, false) => TranslationPhase::Idle,
        };
    }

    pub fn retry_active_provider(&mut self) {
        let Some(provider_id) = self.active_provider_id.clone() else {
            return;
        };
        let Some(request_id) = self.active_request_id else {
            self.mini_notice = Some("当前翻译会话已结束，请按 Enter 重新翻译".into());
            return;
        };
        let retry_seq = {
            self.next_retry_seq = self.next_retry_seq.wrapping_add(1).max(1);
            self.next_retry_seq
        };
        let Some(p) = self
            .providers
            .iter_mut()
            .find(|p| p.id == provider_id && p.enabled)
        else {
            return;
        };
        let next_min = AttemptId(
            p.min_expected_attempt_id
                .into_iter()
                .chain(p.active_attempt_id)
                .map(|a| a.0)
                .max()
                .unwrap_or(1)
                .saturating_add(1),
        );
        p.error = None;
        p.translation.clear();
        p.completed = false;
        p.latency_ms = None;
        p.from_cache = false;
        p.streaming = true;
        p.min_expected_attempt_id = Some(next_min);
        p.pending_retry_seq = Some(retry_seq);
        self.translation_phase = TranslationPhase::Streaming;
        self.mini_notice = None;
        if !self.send_backend_cmd_to(
            BackendCommand::RetryProvider {
                request_id,
                provider_id: provider_id.clone(),
                bypass_cache: true,
                retry_seq,
            },
            NoticeTarget::Mini,
        ) {
            if let Some(p) = self.providers.iter_mut().find(|p| p.id == provider_id) {
                p.streaming = false;
                p.min_expected_attempt_id = None;
                p.pending_retry_seq = None;
                p.error.clone_from(&self.mini_notice);
            }
            self.recompute_translation_phase();
        }
    }

    pub fn trigger_copy_mini(&mut self) {
        let Some(text) = self.copyable_mini_text() else {
            self.copied_feedback = false;
            self.mini_notice = Some("当前没有可复制的译文".into());
            return;
        };
        match self.platform.clipboard.write_text(&text) {
            Ok(()) => {
                self.copied_feedback = true;
                self.copied_clear_at = Some(self.clock_now + 1.4);
                self.mini_notice = None;
            }
            Err(e) => {
                self.copied_feedback = false;
                self.copied_clear_at = None;
                self.mini_notice = Some(format!("复制到剪贴板失败：{e}"));
            }
        }
    }

    pub fn copyable_mini_text(&self) -> Option<String> {
        let p = self.active_provider()?;
        if !p.completed || p.error.is_some() || p.streaming {
            return None;
        }
        let trimmed = p.translation.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(p.translation.clone())
    }

    pub fn has_active_ocr_recognized_text(&self) -> bool {
        self.active_ocr_engine()
            .is_some_and(|e| !e.recognized_text.trim().is_empty())
    }

    pub fn is_pure_code_ocr_result(&self) -> bool {
        !self.ocr_session.detected_codes.is_empty()
            && !self.has_active_ocr_recognized_text()
            && !self.ocr_session.running
            && self.current_ocr_display_error().is_none()
    }

    fn write_ocr_clipboard_text(&self, text: &str) -> Result<(), String> {
        if text.contains('\0') {
            return Err("内容包含空字符 (NUL)，无法完整写入剪贴板".into());
        }
        self.platform
            .clipboard
            .write_text(text)
            .map_err(|e| e.to_string())
    }

    pub fn trigger_copy_ocr(&mut self) {
        self.reconcile_ocr_result_edit();
        if self.current_ocr_display_error().is_some()
            || (self.ocr_session.running && self.ocr_mode == OcrOutputMode::Translated)
        {
            self.ocr_copied_feedback = false;
            self.ocr_notice = Some("当前没有可复制的 OCR 结果".into());
            return;
        }
        let text = {
            let display = self.current_ocr_display_text();
            if display.trim().is_empty() {
                if self.is_pure_code_ocr_result() {
                    if let Some(sel) = self.ocr_session.selected_code_idx
                        && let Some(code) = self.ocr_session.detected_codes.get(sel)
                    {
                        code.content.clone()
                    } else {
                        self.ocr_session
                            .detected_codes
                            .iter()
                            .map(|c| c.content.as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                } else {
                    String::new()
                }
            } else {
                display.to_string()
            }
        };
        if text.trim().is_empty() {
            self.ocr_copied_feedback = false;
            self.ocr_notice = Some("当前没有可复制的 OCR 结果".into());
            return;
        }
        match self.write_ocr_clipboard_text(&text) {
            Ok(()) => {
                self.ocr_copied_feedback = true;
                self.ocr_copied_clear_at = Some(self.clock_now + 1.4);
                self.ocr_notice = None;
            }
            Err(e) => {
                self.ocr_copied_feedback = false;
                self.ocr_copied_clear_at = None;
                self.ocr_notice = Some(format!("复制到剪贴板失败：{e}"));
            }
        }
    }

    pub fn set_hovered_code(&mut self, idx: usize, hovered: bool) {
        if hovered {
            if idx < self.ocr_session.detected_codes.len() {
                self.ocr_session.hovered_code_idx = Some(idx);
            }
        } else if self.ocr_session.hovered_code_idx == Some(idx) {
            self.ocr_session.hovered_code_idx = None;
        }
    }

    pub fn select_and_copy_code(&mut self, idx: usize) {
        if idx >= self.ocr_session.detected_codes.len() {
            return;
        }
        if idx >= 2 {
            self.ocr_session.codes_expanded = true;
        }
        self.ocr_session.selected_code_idx = Some(idx);
        self.copy_detected_code(idx);
    }

    pub fn copy_detected_code(&mut self, idx: usize) {
        let Some(content) = self
            .ocr_session
            .detected_codes
            .get(idx)
            .map(|c| c.content.clone())
        else {
            return;
        };
        self.copy_detected_code_action(idx, CodeCopyAction::Payload, &content);
    }

    pub fn copy_detected_code_action(&mut self, idx: usize, action: CodeCopyAction, content: &str) {
        if idx >= self.ocr_session.detected_codes.len() || content.is_empty() {
            return;
        }
        self.ocr_session.selected_code_idx = Some(idx);
        match self.write_ocr_clipboard_text(content) {
            Ok(()) => {
                self.ocr_session.code_copied_action = Some((idx, action));
                self.ocr_session.code_copied_clear_at = Some(self.clock_now + 1.4);
                self.ocr_notice = None;
            }
            Err(e) => {
                self.ocr_session.code_copied_action = None;
                self.ocr_session.code_copied_clear_at = None;
                self.ocr_notice = Some(format!("复制到剪贴板失败：{e}"));
            }
        }
    }

    pub fn open_detected_code_url(&mut self, idx: usize) {
        let Some(url) = self
            .ocr_session
            .detected_codes
            .get(idx)
            .and_then(DetectedCode::url)
        else {
            return;
        };
        self.ocr_session.selected_code_idx = Some(idx);
        if let Err(e) = open_external_url(&url) {
            self.ocr_notice = Some(format!("打开链接失败：{e}"));
        } else {
            self.ocr_notice = None;
        }
    }

    pub const fn toggle_codes_expanded(&mut self) {
        self.ocr_session.codes_expanded = !self.ocr_session.codes_expanded;
    }

    #[must_use]
    pub const fn active_region_capture(&self) -> Option<&RegionCaptureState> {
        match &self.capture_lifecycle {
            CaptureLifecycle::Selecting(cap) => Some(cap),
            CaptureLifecycle::Idle | CaptureLifecycle::Capturing { .. } => None,
        }
    }

    #[must_use]
    pub const fn active_region_capture_mut(&mut self) -> Option<&mut RegionCaptureState> {
        match &mut self.capture_lifecycle {
            CaptureLifecycle::Selecting(cap) => Some(cap),
            CaptureLifecycle::Idle | CaptureLifecycle::Capturing { .. } => None,
        }
    }

    pub fn restore_windows_after_capture(
        &mut self,
        snapshot: CaptureWindowSnapshot,
        force_show_ocr: bool,
        tx: &mut Tx,
    ) {
        if snapshot.mini_was_visible
            && let Some(app) = &self.app_handle
        {
            app.show();
        }
        if force_show_ocr {
            windows::open_ocr_window(self, tx);
        } else if snapshot.ocr_was_open
            && let Some(w) = &self.ocr_window
            && !w.is_closed()
        {
            w.show();
        }
    }

    pub fn start_region_capture(&mut self, mode: OcrMode, tx: &mut Tx) {
        match &self.capture_lifecycle {
            CaptureLifecycle::Capturing { .. } => {
                // Already capturing in the background; ignore re-entrant hotkey/button trigger.
                return;
            }
            CaptureLifecycle::Selecting(_) => {
                // Overlay is already active; focus it instead of overwriting the active session.
                if let Some(w) = &self.capture_window
                    && !w.is_closed()
                {
                    w.open();
                    tx.focus_window(windows::WINDOW_KEY_CAPTURE);
                }
                return;
            }
            CaptureLifecycle::Idle => {}
        }

        self.capture_generation = self.capture_generation.wrapping_add(1);
        let generation = self.capture_generation;

        let snapshot = CaptureWindowSnapshot {
            mini_was_visible: self.app_handle.as_ref().is_some_and(AppHandle::is_visible),
            ocr_was_open: self.ocr_window.as_ref().is_some_and(|w| !w.is_closed()),
        };

        if snapshot.mini_was_visible
            && let Some(app) = &self.app_handle
        {
            app.hide();
        }
        if snapshot.ocr_was_open
            && let Some(w) = &self.ocr_window
            && !w.is_closed()
        {
            w.hide_now();
        }

        self.capture_lifecycle = CaptureLifecycle::Capturing {
            generation,
            mode,
            snapshot,
        };

        let capture = std::sync::Arc::clone(&self.platform.capture);
        if let Some(app_handle) = self.app_handle.clone() {
            let need_compositor_settle = snapshot.mini_was_visible || snapshot.ocr_was_open;
            let spawn_res = std::thread::Builder::new()
                .name("slex-screen-capture".into())
                .spawn(move || {
                    if need_compositor_settle {
                        // Give DWM / window compositor a brief frame to hide Mini/OCR before capture.
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        capture.capture_primary_screen()
                    }))
                    .map_or_else(
                        |_| Err("屏幕采集线程发生异常".to_string()),
                        |r| r.map_err(|e| e.to_string()),
                    );
                    app_handle.update(move |s, tx| {
                        s.finish_async_screen_capture(generation, result, tx);
                    });
                });
            if let Err(e) = spawn_res {
                self.finish_async_screen_capture(
                    generation,
                    Err(format!("无法启动截图采集线程：{e}")),
                    tx,
                );
            }
        } else {
            // Headless / test environment without a live AppHandle runs synchronously.
            let result = capture.capture_primary_screen().map_err(|e| e.to_string());
            self.finish_async_screen_capture(generation, result, tx);
        }
    }

    pub fn finish_async_screen_capture(
        &mut self,
        generation: u64,
        result: Result<ScreenFrame, String>,
        tx: &mut Tx,
    ) {
        let CaptureLifecycle::Capturing {
            generation: active_gen,
            mode,
            snapshot,
        } = self.capture_lifecycle
        else {
            return;
        };
        if active_gen != generation {
            return;
        }

        match result {
            Ok(frame) => {
                let w = frame.image.width();
                let h = frame.image.height();
                let pixels = Pixels::from_rgba(w, h, frame.image.rgba().to_vec());
                let scale = if frame.scale_factor.is_finite() && frame.scale_factor > 0.0 {
                    frame.scale_factor
                } else {
                    1.0
                };
                #[allow(clippy::cast_precision_loss)]
                let logical_size = ((w as f32) / scale, (h as f32) / scale);
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let logical_origin = (
                    ((frame.origin_x as f32) / scale).round() as i32,
                    ((frame.origin_y as f32) / scale).round() as i32,
                );
                self.capture_lifecycle = CaptureLifecycle::Selecting(RegionCaptureState {
                    generation,
                    frame_image: frame.image,
                    frame_pixels: pixels,
                    mode,
                    snapshot,
                    drag_start: None,
                    drag_current: None,
                    surface_size: logical_size,
                    scale_factor: scale,
                });
                windows::open_capture_window(self, logical_origin, logical_size, tx);
            }
            Err(e) => {
                self.capture_lifecycle = CaptureLifecycle::Idle;
                self.restore_windows_after_capture(snapshot, false, tx);
                let msg = format!("屏幕截图不可用：{e}");
                self.ocr_session.error = Some(msg.clone());
                self.ocr_notice = Some(msg);
            }
        }
    }

    pub fn finish_region_capture_crop(&mut self, rect: Rect, tx: &mut Tx) {
        let prev = std::mem::replace(&mut self.capture_lifecycle, CaptureLifecycle::Idle);
        let CaptureLifecycle::Selecting(cap) = prev else {
            tx.close_window();
            return;
        };
        if cap.generation != self.capture_generation {
            tx.close_window();
            return;
        }
        if let Some(w) = self.capture_window.take()
            && !w.is_closed()
        {
            w.close();
        }
        tx.close_window();
        let show_ocr = cap.mode == OcrMode::TranslateAndShow;
        match cap.frame_image.crop(rect) {
            Ok(cropped) => {
                self.restore_windows_after_capture(cap.snapshot, show_ocr, tx);
                self.run_ocr_with_image_and_scale(cropped, cap.mode, cap.scale_factor, None);
            }
            Err(e) => {
                self.restore_windows_after_capture(cap.snapshot, show_ocr, tx);
                let msg = format!("裁剪截图区域失败：{e}");
                self.ocr_session.error = Some(msg.clone());
                self.ocr_notice = Some(msg);
            }
        }
    }

    pub fn cancel_region_capture(&mut self, tx: &mut Tx) {
        let prev = std::mem::replace(&mut self.capture_lifecycle, CaptureLifecycle::Idle);
        if let Some(w) = self.capture_window.take()
            && !w.is_closed()
        {
            w.close();
        }
        tx.close_window();
        match prev {
            CaptureLifecycle::Selecting(cap) => {
                self.restore_windows_after_capture(cap.snapshot, false, tx);
            }
            CaptureLifecycle::Capturing { snapshot, .. } => {
                self.restore_windows_after_capture(snapshot, false, tx);
            }
            CaptureLifecycle::Idle => {}
        }
    }

    /// Called when the native capture overlay window closes externally (e.g. OS close / Alt+F4).
    /// Idempotent: if `finish_region_capture_crop` or `cancel_region_capture` already transitioned
    /// `capture_lifecycle` to `Idle`, this is a no-op.
    pub fn handle_capture_window_closed(&mut self, tx: &mut Tx) {
        self.capture_window = None;
        let prev = std::mem::replace(&mut self.capture_lifecycle, CaptureLifecycle::Idle);
        if let CaptureLifecycle::Selecting(cap) = prev {
            self.restore_windows_after_capture(cap.snapshot, false, tx);
        } else if let CaptureLifecycle::Capturing { snapshot, .. } = prev {
            self.restore_windows_after_capture(snapshot, false, tx);
        }
    }

    pub fn select_ocr_lang_and_rerun(&mut self, idx: usize) {
        let changed = self.ocr_lang_idx != idx
            || (!self.ocr_lang_dirty && self.config.ocr.preferred_language.is_some());
        self.ocr_lang_idx = idx;
        self.ocr_dropdown = None;
        if changed {
            self.ocr_lang_dirty = true;
            let lang_hint = self.current_ocr_language_hint();
            self.persist_quick_preference_update(|cfg| {
                cfg.ocr.preferred_language = lang_hint;
            });
        }
        if let Some(img) = self.ocr_session.last_image.clone() {
            let mode = if self.ocr_auto_translate {
                OcrMode::TranslateAndShow
            } else {
                OcrMode::SilentCopyToClipboard
            };
            self.rerun_ocr_for_active_engine(img, mode, false);
        }
    }

    pub fn current_ocr_language_hint(&self) -> Option<String> {
        if !self.ocr_lang_dirty {
            return self.config.ocr.preferred_language.clone();
        }
        OCR_LANG_HINTS
            .get(self.ocr_lang_idx)
            .and_then(|opt| opt.map(str::to_string))
    }

    pub fn import_clipboard_image_for_ocr(&mut self) {
        match self.platform.clipboard.read_image() {
            Ok(Some(img)) => {
                self.run_ocr_with_image(img);
            }
            Ok(None) => {
                let msg = "剪贴板中未检测到图片，请先截图或复制图片".to_string();
                self.ocr_session.error = Some(msg.clone());
                self.ocr_notice = Some(msg);
            }
            Err(e) => {
                let msg = format!("读取剪贴板图片失败：{e}");
                self.ocr_session.error = Some(msg.clone());
                self.ocr_notice = Some(msg);
            }
        }
    }

    pub fn run_ocr_with_image(&mut self, image: ImageData) {
        let mode = if self.ocr_auto_translate {
            OcrMode::TranslateAndShow
        } else {
            OcrMode::SilentCopyToClipboard
        };
        self.run_ocr_with_image_mode(image, mode);
    }

    pub fn run_ocr_with_image_mode(&mut self, image: ImageData, mode: OcrMode) {
        self.run_ocr_with_image_and_scale(image, mode, 1.0, None);
    }

    /// Forces fresh OCR recognition on the current screenshot, bypassing the persistent OCR cache.
    pub fn rerun_active_ocr_bypass_cache(&mut self) {
        let Some(img) = self.ocr_session.last_image.clone() else {
            self.ocr_notice = Some("当前没有可重新识别的图片".into());
            return;
        };
        let mode = if self.ocr_auto_translate {
            OcrMode::TranslateAndShow
        } else {
            OcrMode::SilentCopyToClipboard
        };
        self.rerun_ocr_for_active_engine(img, mode, true);
    }

    fn alloc_paddle_op_id(&mut self) -> u64 {
        let id = self.next_paddle_op_id.max(1);
        self.next_paddle_op_id = id.wrapping_add(1).max(1);
        id
    }

    /// Queries the backend for on-disk PP-OCRv6 model & ONNX Runtime readiness.
    pub fn request_paddle_model_status(&mut self) {
        if self.is_demo_scene || self.config_load_error.is_some() {
            return;
        }
        let _ = self.send_backend_cmd_to(
            BackendCommand::QueryPaddleOcrModelStatus,
            NoticeTarget::Settings,
        );
    }

    /// Starts downloading ONNX Runtime (if missing) and PP-OCRv6 model weights for `variant`.
    pub fn start_paddle_model_download(
        &mut self,
        variant: PaddleOcrModelVariant,
        source: ModelDownloadSource,
    ) {
        if self.is_demo_scene {
            return;
        }
        if self.config_load_error.is_some() {
            let msg = "配置文件加载失败，已禁止下载本地 OCR 模型".to_string();
            self.paddle_download_error = Some((variant, msg.clone()));
            self.settings_notice = Some(msg);
            return;
        }
        let op_id = self.alloc_paddle_op_id();
        self.paddle_download_error = None;
        self.paddle_download_active = Some(PaddleOcrDownloadUiState {
            op_id,
            variant,
            stage: format!("准备下载 {}", variant.short_label()),
            downloaded_bytes: 0,
            total_bytes: None,
            cancelling: false,
        });
        if !self.send_backend_cmd_to(
            BackendCommand::DownloadPaddleOcrModel {
                op_id,
                variant,
                source,
            },
            NoticeTarget::Settings,
        ) {
            self.paddle_download_active = None;
            self.paddle_download_error = Some((variant, "后端未就绪，无法启动下载".into()));
        }
    }

    /// Cancels any active PP-OCRv6 model download (enters `cancelling` state only after the
    /// command is accepted by the backend queue, so the user can retry if the queue is full).
    pub fn cancel_paddle_model_download(&mut self) {
        if self.is_demo_scene {
            return;
        }
        if self.send_backend_cmd_to(
            BackendCommand::CancelPaddleOcrDownload,
            NoticeTarget::Settings,
        ) && let Some(active) = self.paddle_download_active.as_mut()
        {
            active.cancelling = true;
            active.stage = "正在取消下载并清理临时文件...".into();
        }
    }

    /// Deletes on-disk PP-OCRv6 model weights for `variant`.
    pub fn delete_paddle_model(&mut self, variant: PaddleOcrModelVariant) {
        if self.is_demo_scene {
            return;
        }
        if self.config_load_error.is_some() {
            let msg = "配置文件加载失败，已禁止删除本地 OCR 模型".to_string();
            self.paddle_download_error = Some((variant, msg.clone()));
            self.settings_notice = Some(msg);
            return;
        }
        let op_id = self.alloc_paddle_op_id();
        if let Some(active) = self.paddle_download_active.as_mut() {
            active.cancelling = true;
        }
        self.paddle_download_error = None;
        let _ = self.send_backend_cmd_to(
            BackendCommand::DeletePaddleOcrModel { op_id, variant },
            NoticeTarget::Settings,
        );
    }

    /// Queries the backend for up-to-date SQLite cache statistics.
    pub fn request_cache_stats(&mut self) {
        if self.is_demo_scene {
            return;
        }
        if self.config_load_error.is_some() {
            self.cache_stats_error = Some("配置文件加载失败，已禁止访问本地缓存".into());
            return;
        }
        self.cache_stats_error = None;
        if !self.send_backend_cmd_to(BackendCommand::QueryCacheStats, NoticeTarget::Settings) {
            self.cache_stats_error = Some("后端未就绪".into());
        }
    }

    /// Requests the backend to clear all cached translation and OCR entries.
    pub fn clear_cache(&mut self) {
        if self.is_demo_scene || self.cache_clearing {
            return;
        }
        if self.config_load_error.is_some() {
            let msg = "配置文件加载失败，无法管理或清空本地缓存".to_string();
            self.cache_stats_error = Some(msg.clone());
            self.settings_notice = Some(msg);
            return;
        }
        self.cache_clearing = true;
        self.cache_stats_error = None;
        if !self.send_backend_cmd_to(BackendCommand::ClearCache, NoticeTarget::Settings) {
            self.cache_clearing = false;
        }
    }

    fn alloc_webdav_request_id(&mut self) -> u64 {
        let id = self.next_webdav_request_id.max(1);
        self.next_webdav_request_id = id.wrapping_add(1).max(1);
        id
    }

    fn alloc_config_tx_id(&mut self) -> u64 {
        let id = self.next_config_tx_id.max(1);
        self.next_config_tx_id = id.wrapping_add(1).max(1);
        id
    }

    fn clear_active_webdav_op(&mut self) {
        self.active_webdav_request = None;
        self.webdav_busy = false;
        self.webdav_busy_kind = None;
    }

    /// Returns `true` if the current `WebDAV` target has an unresolved pull conflict/failure.
    pub fn is_webdav_conflicted(&self) -> bool {
        let target = WebDavTargetIdentity::from_config(&self.build_candidate_config().webdav);
        self.webdav_conflicted_targets.contains(&target)
    }

    fn mark_webdav_target_conflicted(&mut self, target: WebDavTargetIdentity) {
        if !self.webdav_conflicted_targets.contains(&target) {
            self.webdav_conflicted_targets.push(target);
        }
    }

    fn clear_webdav_target_conflicted(&mut self, target: &WebDavTargetIdentity) {
        self.webdav_conflicted_targets.retain(|t| t != target);
    }

    fn drain_pending_auto_upload(&mut self) {
        if self.active_webdav_request.is_some()
            || self.webdav_busy
            || self.is_demo_scene
            || self.config_load_error.is_some()
        {
            return;
        }
        let Some(pending_cfg) = self.pending_auto_upload_config.take() else {
            return;
        };
        // Re-validate against LIVE UI switches, credentials, target, and per-target conflict state.
        if !self.webdav_enabled
            || !self.webdav_auto_upload
            || !self.config.webdav.enabled
            || !self.config.webdav.auto_upload_on_change
            || !self.config.webdav.is_configured()
        {
            return;
        }
        let live_fp = self.current_webdav_fingerprint();
        let pending_fp = (
            pending_cfg.webdav.enabled,
            WebDavTargetIdentity::from_config(&pending_cfg.webdav),
            pending_cfg.webdav.password.clone(),
        );
        if live_fp != pending_fp {
            return;
        }
        let live_target = live_fp.1;
        if self.webdav_conflicted_targets.contains(&live_target) {
            return;
        }
        let hash = syncable_config_hash(&pending_cfg).ok();
        if let Some(h) = &hash
            && self
                .last_synced_state
                .as_ref()
                .is_some_and(|(t, synced)| *t == live_target && synced == h)
        {
            return;
        }
        self.trigger_webdav_upload_with(pending_cfg, true);
    }

    fn maybe_schedule_auto_upload(&mut self, cfg: &AppConfig, prev_sync_hash: Option<&str>) {
        if self.is_demo_scene
            || self.config_load_error.is_some()
            || !self.webdav_enabled
            || !self.webdav_auto_upload
            || !cfg.webdav.enabled
            || !cfg.webdav.auto_upload_on_change
            || !cfg.webdav.is_configured()
        {
            return;
        }
        // If conflict protection is active for THIS target, only queue new commits while a manual
        // upload is actively resolving the conflict for this target; otherwise keep paused.
        let target = WebDavTargetIdentity::from_config(&cfg.webdav);
        let manual_upload_resolving = self.active_webdav_request.as_ref().is_some_and(|r| {
            r.kind == WebDavBusyKind::Uploading && !r.is_auto && r.target == target
        });
        if self.webdav_conflicted_targets.contains(&target) && !manual_upload_resolving {
            return;
        }
        // Never upload to an outdated server/credentials while live UI edits are unsaved (P1-3).
        let cfg_fp = (
            cfg.webdav.enabled,
            WebDavTargetIdentity::from_config(&cfg.webdav),
            cfg.webdav.password.clone(),
        );
        if self.current_webdav_fingerprint() != cfg_fp {
            return;
        }
        let Ok(next_hash) = syncable_config_hash(cfg) else {
            return;
        };
        // If the syncable business config did not change at all (e.g. only `[webdav]` changed
        // during an in-flight connection test), never queue an upload (P1-5).
        if prev_sync_hash == Some(next_hash.as_str()) {
            return;
        }
        // Check busy state BEFORE last_synced_state deduplication so A -> B (uploading) -> A
        // always queues A to overwrite B once B completes (P1-02).
        if self.active_webdav_request.is_some() || self.webdav_busy {
            self.pending_auto_upload_config = Some(cfg.clone());
            return;
        }
        let target = WebDavTargetIdentity::from_config(&cfg.webdav);
        if self
            .last_synced_state
            .as_ref()
            .is_some_and(|(t, h)| *t == target && *h == next_hash)
        {
            return;
        }
        self.trigger_webdav_upload_with(cfg.clone(), true);
    }

    fn invalidate_webdav_on_target_change(&mut self, new_fp: (bool, WebDavTargetIdentity, String)) {
        // Conflict records are keyed per-target in `webdav_conflicted_targets`, so temporarily
        // editing server/path/password or toggling enabled can never bypass an unresolved conflict (P1-2).
        self.last_observed_webdav_fingerprint = new_fp;
        self.last_synced_state = None;
        self.pending_auto_upload_config = None;
        // Do not cancel an already-applying config transaction, only network ops.
        let is_applying = self.webdav_busy_kind == Some(WebDavBusyKind::Applying);
        if !is_applying {
            if self.active_webdav_request.is_some() {
                self.clear_active_webdav_op();
                if self.backend.is_some() {
                    let _ = self
                        .send_backend_cmd_to(BackendCommand::CancelWebDav, NoticeTarget::Settings);
                }
            }
            self.webdav_status_text = None;
            self.webdav_status_is_error = false;
        }
    }

    /// Tests `WebDAV` connectivity using the current Settings draft (without waiting for auto-save).
    pub fn webdav_test_connection(&mut self) {
        if self.webdav_busy {
            return;
        }
        if self.is_demo_scene {
            self.webdav_status_is_error = false;
            self.webdav_status_text = Some("演示模式：WebDAV 连接成功".into());
            return;
        }
        let candidate = self.build_candidate_config();
        if let Err(err) = slex_core::webdav::validate_server_url(&candidate.webdav.server_url) {
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some(err.to_string());
            return;
        }
        let request_id = self.alloc_webdav_request_id();
        let target = WebDavTargetIdentity::from_config(&candidate.webdav);
        self.webdav_busy = true;
        self.webdav_busy_kind = Some(WebDavBusyKind::Testing);
        self.webdav_status_is_error = false;
        self.webdav_status_text = Some("正在测试 WebDAV 连接...".into());
        self.active_webdav_request = Some(ActiveWebDavRequest {
            request_id,
            kind: WebDavBusyKind::Testing,
            target,
            is_auto: false,
            pull_snapshot: None,
        });
        if !self.send_backend_cmd_to(
            BackendCommand::WebDavTestConnection {
                request_id,
                webdav: Box::new(candidate.webdav),
                network: candidate.network,
            },
            NoticeTarget::Settings,
        ) {
            self.clear_active_webdav_op();
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some("后端未就绪，无法测试连接".into());
        }
    }

    /// Uploads the current Settings draft configuration to the configured `WebDAV` path.
    pub fn webdav_upload_now(&mut self) {
        if self.webdav_busy {
            return;
        }
        if self.is_demo_scene {
            self.webdav_status_is_error = false;
            self.webdav_status_text = Some("演示模式：配置已上传至 WebDAV".into());
            return;
        }
        if self.config_load_error.is_some() {
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some("原始配置文件加载失败，已阻止上传".into());
            return;
        }
        let candidate = self.build_candidate_config();
        if let Err(err) = slex_core::webdav::validate_server_url(&candidate.webdav.server_url) {
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some(err.to_string());
            return;
        }
        if let Err(err) = candidate.validate() {
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some(format!("当前配置校验失败，无法上传：{err}"));
            return;
        }
        // Manual upload supersedes any older queued auto-upload (P1-1).
        self.pending_auto_upload_config = None;
        self.trigger_webdav_upload_with(candidate, false);
    }

    /// Pulls and applies the remote configuration from `WebDAV` (preserving local windows & `WebDAV` settings).
    pub fn webdav_download_now(&mut self) {
        if self.webdav_busy {
            return;
        }
        if self.is_demo_scene {
            self.webdav_status_is_error = false;
            self.webdav_status_text = Some("演示模式：已从 WebDAV 拉取配置".into());
            return;
        }
        if self.config_load_error.is_some() {
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some("原始配置文件加载失败，请先修复或删除后再拉取".into());
            return;
        }
        if self.pending_config_op.is_some() || self.config_save_state == ConfigSaveState::Applying {
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some("当前有配置正在保存或回滚，请稍后再拉取".into());
            return;
        }
        let candidate = self.build_candidate_config();
        if let Err(err) = slex_core::webdav::validate_server_url(&candidate.webdav.server_url) {
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some(err.to_string());
            return;
        }
        let request_id = self.alloc_webdav_request_id();
        let target = WebDavTargetIdentity::from_config(&candidate.webdav);
        let pull_snapshot = WebDavPullSnapshot {
            base_committed_hash: syncable_config_hash(&self.config).ok(),
            base_candidate_hash: syncable_config_hash(&candidate).ok(),
            base_draft_revision: self.draft_revision,
        };
        self.webdav_busy = true;
        self.webdav_busy_kind = Some(WebDavBusyKind::Downloading);
        self.webdav_status_is_error = false;
        self.webdav_status_text = Some("正在从 WebDAV 拉取配置...".into());
        self.active_webdav_request = Some(ActiveWebDavRequest {
            request_id,
            kind: WebDavBusyKind::Downloading,
            target,
            is_auto: false,
            pull_snapshot: Some(pull_snapshot),
        });
        if !self.send_backend_cmd_to(
            BackendCommand::WebDavDownload {
                request_id,
                webdav: Box::new(candidate.webdav),
                network: candidate.network,
                is_startup: false,
            },
            NoticeTarget::Settings,
        ) {
            self.clear_active_webdav_op();
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some("后端未就绪，无法拉取配置".into());
        }
    }

    /// Triggers an automatic background `WebDAV` pull on app startup when enabled and configured.
    pub fn maybe_trigger_startup_webdav_pull(&mut self) {
        if self.is_demo_scene
            || self.config_load_error.is_some()
            || self.webdav_busy
            || !self.config.webdav.enabled
            || !self.config.webdav.auto_pull_on_startup
            || !self.config.webdav.is_configured()
        {
            return;
        }
        let request_id = self.alloc_webdav_request_id();
        let target = WebDavTargetIdentity::from_config(&self.config.webdav);
        let candidate = self.build_candidate_config();
        let pull_snapshot = WebDavPullSnapshot {
            base_committed_hash: syncable_config_hash(&self.config).ok(),
            base_candidate_hash: syncable_config_hash(&candidate).ok(),
            base_draft_revision: self.draft_revision,
        };
        self.webdav_busy = true;
        self.webdav_busy_kind = Some(WebDavBusyKind::Downloading);
        self.webdav_status_is_error = false;
        self.webdav_status_text = Some("启动时正在检查远端配置...".into());
        self.active_webdav_request = Some(ActiveWebDavRequest {
            request_id,
            kind: WebDavBusyKind::Downloading,
            target,
            is_auto: true,
            pull_snapshot: Some(pull_snapshot),
        });
        if !self.send_backend_cmd_to(
            BackendCommand::WebDavDownload {
                request_id,
                webdav: Box::new(self.config.webdav.clone()),
                network: self.config.network.clone(),
                is_startup: true,
            },
            NoticeTarget::Settings,
        ) {
            self.clear_active_webdav_op();
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some("启动自动拉取失败：后端未就绪".into());
        }
    }

    fn trigger_webdav_upload_with(&mut self, cfg: AppConfig, is_auto: bool) {
        let request_id = self.alloc_webdav_request_id();
        let target = WebDavTargetIdentity::from_config(&cfg.webdav);
        self.webdav_busy = true;
        self.webdav_busy_kind = Some(WebDavBusyKind::Uploading);
        self.webdav_status_is_error = false;
        self.webdav_status_text = Some(if is_auto {
            "正在自动上传配置至 WebDAV...".into()
        } else {
            "正在上传配置至 WebDAV...".into()
        });
        self.active_webdav_request = Some(ActiveWebDavRequest {
            request_id,
            kind: WebDavBusyKind::Uploading,
            target,
            is_auto,
            pull_snapshot: None,
        });
        if !self.send_backend_cmd_to(
            BackendCommand::WebDavUpload {
                request_id,
                config: Box::new(cfg),
                is_auto,
            },
            NoticeTarget::Settings,
        ) {
            self.clear_active_webdav_op();
            self.webdav_status_is_error = true;
            self.webdav_status_text = Some("后端未就绪，无法上传配置".into());
        }
    }

    fn hydrate_drafts_from_config(&mut self, cfg: &AppConfig) {
        self.general_source_lang = cfg.language.default_source.clone();
        self.general_target_lang = cfg.language.default_target.clone();
        self.source_lang = cfg
            .ui
            .mini_source_lang
            .clone()
            .unwrap_or_else(|| cfg.language.default_source.clone());
        self.target_lang = cfg
            .ui
            .mini_target_lang
            .clone()
            .unwrap_or_else(|| cfg.language.default_target.clone());

        self.ocr_merge_lines = cfg.text_clean.merge_line_breaks;
        self.ocr_auto_translate = matches!(cfg.ocr.default_mode, OcrMode::TranslateAndShow);
        self.ocr_mode = match cfg.ocr.output_view {
            OcrOutputView::Original => OcrOutputMode::Original,
            OcrOutputView::Translated => OcrOutputMode::Translated,
        };
        self.ocr_render_markdown = cfg.ocr.render_markdown;
        self.ocr_lang_idx = ocr_lang_hint_to_idx(cfg.ocr.preferred_language.as_deref());
        self.ocr_lang_dirty = false;
        self.draft_ocr_engines = cfg
            .ocr
            .engines
            .iter()
            .map(OcrEngineDraft::from_config)
            .collect();
        self.editing_ocr_engine_id = None;
        self.draft_translation_prompts = cfg
            .prompts
            .translation
            .iter()
            .map(TranslationPromptDraft::from_config)
            .collect();
        self.draft_ocr_prompts = cfg
            .prompts
            .ocr
            .iter()
            .map(OcrPromptDraft::from_config)
            .collect();
        self.editing_translation_prompt_id = None;
        self.editing_ocr_prompt_id = None;
        self.mini_prompt_dropdown_provider_id = None;
        self.ocr_prompt_dropdown_engine_id = None;

        self.proxy_mode_idx = match cfg.network.effective_proxy_mode() {
            ProxyMode::System => 0,
            ProxyMode::Direct => 1,
            ProxyMode::Custom => 2,
        };
        self.proxy_url_edit = TextEdit::new(cfg.network.proxy_url.as_deref().unwrap_or(""));

        self.draft_translators = cfg
            .translators
            .iter()
            .map(TranslatorDraft::from_config)
            .collect();
        self.editing_translator_id = None;

        self.hk_input_edit = TextEdit::new(&cfg.hotkeys.translate_input);
        self.hk_selection_edit = TextEdit::new(&cfg.hotkeys.translate_selection);
        self.hk_ocr_edit = TextEdit::new(&cfg.hotkeys.ocr_translate);
        self.hk_ocr_silent_edit = TextEdit::new(&cfg.hotkeys.ocr_silent_copy);
        self.disable_hotkeys_in_fullscreen = cfg.hotkeys.disable_in_fullscreen;

        let theme_idx = match cfg.ui.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };
        self.apply_appearance_theme_idx(theme_idx);
        self.font_size_idx = font_size_to_idx(cfg.ui.font_size);
        self.mini_width_idx = mini_width_to_idx(cfg.ui.mini_width);
        self.window_opacity_idx = opacity_pct_to_idx(cfg.ui.window_opacity_pct);
        self.log_level_idx = log_level_to_idx(cfg.ui.log_level);
        self.ui_font_dirty = false;
        self.ui_width_dirty = false;
        self.ui_opacity_dirty = false;
        self.default_window_pinned = cfg.ui.default_pinned;
        self.auto_copy_result = cfg.ui.auto_copy_result;
        self.auto_hide_on_blur = cfg.ui.auto_hide_on_blur;

        self.cache_enabled = cfg.cache.enabled;
        self.cache_ttl_idx = cache_ttl_to_idx(cfg.cache.ttl_hours);
        self.cache_ttl_dirty = false;

        self.draft_revision = self.draft_revision.wrapping_add(1);
    }

    fn current_webdav_fingerprint(&self) -> (bool, WebDavTargetIdentity, String) {
        let candidate = self.build_candidate_config();
        (
            candidate.webdav.enabled,
            WebDavTargetIdentity::from_config(&candidate.webdav),
            candidate.webdav.password,
        )
    }

    fn flush_quick_pref_disk_dirty(&mut self, allow_auto_upload: bool) {
        if !self.quick_pref_disk_dirty || self.is_demo_scene || self.config_load_error.is_some() {
            return;
        }
        if self.config.validate().is_ok()
            && ConfigStore::save_atomic(&self.config_path, &self.config).is_ok()
        {
            self.quick_pref_disk_dirty = false;
            if allow_auto_upload {
                let committed = self.config.clone();
                self.maybe_schedule_auto_upload(&committed, None);
            }
        }
    }

    fn apply_pulled_webdav_config(
        &mut self,
        merged: AppConfig,
        synced_hash: String,
        target: WebDavTargetIdentity,
        is_startup: bool,
        pull_snapshot: Option<WebDavPullSnapshot>,
    ) {
        if self.pending_config_op.is_some() || self.config_save_state == ConfigSaveState::Applying {
            self.clear_active_webdav_op();
            self.webdav_status_is_error = true;
            self.webdav_status_text =
                Some("当前有配置正在保存或回滚，已中止应用远端配置，请稍后重试".into());
            if !is_startup {
                self.settings_notice = self.webdav_status_text.clone();
            }
            return;
        }

        self.auto_save_due_at = None;
        self.auto_save_pending_after_apply = false;

        if self.backend.is_some() {
            let tx_id = self.alloc_config_tx_id();
            let target_fp = self.current_webdav_fingerprint();
            self.pending_config_op = Some(PendingConfigOp::WebDavPull {
                tx_id,
                candidate: Box::new(merged.clone()),
                synced_hash,
                target: target.clone(),
                target_fp,
                is_startup,
                pull_snapshot,
            });
            self.config_save_state = ConfigSaveState::Applying;
            self.webdav_busy = true;
            self.webdav_busy_kind = Some(WebDavBusyKind::Applying);
            self.webdav_status_is_error = false;
            self.webdav_status_text = Some("正在校验并应用远端配置...".into());
            self.active_webdav_request = Some(ActiveWebDavRequest {
                request_id: 0,
                kind: WebDavBusyKind::Applying,
                target,
                is_auto: is_startup,
                pull_snapshot: None,
            });
            if !self.send_backend_cmd_to(
                BackendCommand::UpdateConfigWithTx {
                    tx_id,
                    config: Box::new(merged),
                },
                NoticeTarget::Settings,
            ) {
                self.pending_config_op = None;
                self.config_save_state = ConfigSaveState::Failed;
                self.clear_active_webdav_op();
                self.webdav_status_is_error = true;
                self.webdav_status_text = Some("拉取成功，但发送配置到后端失败".into());
                if !is_startup {
                    self.settings_notice = self.webdav_status_text.clone();
                }
            }
        } else {
            match ConfigStore::save_atomic(&self.config_path, &merged) {
                Ok(()) => {
                    self.apply_committed_config(merged, true);
                    self.config_save_state = ConfigSaveState::Saved;
                    self.saved_clear_at = Some(self.clock_now + 1.4);
                    self.last_synced_state = Some((target, synced_hash));
                    self.clear_active_webdav_op();
                    self.webdav_status_is_error = false;
                    self.webdav_status_text = Some(if is_startup {
                        "启动时已从 WebDAV 拉取并应用最新配置".into()
                    } else {
                        "已从 WebDAV 拉取并应用配置".into()
                    });
                }
                Err(err) => {
                    self.config_save_state = ConfigSaveState::Failed;
                    self.clear_active_webdav_op();
                    self.webdav_status_is_error = true;
                    self.webdav_status_text = Some(format!("拉取配置写入磁盘失败：{err}"));
                    if !is_startup {
                        self.settings_notice = self.webdav_status_text.clone();
                    }
                }
            }
        }
    }

    /// Returns a human-readable subtitle for the `WebDAV` sync action row.
    pub fn webdav_status_summary(&self) -> String {
        if let Some(status) = &self.webdav_status_text {
            return status.clone();
        }
        "同步翻译来源、OCR、快捷键与外观等配置，自动排除本机窗口位置与 WebDAV 凭据".into()
    }

    /// Returns the display label for the cache TTL dropdown, preserving custom non-preset
    /// `ttl_hours` values from `config.toml` until the user explicitly selects a new preset.
    pub fn cache_ttl_display_label(&self) -> String {
        if !self.cache_ttl_dirty {
            let ttl = self.config.cache.ttl_hours;
            if !matches!(ttl, 0 | 24 | 168 | 720) {
                return format!("{ttl} 小时（自定义）");
            }
        }
        SETTINGS_CACHE_TTL_OPTS
            .get(self.cache_ttl_idx)
            .copied()
            .unwrap_or("7 天（默认）")
            .to_string()
    }

    /// Returns `true` if the currently visible OCR panel content (original or translated) came from cache.
    pub fn is_active_ocr_from_cache(&self) -> bool {
        let Some(eng) = self.active_ocr_engine() else {
            return false;
        };
        match self.ocr_mode {
            OcrOutputMode::Original => !eng.recognized_text.is_empty() && eng.ocr_from_cache,
            OcrOutputMode::Translated => {
                if let Some(pid) = self.active_ocr_translation_provider_id()
                    && let Some(tr) = eng.translations.iter().find(|t| t.provider_id == pid)
                {
                    return tr.completed && !tr.text.is_empty() && tr.from_cache;
                }
                false
            }
        }
    }

    /// Formats cache statistics for display in Settings.
    pub fn cache_stats_summary(&self) -> String {
        if self.cache_clearing {
            return "正在清空缓存并压缩数据库...".into();
        }
        if let Some(err) = self.cache_stats_error.as_deref() {
            return format!("缓存不可用：{err}");
        }
        self.cache_stats.map_or_else(
            || "统计加载中...".into(),
            |stats| {
                format!(
                    "翻译 {} 条 · OCR {} 条 · 占用 {}",
                    stats.translation_entries,
                    stats.ocr_entries,
                    format_bytes(stats.db_size_bytes),
                )
            },
        )
    }

    /// Re-runs OCR on the current screenshot using the currently selected OCR engine,
    /// preserving the preview viewport transform and cached results of other engines.
    fn rerun_ocr_for_active_engine(&mut self, image: ImageData, mode: OcrMode, bypass_cache: bool) {
        self.rerun_ocr_for_active_engine_inner(image, mode, bypass_cache, true);
    }

    fn rerun_ocr_for_active_engine_inner(
        &mut self,
        image: ImageData,
        mode: OcrMode,
        bypass_cache: bool,
        clear_notice: bool,
    ) {
        let Some((target_engine_id, target_engine_fp, default_lang_hint)) =
            self.active_ocr_engine().map(|e| {
                (
                    e.id.clone(),
                    e.config_fingerprint.clone(),
                    e.default_language_hint.clone(),
                )
            })
        else {
            self.ocr_session.running = false;
            self.ocr_session.ocr_recognizing = false;
            self.ocr_session.error =
                Some("未启用任何 OCR 引擎，请先在「设置 → OCR 引擎」中启用".into());
            self.ocr_notice = self.ocr_session.error.clone();
            return;
        };

        self.ocr_submit_seq = self.ocr_submit_seq.wrapping_add(1);
        let client_seq = self.ocr_submit_seq;
        let lang_hint = self.current_ocr_language_hint();
        let effective_lang_hint = lang_hint.clone().or(default_lang_hint);
        self.ocr_session.request_id = None;
        self.ocr_session.target_engine_id = Some(target_engine_id.clone());
        self.ocr_session.target_engine_fingerprint = Some(target_engine_fp);
        self.ocr_session.target_lang_hint = effective_lang_hint;
        self.ocr_session.translation_provider_id = None;
        self.ocr_session.running = true;
        self.ocr_session.ocr_recognizing = true;
        self.ocr_session.error = None;

        if let Some(eng) = self
            .ocr_engines
            .iter_mut()
            .find(|e| e.id == target_engine_id)
        {
            eng.recognized_text.clear();
            eng.translated_text.clear();
            eng.translations.clear();
            eng.recognized_for_image_seq = None;
            eng.recognized_lang_hint = None;
            eng.ocr_from_cache = false;
            eng.ocr_latency_ms = None;
            eng.error = None;
        }
        self.sync_ocr_result_edit_from_active();
        if clear_notice {
            self.ocr_notice = None;
            self.ocr_prompt_notice_source = None;
        }
        if !self.send_backend_cmd_to(
            BackendCommand::RunOcr {
                image,
                crop: None,
                mode,
                language_hint: lang_hint,
                engine_id: Some(target_engine_id),
                client_seq,
                bypass_cache,
            },
            NoticeTarget::Ocr,
        ) {
            self.ocr_session.running = false;
            self.ocr_session.ocr_recognizing = false;
            self.ocr_session.error = self.ocr_notice.clone();
        }
    }

    fn run_ocr_with_image_and_scale(
        &mut self,
        image: ImageData,
        mode: OcrMode,
        preview_scale: f32,
        reused_preview: Option<Pixels>,
    ) {
        self.ocr_submit_seq = self.ocr_submit_seq.wrapping_add(1);
        let client_seq = self.ocr_submit_seq;
        let next_image_seq = self.ocr_session.image_seq.wrapping_add(1);
        let dims = (image.width(), image.height());
        let preview_pixels = reused_preview
            .unwrap_or_else(|| Pixels::from_rgba(dims.0, dims.1, image.rgba().to_vec()));
        let lang_hint = self.current_ocr_language_hint();
        if self.active_ocr_engine_idx >= self.ocr_engines.len() {
            self.active_ocr_engine_idx = 0;
        }
        let target_engine_id = self.active_ocr_engine().map(|e| e.id.clone());
        let target_engine_fp = self
            .active_ocr_engine()
            .map(|e| e.config_fingerprint.clone());
        let effective_lang_hint = lang_hint.clone().or_else(|| {
            self.active_ocr_engine()
                .and_then(|e| e.default_language_hint.clone())
        });

        let prev_viewport_size = self.ocr_session.preview_viewport_size;
        self.ocr_copied_feedback = false;
        self.ocr_copied_clear_at = None;
        self.ocr_session = OcrSession {
            image_seq: next_image_seq,
            target_engine_id: target_engine_id.clone(),
            target_engine_fingerprint: target_engine_fp,
            target_lang_hint: effective_lang_hint,
            image_size: Some(dims),
            last_image: Some(image.clone()),
            preview_pixels: Some(preview_pixels),
            preview_scale: preview_scale.max(1.0),
            preview_viewport_size: prev_viewport_size,
            ocr_recognizing: true,
            running: true,
            ..OcrSession::default()
        };
        // New screenshot invalidates cached results across all OCR engines.
        for eng in &mut self.ocr_engines {
            eng.recognized_text.clear();
            eng.translated_text.clear();
            eng.translations.clear();
            eng.recognized_for_image_seq = None;
            eng.recognized_lang_hint = None;
            eng.ocr_from_cache = false;
            eng.ocr_latency_ms = None;
            eng.error = None;
        }
        self.sync_ocr_result_edit_from_active();
        self.ocr_notice = None;
        self.ocr_prompt_notice_source = None;
        if !self.send_backend_cmd_to(
            BackendCommand::RunOcr {
                image,
                crop: None,
                mode,
                language_hint: lang_hint,
                engine_id: target_engine_id,
                client_seq,
                bypass_cache: false,
            },
            NoticeTarget::Ocr,
        ) {
            self.ocr_session.running = false;
            self.ocr_session.ocr_recognizing = false;
            self.ocr_session.error = self.ocr_notice.clone();
        }
    }

    pub fn send_ocr_to_translator(&mut self, tx: &mut Tx) {
        self.reconcile_ocr_result_edit();
        let text = self
            .active_ocr_engine()
            .map_or_default(|e| e.recognized_text.clone());
        if text.trim().is_empty() {
            self.ocr_notice = Some("当前没有可发送的识别文本".into());
            return;
        }
        self.source_input = TextEdit::new(text);
        self.trigger_translate();
        windows::focus_mini_window(self, tx);
    }

    pub fn trigger_translate(&mut self) {
        self.trigger_translate_with_source(TriggerSource::ManualInput);
    }

    pub fn trigger_translate_with_source(&mut self, trigger: TriggerSource) {
        let text = self.source_input.text.trim().to_string();
        self.auto_translate_due_at = None;
        if text.is_empty() {
            self.clear_source();
            return;
        }
        self.last_observed_source_text.clone_from(&text);
        self.mini_result_expanded = true;
        if self.enabled_providers().is_empty() {
            self.invalidate_translations();
            self.translation_phase = TranslationPhase::Failed;
            self.mini_notice = Some("未启用任何翻译来源，请先在「设置 → 翻译来源」中启用".into());
            self.sync_mini_window_height_if_changed(false, None);
            return;
        }

        self.mini_submit_seq = self.mini_submit_seq.wrapping_add(1);
        let client_seq = self.mini_submit_seq;
        self.last_submitted_text.clone_from(&text);
        self.invalidate_translations();
        self.translation_phase = TranslationPhase::Submitting;
        self.mini_notice = None;
        self.sync_mini_window_height_if_changed(false, None);

        if !self.send_backend_cmd_to(
            BackendCommand::Translate {
                text,
                source: self.source_lang.clone(),
                target: self.target_lang.clone(),
                trigger,
                clean_options: Some(self.config.text_clean.clone()),
                client_seq,
            },
            NoticeTarget::Mini,
        ) {
            self.translation_phase = TranslationPhase::Failed;
        }
    }

    pub fn send_backend_cmd_to(&mut self, cmd: BackendCommand, target: NoticeTarget) -> bool {
        let Some(backend) = &self.backend else {
            self.set_notice(target, "后端服务未就绪".into());
            return false;
        };
        if let Err(e) = backend.send(cmd) {
            self.set_notice(target, format!("后端命令发送失败：{e}"));
            return false;
        }
        true
    }

    fn set_notice(&mut self, target: NoticeTarget, msg: String) {
        match target {
            NoticeTarget::Mini => self.mini_notice = Some(msg),
            NoticeTarget::Ocr => self.ocr_notice = Some(msg),
            NoticeTarget::Settings => self.settings_notice = Some(msg),
        }
    }

    fn has_enable_prereq_notice(&self) -> bool {
        self.settings_notice
            .as_deref()
            .is_some_and(|n| n.starts_with("请先填写 Base URL"))
    }

    pub fn save_config(&mut self) {
        if self.config_load_error.is_some() {
            self.config_save_state = ConfigSaveState::Failed;
            self.settings_notice = Some(
                "原始配置文件加载失败，已阻止覆盖保存。请修复或删除配置文件后重启应用。".into(),
            );
            return;
        }
        if self.config_save_state == ConfigSaveState::Applying {
            self.auto_save_pending_after_apply = true;
            return;
        }

        self.auto_save_due_at = None;
        self.auto_save_pending_after_apply = false;

        let candidate = self.build_candidate_config();
        self.last_observed_candidate = candidate.clone();
        if let Err(e) = candidate.validate() {
            self.last_failed_candidate = Some(candidate);
            self.config_save_state = ConfigSaveState::Failed;
            self.settings_notice = Some(format!("配置校验失败：{e}"));
            return;
        }

        self.saving_draft_revision = self.draft_revision;

        // Transactional save: when backend is active, validate & apply in backend FIRST,
        // and only persist to disk on `BackendEvent::ConfigUpdated` so disk and runtime never diverge.
        if self.backend.is_some() {
            let tx_id = self.alloc_config_tx_id();
            self.pending_config_op = Some(PendingConfigOp::Save {
                tx_id,
                candidate: Box::new(candidate.clone()),
            });
            self.config_save_state = ConfigSaveState::Applying;
            if !self.has_enable_prereq_notice() {
                self.settings_notice = None;
            }
            if !self.send_backend_cmd_to(
                BackendCommand::UpdateConfigWithTx {
                    tx_id,
                    config: Box::new(candidate),
                },
                NoticeTarget::Settings,
            ) {
                self.pending_config_op = None;
                self.config_save_state = ConfigSaveState::Failed;
            }
        } else {
            match ConfigStore::save_atomic(&self.config_path, &candidate) {
                Ok(()) => {
                    self.apply_committed_config(candidate, false);
                    self.config_save_state = ConfigSaveState::Saved;
                    self.saved_clear_at = Some(self.clock_now + 1.4);
                    if !self.has_enable_prereq_notice() {
                        self.settings_notice = Some("配置已写入磁盘（后端未运行）".into());
                    }
                    self.flush_queued_prompt_changes();
                }
                Err(e) => {
                    self.config_save_state = ConfigSaveState::Failed;
                    self.settings_notice = Some(format!("保存配置失败：{e}"));
                }
            }
        }
    }

    /// Merges newly committed config into live UI state without clobbering in-flight or completed
    /// results for providers / OCR engines that remain compatible.
    fn apply_committed_config(&mut self, candidate: AppConfig, from_webdav_pull: bool) {
        let prev_providers = std::mem::take(&mut self.providers);
        let mut merged = providers_from_config(&candidate.translators, &candidate.prompts);
        for item in &mut merged {
            if let Some(old) = prev_providers
                .iter()
                .find(|p| p.id == item.id && p.config_fingerprint == item.config_fingerprint)
            {
                item.translation.clone_from(&old.translation);
                item.streaming = old.streaming;
                item.completed = old.completed;
                item.error.clone_from(&old.error);
                item.latency_ms = old.latency_ms;
                item.from_cache = old.from_cache;
                item.active_attempt_id = old.active_attempt_id;
                item.min_expected_attempt_id = old.min_expected_attempt_id;
                item.pending_retry_seq = old.pending_retry_seq;
            }
        }
        self.mini_prompt_dropdown_provider_id = None;
        self.ocr_prompt_dropdown_engine_id = None;
        self.providers = merged;
        if from_webdav_pull {
            self.active_provider_id = candidate
                .ui
                .active_translator_id
                .as_deref()
                .filter(|id| self.providers.iter().any(|p| p.enabled && p.id == *id))
                .map(str::to_string)
                .or_else(|| first_enabled_provider_id(&self.providers));
        } else if !self
            .active_provider_id
            .as_ref()
            .is_some_and(|id| self.providers.iter().any(|p| p.id == *id && p.enabled))
        {
            self.active_provider_id = first_enabled_provider_id(&self.providers);
        }
        if !self
            .ocr_translation_provider_id
            .as_ref()
            .is_some_and(|id| self.providers.iter().any(|p| p.id == *id && p.enabled))
        {
            self.ocr_translation_provider_id = None;
        }

        let prev_active_ocr_id = self.active_ocr_engine().map(|e| e.id.clone());
        self.flush_ocr_result_edit();
        let prev_ocr_engines = std::mem::take(&mut self.ocr_engines);
        let mut merged_ocr =
            production_ocr_engines_from_config(&candidate.ocr.engines, &candidate.prompts);
        for item in &mut merged_ocr {
            if let Some(old) = prev_ocr_engines.iter().find(|e| {
                e.id == item.id
                    && e.config_fingerprint == item.config_fingerprint
                    && e.default_language_hint == item.default_language_hint
            }) {
                item.recognized_text.clone_from(&old.recognized_text);
                item.translated_text.clone_from(&old.translated_text);
                item.translations.clone_from(&old.translations);
                item.ocr_from_cache = old.ocr_from_cache;
                item.ocr_latency_ms = old.ocr_latency_ms;
                item.recognized_for_image_seq = old.recognized_for_image_seq;
                item.recognized_lang_hint
                    .clone_from(&old.recognized_lang_hint);
                item.error.clone_from(&old.error);
            }
        }
        let running_target_invalidated = self.ocr_session.running
            && self
                .ocr_session
                .target_engine_id
                .as_deref()
                .is_some_and(|tid| {
                    let Some(updated) = merged_ocr.iter().find(|e| e.id == tid) else {
                        return true;
                    };
                    if self
                        .ocr_session
                        .target_engine_fingerprint
                        .as_deref()
                        .is_some_and(|fp| fp != updated.config_fingerprint)
                    {
                        return true;
                    }
                    let new_effective_lang = if from_webdav_pull {
                        candidate.ocr.preferred_language.clone()
                    } else {
                        self.current_ocr_language_hint()
                    }
                    .or_else(|| updated.default_language_hint.clone());
                    new_effective_lang != self.ocr_session.target_lang_hint
                });
        if running_target_invalidated {
            self.cancel_pending_ocr();
            let _ = self.send_backend_cmd_to(BackendCommand::CancelOcr, NoticeTarget::Ocr);
        }
        self.ocr_engines = merged_ocr;
        if from_webdav_pull {
            self.active_ocr_engine_idx = candidate
                .ocr
                .resolve_default_engine_id()
                .and_then(|id| self.ocr_engines.iter().position(|e| e.id == id))
                .unwrap_or(0);
        } else {
            self.active_ocr_engine_idx = prev_active_ocr_id
                .as_deref()
                .and_then(|id| self.ocr_engines.iter().position(|e| e.id == id))
                .unwrap_or(0);
        }
        self.reconcile_ocr_result_edit();

        let hotkeys_changed = candidate.hotkeys.translate_input
            != self.config.hotkeys.translate_input
            || candidate.hotkeys.translate_selection != self.config.hotkeys.translate_selection
            || candidate.hotkeys.ocr_translate != self.config.hotkeys.ocr_translate
            || candidate.hotkeys.ocr_silent_copy != self.config.hotkeys.ocr_silent_copy;
        let log_level_changed = candidate.ui.log_level != self.config.ui.log_level;
        // Keep live draft TextEdit instances intact across auto-save commits so active inputs
        // never lose focus, caret position, selection, or in-progress whitespace.
        if self.draft_revision == self.saving_draft_revision {
            self.ui_font_dirty = false;
            self.ui_width_dirty = false;
            self.ui_opacity_dirty = false;
            self.cache_ttl_dirty = false;
            self.ocr_lang_dirty = false;
        }
        let prev_sync_hash = syncable_config_hash(&self.config).ok();
        self.config = candidate;
        self.last_failed_candidate = None;
        self.config_rollback_failed = false;
        if log_level_changed {
            crate::logging::set_log_level(self.config.ui.log_level);
        }

        let committed = self.config.clone();
        if from_webdav_pull {
            self.hydrate_drafts_from_config(&committed);
            self.last_observed_candidate = self.build_candidate_config();
            self.auto_save_pending_after_apply = false;
            self.auto_save_due_at = None;
        } else {
            self.maybe_schedule_auto_upload(&committed, prev_sync_hash.as_deref());
            if self.auto_save_pending_after_apply || self.build_candidate_config() != self.config {
                self.auto_save_pending_after_apply = false;
                if self.auto_save_due_at.is_none() {
                    self.auto_save_due_at = Some(self.clock_now + 0.10);
                }
            } else {
                self.last_observed_candidate = self.build_candidate_config();
            }
        }

        if hotkeys_changed && let Some(app) = self.app_handle.clone() {
            self.shortcut_errors = shell::sync_runtime_hotkeys(
                &app,
                &mut self.registered_hotkeys,
                &self.config.hotkeys,
            );
            self.recompute_global_recovery_entry();
        }
    }

    /// Flushes any pending debounced settings change immediately (e.g. when closing Settings).
    pub fn flush_pending_auto_save(&mut self) {
        if self.is_demo_scene || self.config_load_error.is_some() {
            return;
        }
        let candidate = self.build_candidate_config();
        if self.config_save_state == ConfigSaveState::Applying {
            let differs_from_in_flight = match &self.pending_config_op {
                Some(PendingConfigOp::Save {
                    candidate: in_flight,
                    ..
                }) => candidate != **in_flight,
                Some(PendingConfigOp::WebDavPull { .. }) => {
                    // During WebDavPull Applying, only mark pending if local drafts actually changed (P2-5).
                    candidate != self.last_observed_candidate || self.auto_save_due_at.is_some()
                }
                _ => self.auto_save_due_at.is_some(),
            };
            if differs_from_in_flight {
                self.auto_save_pending_after_apply = true;
            }
            return;
        }
        if self.last_failed_candidate.as_ref() == Some(&candidate)
            && self.auto_save_due_at.is_none()
        {
            return;
        }
        if self.auto_save_due_at.is_some() || candidate != self.last_observed_candidate {
            self.save_config();
        }
    }

    /// Synchronous best-effort persistence on app quit so valid debounced edits are never lost,
    /// while strictly refusing to persist candidates that failed backend validation, fail
    /// network/proxy preflight checks, or were never edited by the user.
    pub fn flush_pending_auto_save_on_quit(&mut self) {
        if self.is_demo_scene || self.config_load_error.is_some() {
            return;
        }
        let candidate = self.build_candidate_config();
        if self.last_failed_candidate.as_ref() == Some(&candidate) {
            return;
        }
        if self.config_save_state == ConfigSaveState::Failed
            && self.auto_save_due_at.is_none()
            && candidate == self.last_observed_candidate
        {
            return;
        }
        if self.quick_pref_disk_dirty
            && matches!(
                self.pending_config_op,
                Some(PendingConfigOp::Rollback { .. })
            )
            && self.config.validate().is_ok()
            && ConfigStore::save_atomic(&self.config_path, &self.config).is_ok()
        {
            self.quick_pref_disk_dirty = false;
        }
        let has_in_flight_save = matches!(
            self.pending_config_op,
            Some(PendingConfigOp::Save { .. } | PendingConfigOp::WebDavPull { .. })
        );
        let needs_save = has_in_flight_save
            || self.quick_pref_disk_dirty
            || self.auto_save_due_at.is_some()
            || candidate != self.last_observed_candidate;
        if needs_save
            && candidate.validate().is_ok()
            && slex_core::http::build_http_client(&candidate.network).is_ok()
            && ConfigStore::save_atomic(&self.config_path, &candidate).is_ok()
        {
            self.config = candidate.clone();
            self.last_observed_candidate = candidate;
            self.quick_pref_disk_dirty = false;
            self.auto_save_due_at = None;
            self.auto_save_pending_after_apply = false;
        }
    }

    pub fn apply_appearance_theme_idx(&mut self, idx: usize) {
        self.appearance_theme_idx = idx;
        self.theme_mode = match idx {
            1 => ThemeMode::Light,
            2 => ThemeMode::Dark,
            _ => ThemeMode::System,
        };
        self.sync_color_scheme();
    }

    pub fn toggle_provider_enabled(&mut self, provider_id: &str) {
        if self.is_demo_scene {
            if let Some(p) = self
                .providers
                .iter_mut()
                .find(|item| item.id == provider_id)
            {
                p.enabled = !p.enabled;
            }
            return;
        }
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再修改来源".into());
            return;
        }
        if let Some(d) = self
            .draft_translators
            .iter_mut()
            .find(|item| item.id == provider_id)
        {
            if !d.enabled
                && let TranslatorDraftKind::OpenAi {
                    base_url, model, ..
                } = &d.kind
                && (base_url.text.trim().is_empty() || model.text.trim().is_empty())
            {
                self.editing_translator_id = Some(provider_id.to_string());
                self.settings_notice =
                    Some("请先填写 Base URL 和模型名称后再启用此翻译来源".into());
                return;
            }
            d.enabled = !d.enabled;
            self.draft_revision = self.draft_revision.wrapping_add(1);
            self.settings_notice = None;
        }
    }

    /// Safely resolves a mutable `TextEdit` field for a provider by stable `provider_id`
    /// (never indexing by a stale render-time `usize`), falling back to `scratch_edit`.
    pub fn draft_edit_field_mut(&mut self, provider_id: &str, field: DraftField) -> &mut TextEdit {
        self.draft_revision = self.draft_revision.wrapping_add(1);
        if let Some(d) = self
            .draft_translators
            .iter_mut()
            .find(|item| item.id == provider_id)
        {
            return match field {
                DraftField::Name => &mut d.name,
                DraftField::EndpointOrUrl => match &mut d.kind {
                    TranslatorDraftKind::Google { endpoint }
                    | TranslatorDraftKind::DeepL { endpoint, .. } => endpoint,
                    TranslatorDraftKind::OpenAi { base_url, .. } => base_url,
                    TranslatorDraftKind::Mock { .. } => &mut d.name,
                },
                DraftField::ApiKey => match &mut d.kind {
                    TranslatorDraftKind::DeepL { api_key, .. }
                    | TranslatorDraftKind::OpenAi { api_key, .. } => api_key,
                    TranslatorDraftKind::Google { .. } | TranslatorDraftKind::Mock { .. } => {
                        &mut d.name
                    }
                },
                DraftField::Model => match &mut d.kind {
                    TranslatorDraftKind::OpenAi { model, .. } => model,
                    _ => &mut d.name,
                },
            };
        }
        &mut self.scratch_edit
    }

    pub fn toggle_draft_provider_flag(&mut self, provider_id: &str) {
        if self.config_save_state == ConfigSaveState::Applying {
            return;
        }
        if let Some(d) = self
            .draft_translators
            .iter_mut()
            .find(|item| item.id == provider_id)
        {
            match &mut d.kind {
                TranslatorDraftKind::DeepL { is_deeplx, .. } => *is_deeplx = !*is_deeplx,
                TranslatorDraftKind::OpenAi { stream, .. } => *stream = !*stream,
                TranslatorDraftKind::Google { .. } | TranslatorDraftKind::Mock { .. } => {}
            }
            self.draft_revision = self.draft_revision.wrapping_add(1);
        }
    }

    pub fn add_translator_from_preset(&mut self, preset: TranslatorPreset) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再添加来源".into());
            return;
        }
        let prefix = preset.id_prefix();
        let id = if self.draft_translators.iter().any(|d| d.id == prefix) {
            let mut idx = 2usize;
            loop {
                let candidate = format!("{prefix}_{idx}");
                if !self.draft_translators.iter().any(|d| d.id == candidate) {
                    break candidate;
                }
                idx += 1;
            }
        } else {
            prefix.to_string()
        };

        let base_name = preset.default_name();
        let display_name = if self
            .draft_translators
            .iter()
            .any(|d| d.name.text.trim() == base_name)
        {
            let mut idx = 2usize;
            loop {
                let candidate = format!("{base_name} #{idx}");
                if !self
                    .draft_translators
                    .iter()
                    .any(|d| d.name.text.trim() == candidate)
                {
                    break candidate;
                }
                idx += 1;
            }
        } else {
            base_name.to_string()
        };

        let default_sys = default_llm_system_prompt();
        let default_usr = default_llm_user_prompt();

        let (enabled, kind) = match preset {
            TranslatorPreset::OpenAiCustom => (
                false,
                TranslatorDraftKind::OpenAi {
                    base_url: TextEdit::new(""),
                    api_key: TextEdit::new(""),
                    model: TextEdit::new(""),
                    system_prompt: default_sys,
                    user_prompt_template: default_usr,
                    active_prompt_id: None,
                    temperature: 0.2,
                    stream: true,
                },
            ),
            TranslatorPreset::GoogleTranslate => (
                true,
                TranslatorDraftKind::Google {
                    endpoint: TextEdit::new("https://translate.googleapis.com/translate_a/single"),
                },
            ),
            TranslatorPreset::DeepL => (
                true,
                TranslatorDraftKind::DeepL {
                    endpoint: TextEdit::new("https://api-free.deepl.com/v2/translate"),
                    api_key: TextEdit::new(""),
                    is_deeplx: false,
                },
            ),
        };

        self.draft_translators.push(TranslatorDraft {
            id: id.clone(),
            name: TextEdit::new(&display_name),
            enabled,
            kind,
        });
        self.draft_revision = self.draft_revision.wrapping_add(1);
        self.editing_translator_id = Some(id);
        self.settings_dropdown = None;
        self.settings_notice = None;
    }

    pub fn add_deepl_provider(&mut self) {
        self.add_translator_from_preset(TranslatorPreset::DeepL);
    }

    pub fn toggle_ocr_engine_enabled(&mut self, engine_id: &str) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再修改 OCR 来源".into());
            return;
        }
        if let Some(d) = self
            .draft_ocr_engines
            .iter_mut()
            .find(|item| item.id == engine_id)
        {
            if !d.enabled {
                match &d.kind {
                    OcrDraftKind::VlmOpenAi {
                        base_url, model, ..
                    } if base_url.text.trim().is_empty() || model.text.trim().is_empty() => {
                        self.editing_ocr_engine_id = Some(engine_id.to_string());
                        self.settings_notice =
                            Some("请先填写 Base URL 和视觉模型后再启用此 OCR 来源".into());
                        return;
                    }
                    OcrDraftKind::PaddleOcrApi {
                        api_url,
                        token,
                        model,
                        ..
                    } => {
                        if let Err(err) = slex_core::ocr::paddle_api::validate_paddle_api_config(
                            &api_url.text,
                            !token.text.trim().is_empty(),
                            &model.text,
                        ) {
                            self.editing_ocr_engine_id = Some(engine_id.to_string());
                            self.settings_notice = Some(err.to_string());
                            return;
                        }
                    }
                    _ => {}
                }
            }
            d.enabled = !d.enabled;
            self.draft_revision = self.draft_revision.wrapping_add(1);
            self.settings_notice = None;
        }
    }

    pub fn ocr_draft_edit_field_mut(
        &mut self,
        engine_id: &str,
        field: OcrDraftField,
    ) -> &mut TextEdit {
        self.draft_revision = self.draft_revision.wrapping_add(1);
        if let Some(d) = self
            .draft_ocr_engines
            .iter_mut()
            .find(|item| item.id == engine_id)
        {
            return match field {
                OcrDraftField::Name => &mut d.name,
                OcrDraftField::BaseUrl => match &mut d.kind {
                    OcrDraftKind::VlmOpenAi { base_url, .. } => base_url,
                    _ => &mut d.name,
                },
                OcrDraftField::ApiKey => match &mut d.kind {
                    OcrDraftKind::VlmOpenAi { api_key, .. } => api_key,
                    _ => &mut d.name,
                },
                OcrDraftField::Model => match &mut d.kind {
                    OcrDraftKind::VlmOpenAi { model, .. } => model,
                    _ => &mut d.name,
                },
                OcrDraftField::Prompt => match &mut d.kind {
                    OcrDraftKind::VlmOpenAi { prompt, .. } => prompt,
                    _ => &mut d.name,
                },
                OcrDraftField::PaddleApiUrl => match &mut d.kind {
                    OcrDraftKind::PaddleOcrApi { api_url, .. } => api_url,
                    _ => &mut d.name,
                },
                OcrDraftField::PaddleToken => match &mut d.kind {
                    OcrDraftKind::PaddleOcrApi { token, .. } => token,
                    _ => &mut d.name,
                },
                OcrDraftField::PaddleModel => match &mut d.kind {
                    OcrDraftKind::PaddleOcrApi { model, .. } => model,
                    _ => &mut d.name,
                },
            };
        }
        &mut self.scratch_edit
    }

    pub fn set_ocr_draft_paddle_variant(
        &mut self,
        engine_id: &str,
        variant: PaddleOcrModelVariant,
    ) {
        if self.config_save_state == ConfigSaveState::Applying {
            return;
        }
        if let Some(d) = self
            .draft_ocr_engines
            .iter_mut()
            .find(|item| item.id == engine_id)
            && let OcrDraftKind::PaddleOcrLocal { variant: v, .. } = &mut d.kind
        {
            *v = variant;
            self.draft_revision = self.draft_revision.wrapping_add(1);
        }
        self.settings_dropdown = None;
    }

    pub fn set_ocr_draft_paddle_download_source(
        &mut self,
        engine_id: &str,
        source: ModelDownloadSource,
    ) {
        if self.config_save_state == ConfigSaveState::Applying {
            return;
        }
        if let Some(d) = self
            .draft_ocr_engines
            .iter_mut()
            .find(|item| item.id == engine_id)
            && let OcrDraftKind::PaddleOcrLocal {
                download_source: s, ..
            } = &mut d.kind
        {
            *s = source;
            self.draft_revision = self.draft_revision.wrapping_add(1);
        }
        self.settings_dropdown = None;
    }

    pub fn toggle_ocr_draft_paddle_api_flag(&mut self, engine_id: &str, flag: PaddleApiFlag) {
        if self.config_save_state == ConfigSaveState::Applying {
            return;
        }
        if let Some(d) = self
            .draft_ocr_engines
            .iter_mut()
            .find(|item| item.id == engine_id)
            && let OcrDraftKind::PaddleOcrApi {
                use_doc_orientation_classify,
                use_doc_unwarping,
                use_textline_orientation,
                ..
            } = &mut d.kind
        {
            match flag {
                PaddleApiFlag::DocOrientation => {
                    *use_doc_orientation_classify = !*use_doc_orientation_classify;
                }
                PaddleApiFlag::DocUnwarping => {
                    *use_doc_unwarping = !*use_doc_unwarping;
                }
                PaddleApiFlag::TextlineOrientation => {
                    *use_textline_orientation = !*use_textline_orientation;
                }
            }
            self.draft_revision = self.draft_revision.wrapping_add(1);
        }
    }

    pub fn set_ocr_draft_native_lang(&mut self, engine_id: &str, lang_idx: usize) {
        if self.config_save_state == ConfigSaveState::Applying {
            return;
        }
        if let Some(d) = self
            .draft_ocr_engines
            .iter_mut()
            .find(|item| item.id == engine_id)
            && let OcrDraftKind::SystemNative {
                language_hint_idx,
                custom_language_hint,
            } = &mut d.kind
        {
            *language_hint_idx = lang_idx;
            *custom_language_hint = None;
            self.draft_revision = self.draft_revision.wrapping_add(1);
        }
        self.settings_dropdown = None;
    }

    pub fn add_ocr_from_preset(&mut self, preset: OcrPreset) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再添加 OCR 来源".into());
            return;
        }
        let prefix = preset.id_prefix();
        let id = if self.draft_ocr_engines.iter().any(|d| d.id == prefix) {
            let mut idx = 2usize;
            loop {
                let candidate = format!("{prefix}_{idx}");
                if !self.draft_ocr_engines.iter().any(|d| d.id == candidate) {
                    break candidate;
                }
                idx += 1;
            }
        } else {
            prefix.to_string()
        };

        let base_name = preset.default_name();
        let display_name = if self
            .draft_ocr_engines
            .iter()
            .any(|d| d.name.text.trim() == base_name)
        {
            let mut idx = 2usize;
            loop {
                let candidate = format!("{base_name} #{idx}");
                if !self
                    .draft_ocr_engines
                    .iter()
                    .any(|d| d.name.text.trim() == candidate)
                {
                    break candidate;
                }
                idx += 1;
            }
        } else {
            base_name.to_string()
        };

        let prompt = default_vlm_ocr_prompt();
        let (enabled, kind) = match preset {
            OcrPreset::SystemNative => (
                true,
                OcrDraftKind::SystemNative {
                    language_hint_idx: 0,
                    custom_language_hint: None,
                },
            ),
            OcrPreset::PaddleOcrLocal => (
                true,
                OcrDraftKind::PaddleOcrLocal {
                    variant: PaddleOcrModelVariant::Small,
                    download_source: ModelDownloadSource::ModelScope,
                },
            ),
            OcrPreset::PaddleOcrApi => (
                false,
                OcrDraftKind::PaddleOcrApi {
                    api_url: TextEdit::new("https://paddleocr.aistudio-app.com/api/v2/ocr/jobs"),
                    token: TextEdit::new(""),
                    model: TextEdit::new("PP-OCRv5"),
                    use_doc_orientation_classify: false,
                    use_doc_unwarping: false,
                    use_textline_orientation: false,
                },
            ),
            OcrPreset::CustomVlm => (
                false,
                OcrDraftKind::VlmOpenAi {
                    base_url: TextEdit::new(""),
                    api_key: TextEdit::new(""),
                    model: TextEdit::new(""),
                    prompt: TextEdit::new(&prompt),
                    active_prompt_id: None,
                },
            ),
        };

        self.draft_ocr_engines.push(OcrEngineDraft {
            id: id.clone(),
            name: TextEdit::new(&display_name),
            enabled,
            kind,
        });
        self.draft_revision = self.draft_revision.wrapping_add(1);
        self.editing_ocr_engine_id = Some(id);
        self.settings_dropdown = None;
        self.settings_notice = None;
        if matches!(preset, OcrPreset::PaddleOcrLocal) {
            self.request_paddle_model_status();
        }
    }

    pub fn delete_draft_ocr_engine(&mut self, engine_id: &str) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再删除 OCR 来源".into());
            return;
        }
        if self.draft_ocr_engines.len() <= 1 {
            self.settings_notice = Some("至少需要保留一个 OCR 来源".into());
            return;
        }
        self.draft_ocr_engines.retain(|d| d.id != engine_id);
        self.draft_revision = self.draft_revision.wrapping_add(1);
        if self.editing_ocr_engine_id.as_deref() == Some(engine_id) {
            self.editing_ocr_engine_id = None;
        }
        if self.has_enable_prereq_notice() {
            self.settings_notice = None;
        }
    }

    pub fn move_draft_ocr_engine(&mut self, engine_id: &str, delta: isize) {
        if self.config_save_state == ConfigSaveState::Applying {
            return;
        }
        let Some(pos) = self
            .draft_ocr_engines
            .iter()
            .position(|d| d.id == engine_id)
        else {
            return;
        };
        let target = pos.checked_add_signed(delta);
        if let Some(new_pos) = target
            && new_pos < self.draft_ocr_engines.len()
        {
            self.draft_ocr_engines.swap(pos, new_pos);
            self.draft_revision = self.draft_revision.wrapping_add(1);
        }
    }

    pub fn delete_draft_provider(&mut self, provider_id: &str) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再删除来源".into());
            return;
        }
        if self.draft_translators.len() <= 1 {
            self.settings_notice = Some("至少需要保留一个翻译来源".into());
            return;
        }
        self.draft_translators.retain(|d| d.id != provider_id);
        self.draft_revision = self.draft_revision.wrapping_add(1);
        if self.editing_translator_id.as_deref() == Some(provider_id) {
            self.editing_translator_id = None;
        }
        if self.has_enable_prereq_notice() {
            self.settings_notice = None;
        }
    }

    pub fn move_draft_provider(&mut self, provider_id: &str, delta: isize) {
        if self.config_save_state == ConfigSaveState::Applying {
            return;
        }
        let Some(pos) = self
            .draft_translators
            .iter()
            .position(|d| d.id == provider_id)
        else {
            return;
        };
        let target = pos.checked_add_signed(delta);
        if let Some(new_pos) = target
            && new_pos < self.draft_translators.len()
        {
            self.draft_translators.swap(pos, new_pos);
            self.draft_revision = self.draft_revision.wrapping_add(1);
        }
    }

    pub fn translation_prompt_name(&self, prompt_id: Option<&str>) -> Option<&str> {
        let pid = prompt_id?;
        self.config
            .prompts
            .translation
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.name.as_str())
    }

    pub fn ocr_prompt_name(&self, prompt_id: Option<&str>) -> Option<&str> {
        let pid = prompt_id?;
        self.config
            .prompts
            .ocr
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.name.as_str())
    }

    pub fn add_translation_prompt_preset(&mut self) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再新建 Prompt 预设".into());
            return;
        }
        let mut idx = 1usize;
        let id = loop {
            let candidate = format!("trans_prompt_{idx}");
            let used_in_presets = self
                .draft_translation_prompts
                .iter()
                .any(|p| p.id == candidate);
            let used_in_refs = self.draft_translators.iter().any(|d| {
                matches!(
                    &d.kind,
                    TranslatorDraftKind::OpenAi {
                        active_prompt_id: Some(aid),
                        ..
                    } if aid == &candidate
                )
            }) || self.config.translators.iter().any(|t| {
                matches!(
                    &t.kind,
                    TranslatorKind::OpenAi {
                        active_prompt_id: Some(aid),
                        ..
                    } if aid == &candidate
                )
            });
            if !used_in_presets && !used_in_refs {
                break candidate;
            }
            idx += 1;
        };
        let mut name_idx = 1usize;
        let display_name = loop {
            let candidate = format!("自定义翻译 Prompt #{name_idx}");
            if !self
                .draft_translation_prompts
                .iter()
                .any(|p| p.name.text.trim() == candidate)
            {
                break candidate;
            }
            name_idx += 1;
        };
        self.draft_translation_prompts.push(TranslationPromptDraft {
            id: id.clone(),
            name: TextEdit::new(&display_name),
            system_prompt: TextEdit::new(default_llm_system_prompt()),
            user_prompt_template: TextEdit::new(default_llm_user_prompt()),
        });
        self.draft_revision = self.draft_revision.wrapping_add(1);
        self.editing_translation_prompt_id = Some(id);
        self.settings_dropdown = None;
        self.settings_notice = None;
    }

    pub fn delete_translation_prompt_preset(&mut self, preset_id: &str) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再删除 Prompt 预设".into());
            return;
        }
        self.draft_translation_prompts.retain(|p| p.id != preset_id);
        for d in &mut self.draft_translators {
            if let TranslatorDraftKind::OpenAi {
                active_prompt_id, ..
            } = &mut d.kind
                && active_prompt_id.as_deref() == Some(preset_id)
            {
                *active_prompt_id = None;
            }
        }
        if self.editing_translation_prompt_id.as_deref() == Some(preset_id) {
            self.editing_translation_prompt_id = None;
        }
        self.draft_revision = self.draft_revision.wrapping_add(1);
    }

    pub fn translation_prompt_field_mut(
        &mut self,
        preset_id: &str,
        field: TranslationPromptField,
    ) -> &mut TextEdit {
        self.draft_revision = self.draft_revision.wrapping_add(1);
        if let Some(p) = self
            .draft_translation_prompts
            .iter_mut()
            .find(|item| item.id == preset_id)
        {
            return match field {
                TranslationPromptField::Name => &mut p.name,
                TranslationPromptField::SystemPrompt => &mut p.system_prompt,
                TranslationPromptField::UserPromptTemplate => &mut p.user_prompt_template,
            };
        }
        &mut self.scratch_edit
    }

    pub fn add_ocr_prompt_preset(&mut self) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再新建 OCR Prompt 预设".into());
            return;
        }
        let mut idx = 1usize;
        let id = loop {
            let candidate = format!("ocr_prompt_{idx}");
            let used_in_presets = self.draft_ocr_prompts.iter().any(|p| p.id == candidate);
            let used_in_refs = self.draft_ocr_engines.iter().any(|d| {
                matches!(
                    &d.kind,
                    OcrDraftKind::VlmOpenAi {
                        active_prompt_id: Some(aid),
                        ..
                    } if aid == &candidate
                )
            }) || self.config.ocr.engines.iter().any(|e| {
                matches!(
                    &e.kind,
                    OcrBackendConfig::VlmOpenAi {
                        active_prompt_id: Some(aid),
                        ..
                    } if aid == &candidate
                )
            });
            if !used_in_presets && !used_in_refs {
                break candidate;
            }
            idx += 1;
        };
        let mut name_idx = 1usize;
        let display_name = loop {
            let candidate = format!("自定义 OCR Prompt #{name_idx}");
            if !self
                .draft_ocr_prompts
                .iter()
                .any(|p| p.name.text.trim() == candidate)
            {
                break candidate;
            }
            name_idx += 1;
        };
        self.draft_ocr_prompts.push(OcrPromptDraft {
            id: id.clone(),
            name: TextEdit::new(&display_name),
            prompt: TextEdit::new(default_vlm_ocr_prompt()),
        });
        self.draft_revision = self.draft_revision.wrapping_add(1);
        self.editing_ocr_prompt_id = Some(id);
        self.settings_dropdown = None;
        self.settings_notice = None;
    }

    pub fn delete_ocr_prompt_preset(&mut self, preset_id: &str) {
        if self.config_save_state == ConfigSaveState::Applying {
            self.settings_notice = Some("配置正在应用中，请稍后再删除 OCR Prompt 预设".into());
            return;
        }
        self.draft_ocr_prompts.retain(|p| p.id != preset_id);
        for d in &mut self.draft_ocr_engines {
            if let OcrDraftKind::VlmOpenAi {
                active_prompt_id, ..
            } = &mut d.kind
                && active_prompt_id.as_deref() == Some(preset_id)
            {
                *active_prompt_id = None;
            }
        }
        if self.editing_ocr_prompt_id.as_deref() == Some(preset_id) {
            self.editing_ocr_prompt_id = None;
        }
        self.draft_revision = self.draft_revision.wrapping_add(1);
    }

    pub fn ocr_prompt_field_mut(
        &mut self,
        preset_id: &str,
        field: OcrPromptField,
    ) -> &mut TextEdit {
        self.draft_revision = self.draft_revision.wrapping_add(1);
        if let Some(p) = self
            .draft_ocr_prompts
            .iter_mut()
            .find(|item| item.id == preset_id)
        {
            return match field {
                OcrPromptField::Name => &mut p.name,
                OcrPromptField::Prompt => &mut p.prompt,
            };
        }
        &mut self.scratch_edit
    }

    pub fn set_translator_draft_prompt(&mut self, provider_id: &str, prompt_id: Option<String>) {
        self.settings_dropdown = None;
        if self.is_demo_scene {
            if let Some(d) = self
                .draft_translators
                .iter_mut()
                .find(|item| item.id == provider_id)
                && let TranslatorDraftKind::OpenAi {
                    active_prompt_id, ..
                } = &mut d.kind
            {
                active_prompt_id.clone_from(&prompt_id);
            }
            if let Some(p) = self.providers.iter_mut().find(|p| p.id == provider_id) {
                p.active_prompt_id = prompt_id;
            }
            return;
        }
        // If this source is a newly-added draft not yet committed to `self.config`,
        // keep the prompt selection in the draft so normal Settings auto-save commits them together (M1).
        let committed_exists = self
            .config
            .translators
            .iter()
            .any(|t| t.id == provider_id && matches!(t.kind, TranslatorKind::OpenAi { .. }));
        if !committed_exists {
            if let Some(d) = self
                .draft_translators
                .iter_mut()
                .find(|item| item.id == provider_id)
                && let TranslatorDraftKind::OpenAi {
                    active_prompt_id, ..
                } = &mut d.kind
            {
                *active_prompt_id = prompt_id;
                self.draft_revision = self.draft_revision.wrapping_add(1);
            }
            return;
        }
        self.enqueue_prompt_change(
            PromptChangeTarget::Translator(provider_id.to_string()),
            prompt_id,
            NoticeTarget::Settings,
            true,
        );
    }

    pub fn set_ocr_draft_prompt(&mut self, engine_id: &str, prompt_id: Option<String>) {
        self.settings_dropdown = None;
        if self.is_demo_scene {
            if let Some(d) = self
                .draft_ocr_engines
                .iter_mut()
                .find(|item| item.id == engine_id)
                && let OcrDraftKind::VlmOpenAi {
                    active_prompt_id, ..
                } = &mut d.kind
            {
                active_prompt_id.clone_from(&prompt_id);
            }
            if let Some(e) = self.ocr_engines.iter_mut().find(|e| e.id == engine_id) {
                e.active_prompt_id = prompt_id;
            }
            return;
        }
        let committed_exists = self
            .config
            .ocr
            .engines
            .iter()
            .any(|e| e.id == engine_id && matches!(e.kind, OcrBackendConfig::VlmOpenAi { .. }));
        if !committed_exists {
            if let Some(d) = self
                .draft_ocr_engines
                .iter_mut()
                .find(|item| item.id == engine_id)
                && let OcrDraftKind::VlmOpenAi {
                    active_prompt_id, ..
                } = &mut d.kind
            {
                *active_prompt_id = prompt_id;
                self.draft_revision = self.draft_revision.wrapping_add(1);
            }
            return;
        }
        self.enqueue_prompt_change(
            PromptChangeTarget::OcrEngine(engine_id.to_string()),
            prompt_id,
            NoticeTarget::Settings,
            true,
        );
    }

    /// Switches the active prompt of an LLM translator from the Mini window dropdown.
    /// Commits ONLY that provider's `active_prompt_id` transactionally (without implicitly saving
    /// unrelated Settings drafts), coalesces same-source rapid A->B->C switches while preserving
    /// cross-source switches, and refreshes ONLY that provider after the config transaction succeeds.
    pub fn select_translator_prompt_quick(&mut self, provider_id: &str, prompt_id: Option<&str>) {
        self.mini_prompt_dropdown_provider_id = None;
        let prompt_owned = prompt_id.map(str::to_string);
        if self.is_demo_scene {
            if let Some(p) = self.providers.iter_mut().find(|p| p.id == provider_id) {
                p.active_prompt_id = prompt_owned;
            }
            return;
        }
        self.enqueue_prompt_change(
            PromptChangeTarget::Translator(provider_id.to_string()),
            prompt_owned,
            NoticeTarget::Mini,
            false,
        );
    }

    /// Switches the active prompt of a VLM OCR engine from the OCR panel dropdown.
    /// Commits ONLY that engine's `active_prompt_id` transactionally (without implicitly saving
    /// unrelated Settings drafts), coalesces same-source rapid A->B->C switches while preserving
    /// cross-source switches, and re-runs OCR ONLY for that engine after the config transaction succeeds.
    pub fn select_ocr_engine_prompt_quick(&mut self, engine_id: &str, prompt_id: Option<&str>) {
        self.ocr_prompt_dropdown_engine_id = None;
        let prompt_owned = prompt_id.map(str::to_string);
        if self.is_demo_scene {
            if let Some(e) = self.ocr_engines.iter_mut().find(|e| e.id == engine_id) {
                e.active_prompt_id = prompt_owned;
            }
            return;
        }
        self.enqueue_prompt_change(
            PromptChangeTarget::OcrEngine(engine_id.to_string()),
            prompt_owned,
            NoticeTarget::Ocr,
            false,
        );
    }

    fn set_notice_for_target(&mut self, target: NoticeTarget, msg: Option<String>) {
        match target {
            NoticeTarget::Mini => self.mini_notice = msg,
            NoticeTarget::Ocr => self.ocr_notice = msg,
            NoticeTarget::Settings => self.settings_notice = msg,
        }
    }

    const fn prompt_notice_source_mut(
        &mut self,
        target: NoticeTarget,
    ) -> &mut Option<(PromptChangeTarget, String)> {
        match target {
            NoticeTarget::Mini => &mut self.mini_prompt_notice_source,
            NoticeTarget::Ocr => &mut self.ocr_prompt_notice_source,
            NoticeTarget::Settings => &mut self.settings_prompt_notice_source,
        }
    }

    fn set_prompt_error_notice(
        &mut self,
        notice_target: NoticeTarget,
        source: &PromptChangeTarget,
        msg: String,
    ) {
        *self.prompt_notice_source_mut(notice_target) = Some((source.clone(), msg.clone()));
        self.set_notice_for_target(notice_target, Some(msg));
    }

    fn clear_prompt_notice_if_owned(
        &mut self,
        notice_target: NoticeTarget,
        source: &PromptChangeTarget,
    ) {
        let current_text = match notice_target {
            NoticeTarget::Mini => self.mini_notice.as_deref(),
            NoticeTarget::Ocr => self.ocr_notice.as_deref(),
            NoticeTarget::Settings => self.settings_notice.as_deref(),
        };
        let owned_matches = match notice_target {
            NoticeTarget::Mini => self.mini_prompt_notice_source.as_ref(),
            NoticeTarget::Ocr => self.ocr_prompt_notice_source.as_ref(),
            NoticeTarget::Settings => self.settings_prompt_notice_source.as_ref(),
        }
        .is_some_and(|(src, recorded_msg)| {
            src == source && current_text == Some(recorded_msg.as_str())
        });
        if owned_matches {
            *self.prompt_notice_source_mut(notice_target) = None;
            if notice_target != NoticeTarget::Settings || !self.has_enable_prereq_notice() {
                self.set_notice_for_target(notice_target, None);
            }
        }
    }

    fn defer_prompt_refresh(
        &mut self,
        target: PromptChangeTarget,
        captured_request_id: Option<RequestId>,
        captured_image_seq: u64,
    ) {
        if let Some(existing) = self
            .deferred_prompt_refreshes
            .iter_mut()
            .find(|r| r.target == target)
        {
            existing.captured_request_id = captured_request_id;
            existing.captured_image_seq = captured_image_seq;
        } else {
            self.deferred_prompt_refreshes.push(DeferredPromptRefresh {
                target,
                captured_request_id,
                captured_image_seq,
            });
        }
    }

    fn clear_deferred_prompt_refresh(&mut self, target: &PromptChangeTarget) {
        self.deferred_prompt_refreshes
            .retain(|r| &r.target != target);
    }

    fn dispatch_deferred_prompt_refresh_if_no_queued(&mut self, target: &PromptChangeTarget) {
        if self
            .queued_prompt_changes
            .iter()
            .any(|q| &q.target == target)
        {
            return;
        }
        if let Some(pos) = self
            .deferred_prompt_refreshes
            .iter()
            .position(|r| &r.target == target)
        {
            let deferred = self.deferred_prompt_refreshes.remove(pos);
            self.dispatch_prompt_refresh(
                &deferred.target,
                deferred.captured_request_id,
                deferred.captured_image_seq,
                true,
            );
        }
    }

    fn cancel_queued_prompt_changes_after_rollback_failure(&mut self) {
        let queued = std::mem::take(&mut self.queued_prompt_changes);
        self.deferred_prompt_refreshes.clear();
        for q in queued {
            self.set_prompt_error_notice(
                q.notice_target,
                &q.target,
                "此前配置回滚失败，已取消排队中的 Prompt 切换，请修复配置后重试".into(),
            );
        }
    }

    fn committed_prompt_id_for_target(&self, target: &PromptChangeTarget) -> Option<String> {
        match target {
            PromptChangeTarget::Translator(pid) => self
                .config
                .translators
                .iter()
                .find(|t| t.id == *pid)
                .and_then(|t| match &t.kind {
                    TranslatorKind::OpenAi {
                        active_prompt_id, ..
                    } => active_prompt_id.clone(),
                    _ => None,
                }),
            PromptChangeTarget::OcrEngine(eid) => self
                .config
                .ocr
                .engines
                .iter()
                .find(|e| e.id == *eid)
                .and_then(|e| match &e.kind {
                    OcrBackendConfig::VlmOpenAi {
                        active_prompt_id, ..
                    } => active_prompt_id.clone(),
                    _ => None,
                }),
        }
    }

    fn enqueue_prompt_change(
        &mut self,
        target: PromptChangeTarget,
        prompt_id: Option<String>,
        notice_target: NoticeTarget,
        from_settings: bool,
    ) {
        if self.config_load_error.is_some() {
            self.set_prompt_error_notice(
                notice_target,
                &target,
                "原始配置文件加载失败，无法保存 Prompt 切换".into(),
            );
            return;
        }
        if self.config_rollback_failed {
            self.set_prompt_error_notice(
                notice_target,
                &target,
                "此前配置回滚失败，请先在设置中恢复配置后再切换 Prompt".into(),
            );
            return;
        }

        let has_in_flight_same = self
            .in_flight_prompt_tx
            .as_ref()
            .is_some_and(|tx| tx.target == target);
        let has_queued_same = self
            .queued_prompt_changes
            .iter()
            .any(|q| q.target == target);

        if !has_in_flight_same
            && !has_queued_same
            && self.pending_config_op.is_none()
            && self.committed_prompt_id_for_target(&target) == prompt_id
        {
            return;
        }

        self.clear_prompt_notice_if_owned(notice_target, &target);

        // Coalesce rapid A -> B -> C switches for the SAME target while preserving
        // independent queued switches for OTHER sources/types.
        if let Some(existing) = self
            .queued_prompt_changes
            .iter_mut()
            .find(|q| q.target == target)
        {
            existing.prompt_id = prompt_id;
            existing.notice_target = notice_target;
            existing.from_settings = from_settings;
        } else {
            self.queued_prompt_changes.push(QueuedPromptChange {
                target,
                prompt_id,
                notice_target,
                from_settings,
            });
        }

        self.flush_queued_prompt_changes();
    }

    fn build_scoped_prompt_candidate(&self, change: &QueuedPromptChange) -> Option<AppConfig> {
        let mut candidate = self.config.clone();
        match &change.target {
            PromptChangeTarget::Translator(pid) => {
                // Only Settings switches may merge an unsaved draft preset; Mini/OCR quick
                // switches strictly use committed presets (H2).
                if change.from_settings
                    && let Some(preset_id) = change.prompt_id.as_deref()
                    && let Some(draft_preset) = self
                        .draft_translation_prompts
                        .iter()
                        .find(|p| p.id == preset_id)
                {
                    let cfg_preset = draft_preset.to_config();
                    if let Some(existing) = candidate
                        .prompts
                        .translation
                        .iter_mut()
                        .find(|p| p.id == preset_id)
                    {
                        *existing = cfg_preset;
                    } else {
                        candidate.prompts.translation.push(cfg_preset);
                    }
                }
                let t = candidate.translators.iter_mut().find(|t| t.id == *pid)?;
                let TranslatorKind::OpenAi {
                    active_prompt_id, ..
                } = &mut t.kind
                else {
                    return None;
                };
                active_prompt_id.clone_from(&change.prompt_id);
            }
            PromptChangeTarget::OcrEngine(eid) => {
                if change.from_settings
                    && let Some(preset_id) = change.prompt_id.as_deref()
                    && let Some(draft_preset) =
                        self.draft_ocr_prompts.iter().find(|p| p.id == preset_id)
                {
                    let cfg_preset = draft_preset.to_config();
                    if let Some(existing) =
                        candidate.prompts.ocr.iter_mut().find(|p| p.id == preset_id)
                    {
                        *existing = cfg_preset;
                    } else {
                        candidate.prompts.ocr.push(cfg_preset);
                    }
                }
                let e = candidate.ocr.engines.iter_mut().find(|e| e.id == *eid)?;
                let OcrBackendConfig::VlmOpenAi {
                    active_prompt_id, ..
                } = &mut e.kind
                else {
                    return None;
                };
                active_prompt_id.clone_from(&change.prompt_id);
            }
        }
        Some(candidate)
    }

    /// Always syncs a committed prompt ID back to the matching draft so a subsequent
    /// failure of a coalesced switch can never leave the draft stale (H1).
    fn sync_target_prompt_id_to_draft(
        &mut self,
        target: &PromptChangeTarget,
        committed_prompt_id: Option<&str>,
    ) {
        let owned = committed_prompt_id.map(str::to_string);
        match target {
            PromptChangeTarget::Translator(pid) => {
                if let Some(d) = self.draft_translators.iter_mut().find(|d| d.id == *pid)
                    && let TranslatorDraftKind::OpenAi {
                        active_prompt_id, ..
                    } = &mut d.kind
                {
                    *active_prompt_id = owned;
                }
            }
            PromptChangeTarget::OcrEngine(eid) => {
                if let Some(d) = self.draft_ocr_engines.iter_mut().find(|d| d.id == *eid)
                    && let OcrDraftKind::VlmOpenAi {
                        active_prompt_id, ..
                    } = &mut d.kind
                {
                    *active_prompt_id = owned;
                }
            }
        }
    }

    fn flush_queued_prompt_changes(&mut self) {
        while !self.is_demo_scene
            && self.config_save_state != ConfigSaveState::Applying
            && !self.config_rollback_failed
            && !self.queued_prompt_changes.is_empty()
        {
            let change = self.queued_prompt_changes.remove(0);
            let Some(candidate) = self.build_scoped_prompt_candidate(&change) else {
                self.set_prompt_error_notice(
                    change.notice_target,
                    &change.target,
                    "目标 LLM 来源尚未保存或已移除，无法切换 Prompt".into(),
                );
                self.dispatch_deferred_prompt_refresh_if_no_queued(&change.target);
                continue;
            };
            if let Err(e) = candidate.validate() {
                let msg = format!("Prompt 切换配置校验失败：{e}");
                self.set_prompt_error_notice(change.notice_target, &change.target, msg);
                self.dispatch_deferred_prompt_refresh_if_no_queued(&change.target);
                continue;
            }

            let captured_request_id = self.active_request_id;
            let captured_image_seq = self.ocr_session.image_seq;

            if self.backend.is_some() {
                let tx_id = self.alloc_config_tx_id();
                self.in_flight_prompt_tx = Some(InFlightPromptTx {
                    tx_id,
                    target: change.target.clone(),
                    prompt_id: change.prompt_id,
                    notice_target: change.notice_target,
                    captured_request_id,
                    captured_image_seq,
                });
                self.pending_config_op = Some(PendingConfigOp::Save {
                    tx_id,
                    candidate: Box::new(candidate.clone()),
                });
                self.config_save_state = ConfigSaveState::Applying;
                if !self.send_backend_cmd_to(
                    BackendCommand::UpdateConfigWithTx {
                        tx_id,
                        config: Box::new(candidate),
                    },
                    change.notice_target,
                ) {
                    self.pending_config_op = None;
                    self.in_flight_prompt_tx = None;
                    self.config_save_state = ConfigSaveState::Failed;
                    let recorded_msg = match change.notice_target {
                        NoticeTarget::Mini => self.mini_notice.clone(),
                        NoticeTarget::Ocr => self.ocr_notice.clone(),
                        NoticeTarget::Settings => self.settings_notice.clone(),
                    };
                    if let Some(msg) = recorded_msg {
                        *self.prompt_notice_source_mut(change.notice_target) =
                            Some((change.target.clone(), msg));
                    }
                    self.dispatch_deferred_prompt_refresh_if_no_queued(&change.target);
                    continue;
                }
                return;
            }

            match ConfigStore::save_atomic(&self.config_path, &candidate) {
                Ok(()) => {
                    self.sync_target_prompt_id_to_draft(
                        &change.target,
                        change.prompt_id.as_deref(),
                    );
                    self.apply_committed_config(candidate, false);
                    self.config_save_state = ConfigSaveState::Saved;
                    self.saved_clear_at = Some(self.clock_now + 1.4);
                    self.clear_prompt_notice_if_owned(change.notice_target, &change.target);
                    let has_newer_same_target = self
                        .queued_prompt_changes
                        .iter()
                        .any(|q| q.target == change.target);
                    if has_newer_same_target {
                        self.defer_prompt_refresh(
                            change.target,
                            captured_request_id,
                            captured_image_seq,
                        );
                    } else {
                        self.clear_deferred_prompt_refresh(&change.target);
                        self.dispatch_prompt_refresh(
                            &change.target,
                            captured_request_id,
                            captured_image_seq,
                            false,
                        );
                    }
                }
                Err(e) => {
                    self.config_save_state = ConfigSaveState::Failed;
                    self.set_prompt_error_notice(
                        change.notice_target,
                        &change.target,
                        format!("保存配置失败：{e}"),
                    );
                    self.dispatch_deferred_prompt_refresh_if_no_queued(&change.target);
                }
            }
        }
    }

    fn dispatch_prompt_refresh(
        &mut self,
        target: &PromptChangeTarget,
        captured_request_id: Option<RequestId>,
        captured_image_seq: u64,
        preserve_existing_notice: bool,
    ) {
        match target {
            PromptChangeTarget::Translator(provider_id) => {
                if let Some(request_id) = captured_request_id
                    && self.active_request_id == Some(request_id)
                    && !self.source_input.text.trim().is_empty()
                {
                    let retry_seq = {
                        self.next_retry_seq = self.next_retry_seq.wrapping_add(1).max(1);
                        self.next_retry_seq
                    };
                    if let Some(p) = self
                        .providers
                        .iter_mut()
                        .find(|p| p.id == *provider_id && p.enabled)
                    {
                        let next_min = AttemptId(
                            p.min_expected_attempt_id
                                .into_iter()
                                .chain(p.active_attempt_id)
                                .map(|a| a.0)
                                .max()
                                .unwrap_or(1)
                                .saturating_add(1),
                        );
                        p.error = None;
                        p.translation.clear();
                        p.completed = false;
                        p.latency_ms = None;
                        p.from_cache = false;
                        p.streaming = true;
                        p.min_expected_attempt_id = Some(next_min);
                        p.pending_retry_seq = Some(retry_seq);
                        self.translation_phase = TranslationPhase::Streaming;
                        if !preserve_existing_notice {
                            self.clear_prompt_notice_if_owned(NoticeTarget::Mini, target);
                        }
                        let saved_notice = preserve_existing_notice.then(|| {
                            (
                                self.mini_notice.clone(),
                                self.mini_prompt_notice_source.clone(),
                            )
                        });
                        if !self.send_backend_cmd_to(
                            BackendCommand::RetryProvider {
                                request_id,
                                provider_id: provider_id.clone(),
                                bypass_cache: false,
                                retry_seq,
                            },
                            NoticeTarget::Mini,
                        ) {
                            let send_err = self.mini_notice.clone();
                            if let Some((prev_msg, prev_owner)) = saved_notice
                                && prev_msg.is_some()
                            {
                                self.mini_notice = prev_msg;
                                self.mini_prompt_notice_source = prev_owner;
                            }
                            if let Some(p) =
                                self.providers.iter_mut().find(|p| p.id == *provider_id)
                            {
                                p.streaming = false;
                                p.min_expected_attempt_id = None;
                                p.pending_retry_seq = None;
                                p.error = send_err;
                            }
                            self.recompute_translation_phase();
                        }
                    }
                }
            }
            PromptChangeTarget::OcrEngine(engine_id) => {
                if self.ocr_session.image_seq == captured_image_seq
                    && self.active_ocr_engine().is_some_and(|e| e.id == *engine_id)
                    && let Some(img) = self.ocr_session.last_image.clone()
                {
                    if !preserve_existing_notice {
                        self.clear_prompt_notice_if_owned(NoticeTarget::Ocr, target);
                    }
                    let saved_notice = preserve_existing_notice.then(|| {
                        (
                            self.ocr_notice.clone(),
                            self.ocr_prompt_notice_source.clone(),
                        )
                    });
                    let mode = if self.ocr_auto_translate {
                        OcrMode::TranslateAndShow
                    } else {
                        OcrMode::SilentCopyToClipboard
                    };
                    self.rerun_ocr_for_active_engine_inner(img, mode, false, false);
                    if let Some((prev_msg, prev_owner)) = saved_notice
                        && prev_msg.is_some()
                    {
                        self.ocr_notice = prev_msg;
                        self.ocr_prompt_notice_source = prev_owner;
                    }
                }
            }
        }
    }

    fn build_candidate_config(&self) -> AppConfig {
        let mut cfg = self.config.clone();
        cfg.language.default_source = self.general_source_lang.clone();
        cfg.language.default_target = self.general_target_lang.clone();
        cfg.text_clean.merge_line_breaks = self.ocr_merge_lines;
        cfg.ocr.default_mode = if self.ocr_auto_translate {
            OcrMode::TranslateAndShow
        } else {
            OcrMode::SilentCopyToClipboard
        };
        cfg.ocr.output_view = match self.ocr_mode {
            OcrOutputMode::Original => OcrOutputView::Original,
            OcrOutputMode::Translated => OcrOutputView::Translated,
        };
        cfg.ocr.render_markdown = self.ocr_render_markdown;
        if self.ocr_lang_dirty {
            cfg.ocr.preferred_language = self.current_ocr_language_hint();
        }
        cfg.ocr.engines = self
            .draft_ocr_engines
            .iter()
            .map(OcrEngineDraft::to_config)
            .collect();
        if let Some(pref) = cfg.ocr.default_engine_id.as_deref()
            && !cfg.ocr.engines.iter().any(|e| e.enabled && e.id == pref)
        {
            cfg.ocr.default_engine_id = None;
        }
        cfg.network.proxy_mode = match self.proxy_mode_idx {
            1 => ProxyMode::Direct,
            2 => ProxyMode::Custom,
            _ => ProxyMode::System,
        };
        cfg.network.proxy_url = match self.proxy_mode_idx {
            2 => {
                let trimmed = self.proxy_url_edit.text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            1 => self.config.network.proxy_url.clone(),
            _ => None,
        };
        cfg.translators = self
            .draft_translators
            .iter()
            .map(TranslatorDraft::to_config)
            .collect();
        cfg.prompts = PromptConfig {
            translation: self
                .draft_translation_prompts
                .iter()
                .map(TranslationPromptDraft::to_config)
                .collect(),
            ocr: self
                .draft_ocr_prompts
                .iter()
                .map(OcrPromptDraft::to_config)
                .collect(),
        };
        cfg.hotkeys.translate_input = self.hk_input_edit.text.trim().to_string();
        cfg.hotkeys.translate_selection = self.hk_selection_edit.text.trim().to_string();
        cfg.hotkeys.ocr_translate = self.hk_ocr_edit.text.trim().to_string();
        cfg.hotkeys.ocr_silent_copy = self.hk_ocr_silent_edit.text.trim().to_string();
        cfg.hotkeys.disable_in_fullscreen = self.disable_hotkeys_in_fullscreen;

        cfg.ui.theme = match self.appearance_theme_idx {
            1 => ThemePreference::Light,
            2 => ThemePreference::Dark,
            _ => ThemePreference::System,
        };
        if self.ui_font_dirty {
            cfg.ui.font_size = idx_to_font_size(self.font_size_idx);
        }
        if self.ui_width_dirty {
            cfg.ui.mini_width = idx_to_mini_width(self.mini_width_idx);
        }
        if self.ui_opacity_dirty {
            cfg.ui.window_opacity_pct = idx_to_opacity_pct(self.window_opacity_idx);
        }
        cfg.ui.default_pinned = self.default_window_pinned;
        cfg.ui.auto_copy_result = self.auto_copy_result;
        cfg.ui.auto_hide_on_blur = self.auto_hide_on_blur;
        cfg.ui.log_level = idx_to_log_level(self.log_level_idx);
        cfg.cache.enabled = self.cache_enabled;
        if self.cache_ttl_dirty {
            cfg.cache.ttl_hours = idx_to_cache_ttl(self.cache_ttl_idx);
        }
        let remote_path_trimmed = self.webdav_remote_path_edit.text.trim();
        cfg.webdav = WebDavConfig {
            enabled: self.webdav_enabled,
            server_url: self.webdav_server_url_edit.text.trim().to_string(),
            username: self.webdav_username_edit.text.trim().to_string(),
            password: self.webdav_password_edit.text.clone(),
            remote_path: if remote_path_trimmed.is_empty() {
                default_webdav_remote_path()
            } else {
                remote_path_trimmed.to_string()
            },
            auto_upload_on_change: self.webdav_auto_upload,
            auto_pull_on_startup: self.webdav_auto_pull,
        };
        cfg.ui.mini_window = self.saved_mini_placement;
        cfg.ui.ocr_window = self.saved_ocr_placement;
        cfg.ui.settings_window = self.saved_settings_placement;
        if let Some(pref) = cfg.ui.active_translator_id.as_deref()
            && !cfg.translators.iter().any(|t| t.enabled && t.id == pref)
        {
            cfg.ui.active_translator_id = None;
        }
        cfg
    }

    /// Atomically persists an explicit quick-selection change to `config.toml` without touching
    /// unrelated `None` fields, disturbing unsaved Settings drafts, or overwriting corrupt configs.
    fn persist_quick_preference_update(&mut self, mutate: impl FnOnce(&mut AppConfig)) {
        if self.is_demo_scene || self.config_load_error.is_some() {
            return;
        }

        let prev_sync_hash = syncable_config_hash(&self.config).ok();
        mutate(&mut self.config);
        self.last_observed_candidate
            .ui
            .active_translator_id
            .clone_from(&self.config.ui.active_translator_id);
        self.last_observed_candidate
            .ui
            .mini_source_lang
            .clone_from(&self.config.ui.mini_source_lang);
        self.last_observed_candidate
            .ui
            .mini_target_lang
            .clone_from(&self.config.ui.mini_target_lang);
        self.last_observed_candidate
            .ocr
            .default_engine_id
            .clone_from(&self.config.ocr.default_engine_id);
        self.last_observed_candidate
            .ocr
            .preferred_language
            .clone_from(&self.config.ocr.preferred_language);
        self.last_observed_candidate.ocr.output_view = self.config.ocr.output_view;

        if self.pending_config_op.is_some() {
            self.draft_revision = self.draft_revision.wrapping_add(1);
            self.quick_pref_disk_dirty = true;
            self.auto_save_pending_after_apply = true;
            return;
        }
        if self.config.validate().is_ok()
            && ConfigStore::save_atomic(&self.config_path, &self.config).is_ok()
        {
            self.quick_pref_disk_dirty = false;
            let committed = self.config.clone();
            self.maybe_schedule_auto_upload(&committed, prev_sync_hash.as_deref());
        }
    }

    /// Records a window's latest desktop position/size in memory and schedules a debounced
    /// disk write without triggering a backend config reload or UI redraw.
    pub fn record_window_placement(
        &mut self,
        slot: WindowSlot,
        saved: SavedWindowPlacement,
        tx: &mut Tx,
    ) {
        if self.is_demo_scene {
            return;
        }
        let persisted = if slot == WindowSlot::Mini {
            let scale = if saved.scale.is_finite() && saved.scale > 0.0 {
                saved.scale
            } else {
                1.0
            };
            #[allow(clippy::cast_possible_truncation)]
            let logical_w = ((f64::from(saved.width) / scale) as f32).max(windows::MINI_MIN_SIZE.0);
            self.mini_logical_width = logical_w;
            let in_programmatic_resize = self
                .mini_resize_ignore_until
                .is_some_and(|until| Instant::now() < until);
            if self.should_show_mini_lower_panel() && !in_programmatic_resize {
                #[allow(clippy::cast_possible_truncation)]
                let logical_h =
                    ((f64::from(saved.height) / scale) as f32).max(windows::MINI_MIN_SIZE.1);
                self.mini_expanded_height_logical = logical_h;
                saved
            } else {
                let mut adjusted = saved;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let expanded_phys_h = (f64::from(
                    self.mini_expanded_height_logical
                        .max(windows::MINI_MIN_SIZE.1),
                ) * scale)
                    .ceil()
                    .max(1.0) as u32;
                adjusted.height = expanded_phys_h;
                adjusted
            }
        } else {
            saved
        };

        let target = match slot {
            WindowSlot::Mini => &mut self.saved_mini_placement,
            WindowSlot::Ocr => &mut self.saved_ocr_placement,
            WindowSlot::Settings => &mut self.saved_settings_placement,
        };
        if *target == Some(persisted) {
            return;
        }
        *target = Some(persisted);
        match slot {
            WindowSlot::Mini => {
                self.config.ui.mini_window = Some(persisted);
                self.last_observed_candidate.ui.mini_window = Some(persisted);
            }
            WindowSlot::Ocr => {
                self.config.ui.ocr_window = Some(persisted);
                self.last_observed_candidate.ui.ocr_window = Some(persisted);
            }
            WindowSlot::Settings => {
                self.config.ui.settings_window = Some(persisted);
                self.last_observed_candidate.ui.settings_window = Some(persisted);
            }
        }
        if self.config_load_error.is_none() {
            self.placement_save_due_at = Some(self.clock_now + PLACEMENT_SAVE_DEBOUNCE_SECS);
            tx.wake_after(Duration::from_millis(550));
        }
    }

    /// Writes pending window placement changes atomically to `config.toml` without disturbing
    /// unsaved Settings drafts or overwriting a corrupt config file.
    pub fn flush_window_placements_to_disk(&mut self) {
        if self.is_demo_scene || self.config_load_error.is_some() {
            self.placement_save_due_at = None;
            return;
        }
        if self.placement_save_due_at.is_none() {
            return;
        }
        if matches!(
            self.pending_config_op,
            Some(PendingConfigOp::Save { .. } | PendingConfigOp::WebDavPull { .. })
        ) {
            return;
        }
        self.config.ui.mini_window = self.saved_mini_placement;
        self.config.ui.ocr_window = self.saved_ocr_placement;
        self.config.ui.settings_window = self.saved_settings_placement;
        if self.config.validate().is_ok()
            && ConfigStore::save_atomic(&self.config_path, &self.config).is_ok()
        {
            self.placement_save_due_at = None;
        }
    }

    pub fn apply_backend_event(&mut self, ev: BackendEvent) -> bool {
        match ev {
            BackendEvent::TranslationStarted {
                request_id,
                client_seq,
                slot,
                providers,
                ..
            } => {
                // Strictly isolate OCR-initiated translation by explicit OperationSlot + client_seq.
                if slot == OperationSlot::Ocr {
                    if !self.ocr_session.running
                        || client_seq != self.ocr_submit_seq
                        || self.ocr_session.request_id != Some(request_id)
                    {
                        return false;
                    }
                    let chosen_id = self
                        .ocr_translation_provider_id
                        .as_ref()
                        .filter(|id| providers.iter().any(|d| d.id == **id))
                        .cloned()
                        .or_else(|| {
                            self.active_provider_id
                                .as_ref()
                                .filter(|id| providers.iter().any(|d| d.id == **id))
                                .cloned()
                        })
                        .or_else(|| providers.first().map(|d| d.id.clone()));
                    self.ocr_session.translation_provider_id = chosen_id;
                    if let Some(tid) = self.ocr_session.target_engine_id.as_deref()
                        && let Some(eng) = self.ocr_engines.iter_mut().find(|e| e.id == tid)
                    {
                        eng.translated_text.clear();
                        eng.translations = providers
                            .iter()
                            .map(|d| OcrTranslationResult {
                                provider_id: d.id.clone(),
                                provider_name: d.name.clone(),
                                text: String::new(),
                                error: None,
                                streaming: true,
                                completed: false,
                                from_cache: false,
                            })
                            .collect();
                    }
                    if self.ocr_mode == OcrOutputMode::Translated
                        && self.active_ocr_engine_is_translation_target()
                    {
                        self.sync_ocr_result_edit_from_active();
                    }
                    return true;
                }

                // Strictly validate Mini generation via client_seq (immune to same-text resubmits
                // and stale queued completions).
                if client_seq != self.mini_submit_seq
                    || !matches!(self.translation_phase, TranslationPhase::Submitting)
                {
                    return false;
                }

                self.active_request_id = Some(request_id);
                self.translation_phase = TranslationPhase::Streaming;

                for p in &mut self.providers {
                    p.translation.clear();
                    p.streaming = false;
                    p.completed = false;
                    p.error = None;
                    p.latency_ms = None;
                    p.from_cache = false;
                }

                let mut dispatched_ids = Vec::with_capacity(providers.len());
                for desc in providers {
                    dispatched_ids.push(desc.id.clone());
                    if let Some(item) = self.providers.iter_mut().find(|p| p.id == desc.id) {
                        item.streaming = true;
                        item.completed = false;
                        item.error = None;
                        item.from_cache = false;
                        item.active_attempt_id = None;
                        item.min_expected_attempt_id = None;
                        item.pending_retry_seq = None;
                        item.translation.clear();
                    } else {
                        self.providers.push(ProviderItem {
                            id: desc.id,
                            name: desc.name,
                            group: SourceGroup::Engine,
                            enabled: true,
                            meta: "动态配置来源".into(),
                            active_prompt_id: None,
                            config_fingerprint: None,
                            active_attempt_id: None,
                            min_expected_attempt_id: None,
                            pending_retry_seq: None,
                            translation: String::new(),
                            streaming: true,
                            completed: false,
                            error: None,
                            latency_ms: None,
                            from_cache: false,
                        });
                    }
                }

                if let Some(first_id) = dispatched_ids.first() {
                    let active_dispatched = self
                        .active_provider_id
                        .as_ref()
                        .is_some_and(|id| dispatched_ids.contains(id));
                    if !active_dispatched {
                        self.active_provider_id = Some(first_id.clone());
                    }
                }
                true
            }
            BackendEvent::ProviderStarted {
                request_id,
                provider_id,
                attempt_id,
            } => {
                if self.active_request_id == Some(request_id)
                    && let Some(item) = self.providers.iter_mut().find(|p| p.id == provider_id)
                {
                    if item
                        .min_expected_attempt_id
                        .is_some_and(|min_id| attempt_id < min_id)
                    {
                        return false;
                    }
                    if item.active_attempt_id.is_some_and(|cur| attempt_id < cur) {
                        return false;
                    }
                    item.active_attempt_id = Some(attempt_id);
                    item.min_expected_attempt_id = None;
                    item.pending_retry_seq = None;
                    item.streaming = true;
                    item.completed = false;
                    item.error = None;
                    item.translation.clear();
                    item.latency_ms = None;
                    item.from_cache = false;
                    return true;
                }
                false
            }
            BackendEvent::ProviderDelta {
                request_id,
                provider_id,
                attempt_id,
                delta,
            } => {
                if self.ocr_session.running && self.ocr_session.request_id == Some(request_id) {
                    let active_pid = self.active_ocr_translation_provider_id();
                    let is_active = active_pid.as_deref() == Some(provider_id.as_str());
                    let fallback_name = self
                        .providers
                        .iter()
                        .find(|p| p.id == provider_id)
                        .map_or_else(|| provider_id.clone(), |p| p.name.clone());
                    let updated = self
                        .ocr_session
                        .target_engine_id
                        .as_deref()
                        .is_some_and(|tid| {
                            self.ocr_engines
                                .iter_mut()
                                .find(|e| e.id == tid)
                                .is_some_and(|eng| {
                                    if let Some(tr) = eng
                                        .translations
                                        .iter_mut()
                                        .find(|t| t.provider_id == provider_id)
                                    {
                                        tr.text.push_str(&delta);
                                        tr.streaming = true;
                                        tr.error = None;
                                    } else {
                                        eng.translations.push(OcrTranslationResult {
                                            provider_id: provider_id.clone(),
                                            provider_name: fallback_name,
                                            text: delta.clone(),
                                            error: None,
                                            streaming: true,
                                            completed: false,
                                            from_cache: false,
                                        });
                                    }
                                    if is_active {
                                        eng.translated_text.push_str(&delta);
                                    }
                                    true
                                })
                        });
                    let changed = updated && is_active;
                    if changed
                        && self.ocr_mode == OcrOutputMode::Translated
                        && self.active_ocr_engine_is_translation_target()
                    {
                        self.sync_ocr_result_edit_from_active();
                    }
                    return changed;
                }
                if self.active_request_id == Some(request_id) {
                    return self
                        .providers
                        .iter_mut()
                        .find(|p| p.id == provider_id)
                        .is_some_and(|item| {
                            if item
                                .min_expected_attempt_id
                                .is_some_and(|min_id| attempt_id < min_id)
                                || item.active_attempt_id.is_some_and(|cur| attempt_id != cur)
                            {
                                return false;
                            }
                            item.active_attempt_id = Some(attempt_id);
                            item.min_expected_attempt_id = None;
                            item.translation.push_str(&delta);
                            true
                        });
                }
                false
            }
            BackendEvent::ProviderCompleted {
                request_id,
                provider_id,
                attempt_id,
                full_text,
                latency_ms,
                from_cache,
            } => {
                if self.ocr_session.running && self.ocr_session.request_id == Some(request_id) {
                    let active_pid = self.active_ocr_translation_provider_id();
                    let is_active = active_pid.as_deref() == Some(provider_id.as_str());
                    let fallback_name = self
                        .providers
                        .iter()
                        .find(|p| p.id == provider_id)
                        .map_or_else(|| provider_id.clone(), |p| p.name.clone());
                    let changed = self
                        .ocr_session
                        .target_engine_id
                        .as_deref()
                        .is_some_and(|tid| {
                            self.ocr_engines
                                .iter_mut()
                                .find(|e| e.id == tid)
                                .is_some_and(|eng| {
                                    if let Some(tr) = eng
                                        .translations
                                        .iter_mut()
                                        .find(|t| t.provider_id == provider_id)
                                    {
                                        tr.text.clone_from(&full_text);
                                        tr.streaming = false;
                                        tr.completed = true;
                                        tr.from_cache = from_cache;
                                        tr.error = None;
                                    } else {
                                        eng.translations.push(OcrTranslationResult {
                                            provider_id: provider_id.clone(),
                                            provider_name: fallback_name,
                                            text: full_text.clone(),
                                            error: None,
                                            streaming: false,
                                            completed: true,
                                            from_cache,
                                        });
                                    }
                                    if is_active {
                                        eng.translated_text = full_text;
                                    }
                                    true
                                })
                        });
                    if changed
                        && self.ocr_mode == OcrOutputMode::Translated
                        && self.active_ocr_engine_is_translation_target()
                    {
                        self.sync_ocr_result_edit_from_active();
                    }
                    return changed;
                }
                if self.active_request_id == Some(request_id) {
                    return self
                        .providers
                        .iter_mut()
                        .find(|p| p.id == provider_id)
                        .is_some_and(|item| {
                            if item
                                .min_expected_attempt_id
                                .is_some_and(|min_id| attempt_id < min_id)
                                || item.active_attempt_id.is_some_and(|cur| attempt_id != cur)
                            {
                                return false;
                            }
                            item.active_attempt_id = Some(attempt_id);
                            item.min_expected_attempt_id = None;
                            item.pending_retry_seq = None;
                            item.translation = full_text;
                            item.streaming = false;
                            item.completed = true;
                            item.error = None;
                            item.latency_ms = Some(latency_ms);
                            item.from_cache = from_cache;
                            true
                        });
                }
                false
            }
            BackendEvent::ProviderFailed {
                request_id,
                provider_id,
                attempt_id,
                error,
                retry_seq,
            } => {
                if self.ocr_session.running && self.ocr_session.request_id == Some(request_id) {
                    let active_pid = self.active_ocr_translation_provider_id();
                    let is_active = active_pid.as_deref() == Some(provider_id.as_str());
                    let fallback_name = self
                        .providers
                        .iter()
                        .find(|p| p.id == provider_id)
                        .map_or_else(|| provider_id.clone(), |p| p.name.clone());
                    let formatted_err = format!("OCR 译文失败：{error}");
                    let changed = self
                        .ocr_session
                        .target_engine_id
                        .as_deref()
                        .is_some_and(|tid| {
                            self.ocr_engines
                                .iter_mut()
                                .find(|e| e.id == tid)
                                .is_some_and(|eng| {
                                    if let Some(tr) = eng
                                        .translations
                                        .iter_mut()
                                        .find(|t| t.provider_id == provider_id)
                                    {
                                        tr.streaming = false;
                                        tr.completed = false;
                                        tr.error = Some(formatted_err);
                                    } else {
                                        eng.translations.push(OcrTranslationResult {
                                            provider_id: provider_id.clone(),
                                            provider_name: fallback_name,
                                            text: String::new(),
                                            error: Some(formatted_err),
                                            streaming: false,
                                            completed: false,
                                            from_cache: false,
                                        });
                                    }
                                    if is_active {
                                        eng.translated_text.clear();
                                    }
                                    true
                                })
                        });
                    if changed
                        && self.ocr_mode == OcrOutputMode::Translated
                        && self.active_ocr_engine_is_translation_target()
                    {
                        self.sync_ocr_result_edit_from_active();
                    }
                    return changed;
                }
                if self.active_request_id == Some(request_id)
                    && let Some(item) = self.providers.iter_mut().find(|p| p.id == provider_id)
                {
                    let is_scheduler_reject = attempt_id == AttemptId(0);
                    if is_scheduler_reject {
                        // Strict isolation: only accept a scheduler rejection that matches an active
                        // pending retry_seq so stale or unsequenced rejections never cancel a newer retry (M2).
                        if item.pending_retry_seq.is_none() || item.pending_retry_seq != retry_seq {
                            return false;
                        }
                        item.min_expected_attempt_id = None;
                        item.pending_retry_seq = None;
                    } else {
                        if item
                            .min_expected_attempt_id
                            .is_some_and(|min_id| attempt_id < min_id)
                            || item.active_attempt_id.is_some_and(|cur| attempt_id != cur)
                        {
                            return false;
                        }
                        item.min_expected_attempt_id = None;
                        item.pending_retry_seq = None;
                        item.active_attempt_id = Some(attempt_id);
                    }
                    item.streaming = false;
                    item.completed = false;
                    item.error = Some(error);
                    self.recompute_translation_phase();
                    return true;
                }
                false
            }
            BackendEvent::TranslationFinished { request_id } => {
                if self.ocr_session.running && self.ocr_session.request_id == Some(request_id) {
                    self.ocr_session.running = false;
                    self.ocr_session.ocr_recognizing = false;
                    if let Some(tid) = self.ocr_session.target_engine_id.as_deref()
                        && let Some(eng) = self.ocr_engines.iter_mut().find(|e| e.id == tid)
                    {
                        for tr in &mut eng.translations {
                            tr.streaming = false;
                        }
                    }
                    if self.ocr_mode == OcrOutputMode::Translated
                        && self.active_ocr_engine_is_translation_target()
                    {
                        self.sync_ocr_result_edit_from_active();
                    }
                    return true;
                }
                if self.active_request_id != Some(request_id) {
                    return false;
                }
                let mut any_ok = false;
                let mut any_err = false;
                for p in &mut self.providers {
                    p.streaming = false;
                    if p.completed && !p.translation.is_empty() && p.error.is_none() {
                        any_ok = true;
                    }
                    if p.error.is_some() {
                        any_err = true;
                    }
                }
                self.translation_phase = if any_ok {
                    TranslationPhase::Completed
                } else if any_err {
                    TranslationPhase::Failed
                } else {
                    TranslationPhase::Idle
                };
                if any_ok
                    && self.auto_copy_result
                    && let Some(text) = self.copyable_mini_text()
                {
                    let _ = self.platform.clipboard.write_text(&text);
                }
                true
            }
            BackendEvent::OcrStarted {
                request_id,
                client_seq,
                engine_id,
                ..
            } => {
                if !self.ocr_session.running || client_seq != self.ocr_submit_seq {
                    return false;
                }
                self.ocr_session.request_id = Some(request_id);
                self.ocr_session.ocr_recognizing = true;
                if !engine_id.is_empty() {
                    self.ocr_session.target_engine_id = Some(engine_id);
                }
                self.ocr_session.error = None;
                true
            }
            BackendEvent::OcrCodesDetected {
                request_id,
                client_seq,
                codes,
            } => {
                if codes.is_empty()
                    || !self.ocr_session.running
                    || !self.ocr_session.ocr_recognizing
                    || client_seq != self.ocr_submit_seq
                    || (self.ocr_session.request_id.is_some()
                        && self.ocr_session.request_id != Some(request_id))
                {
                    return false;
                }
                self.ocr_session.request_id = Some(request_id);
                if self.ocr_session.detected_codes != codes {
                    self.ocr_session.detected_codes = codes;
                    self.ocr_session.hovered_code_idx = None;
                    self.ocr_session.selected_code_idx = None;
                    self.ocr_session.code_copied_action = None;
                    self.ocr_session.code_copied_clear_at = None;
                    return true;
                }
                false
            }
            BackendEvent::OcrCompleted {
                request_id,
                client_seq,
                engine_id,
                text,
                codes,
                latency_ms,
                mode,
                from_cache,
            } => {
                // Reject late OCR completions if generation mismatches or OCR was cancelled.
                if !self.ocr_session.running
                    || client_seq != self.ocr_submit_seq
                    || (self.ocr_session.request_id.is_some()
                        && self.ocr_session.request_id != Some(request_id))
                {
                    return false;
                }
                self.ocr_session.request_id = Some(request_id);
                self.ocr_session.ocr_recognizing = false;
                self.ocr_session.error = None;
                // Preserve previously detected codes for the same screenshot if a repeat scan returns empty.
                let should_update_codes =
                    !codes.is_empty() || self.ocr_session.detected_codes.is_empty();
                if should_update_codes && self.ocr_session.detected_codes != codes {
                    self.ocr_session.detected_codes = codes;
                    self.ocr_session.hovered_code_idx = None;
                    self.ocr_session.selected_code_idx = None;
                    self.ocr_session.code_copied_action = None;
                    self.ocr_session.code_copied_clear_at = None;
                }
                let resolved_id = if engine_id.is_empty() {
                    self.ocr_session.target_engine_id.clone()
                } else {
                    self.ocr_session.target_engine_id = Some(engine_id.clone());
                    Some(engine_id)
                };
                let current_image_seq = self.ocr_session.image_seq;
                let completed_lang_hint = self.ocr_session.target_lang_hint.clone();
                let expected_fp = self.ocr_session.target_engine_fingerprint.clone();
                if let Some(tid) = resolved_id.as_deref()
                    && let Some(eng) = self.ocr_engines.iter_mut().find(|e| e.id == tid)
                    && expected_fp
                        .as_deref()
                        .is_none_or(|fp| fp == eng.config_fingerprint)
                {
                    eng.recognized_text.clone_from(&text);
                    eng.recognized_for_image_seq = Some(current_image_seq);
                    eng.recognized_lang_hint = completed_lang_hint;
                    eng.ocr_from_cache = from_cache;
                    eng.ocr_latency_ms = Some(latency_ms);
                    eng.error = None;
                }
                if self.ocr_mode == OcrOutputMode::Original
                    && resolved_id.as_deref() == self.active_ocr_engine().map(|e| e.id.as_str())
                {
                    self.sync_ocr_result_edit_from_active();
                }
                if text.trim().is_empty() {
                    self.ocr_session.running = false;
                    if self.ocr_session.detected_codes.is_empty() {
                        self.ocr_notice = Some("未在选区中识别到文字".into());
                        return true;
                    }
                    self.ocr_notice = None;
                    if mode == OcrMode::SilentCopyToClipboard {
                        let joined = self
                            .ocr_session
                            .detected_codes
                            .iter()
                            .map(|c| c.content.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        match self.write_ocr_clipboard_text(&joined) {
                            Ok(()) => {
                                self.ocr_copied_feedback = true;
                                self.ocr_copied_clear_at = Some(self.clock_now + 1.4);
                            }
                            Err(e) => {
                                self.ocr_copied_feedback = false;
                                self.ocr_copied_clear_at = None;
                                self.ocr_notice = Some(format!("静默复制识别码失败：{e}"));
                            }
                        }
                    }
                    return true;
                }
                match mode {
                    OcrMode::SilentCopyToClipboard => {
                        self.ocr_session.running = false;
                        match self.platform.clipboard.write_text(&text) {
                            Ok(()) => {
                                self.ocr_copied_feedback = true;
                                self.ocr_copied_clear_at = Some(self.clock_now + 1.4);
                            }
                            Err(e) => {
                                self.ocr_copied_feedback = false;
                                self.ocr_copied_clear_at = None;
                                self.ocr_notice = Some(format!("静默复制 OCR 文本失败：{e}"));
                            }
                        }
                    }
                    OcrMode::TranslateAndShow => {
                        // Drive lifecycle strictly from the request's actual `mode`, not mutable UI toggles:
                        // keep `ocr_session.running = true` until `TranslationFinished` completes,
                        // and preserve the user's last chosen Original/Translated output view.
                    }
                }
                true
            }
            BackendEvent::OcrFailed {
                request_id,
                client_seq,
                engine_id,
                codes,
                mode,
                error,
            } => {
                if !self.ocr_session.running
                    || client_seq != self.ocr_submit_seq
                    || (self.ocr_session.request_id.is_some()
                        && self.ocr_session.request_id != Some(request_id))
                {
                    return false;
                }
                self.ocr_session.running = false;
                self.ocr_session.ocr_recognizing = false;
                self.ocr_session.error = Some(error.clone());
                if !codes.is_empty() && self.ocr_session.detected_codes != codes {
                    self.ocr_session.detected_codes = codes;
                    self.ocr_session.hovered_code_idx = None;
                    self.ocr_session.selected_code_idx = None;
                    self.ocr_session.code_copied_action = None;
                    self.ocr_session.code_copied_clear_at = None;
                }
                let mut clip_failure: Option<String> = None;
                if mode == OcrMode::SilentCopyToClipboard
                    && !self.ocr_session.detected_codes.is_empty()
                {
                    let joined = self
                        .ocr_session
                        .detected_codes
                        .iter()
                        .map(|c| c.content.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    match self.write_ocr_clipboard_text(&joined) {
                        Ok(()) => {
                            self.ocr_copied_feedback = true;
                            self.ocr_copied_clear_at = Some(self.clock_now + 1.4);
                        }
                        Err(clip_err) => {
                            self.ocr_copied_feedback = false;
                            self.ocr_copied_clear_at = None;
                            clip_failure = Some(clip_err);
                        }
                    }
                }
                let resolved_id = if engine_id.is_empty() {
                    self.ocr_session.target_engine_id.clone()
                } else {
                    Some(engine_id)
                };
                if let Some(tid) = resolved_id.as_deref()
                    && let Some(eng) = self.ocr_engines.iter_mut().find(|e| e.id == tid)
                {
                    eng.error = Some(error.clone());
                }
                if resolved_id.as_deref() == self.active_ocr_engine().map(|e| e.id.as_str()) {
                    self.sync_ocr_result_edit_from_active();
                }
                self.ocr_notice = Some(clip_failure.map_or_else(
                    || format!("OCR 识别失败：{error}"),
                    |clip_err| format!("OCR 识别失败：{error}；静默复制识别码失败：{clip_err}"),
                ));
                true
            }
            BackendEvent::ConfigUpdated { tx_id } => {
                let Some(pending) = &self.pending_config_op else {
                    return false;
                };
                if tx_id != pending.tx_id() {
                    return false;
                }
                let Some(op) = self.pending_config_op.take() else {
                    return false;
                };
                match op {
                    PendingConfigOp::Save { mut candidate, .. } => {
                        // Preserve any quick-preference updates made while Save was in flight (P1-2).
                        if self.quick_pref_disk_dirty {
                            candidate
                                .ui
                                .mini_source_lang
                                .clone_from(&self.config.ui.mini_source_lang);
                            candidate
                                .ui
                                .mini_target_lang
                                .clone_from(&self.config.ui.mini_target_lang);
                            candidate
                                .ocr
                                .preferred_language
                                .clone_from(&self.config.ocr.preferred_language);
                            candidate.ocr.output_view = self.config.ocr.output_view;
                            if let Some(pref) = self.config.ui.active_translator_id.as_deref()
                                && candidate
                                    .translators
                                    .iter()
                                    .any(|t| t.enabled && t.id == pref)
                            {
                                candidate.ui.active_translator_id = Some(pref.to_string());
                            }
                            if let Some(pref) = self.config.ocr.default_engine_id.as_deref()
                                && candidate
                                    .ocr
                                    .engines
                                    .iter()
                                    .any(|e| e.enabled && e.id == pref)
                            {
                                candidate.ocr.default_engine_id = Some(pref.to_string());
                            }
                        }
                        match ConfigStore::save_atomic(&self.config_path, &candidate) {
                            Ok(()) => {
                                let had_quick_pref =
                                    std::mem::take(&mut self.quick_pref_disk_dirty);
                                let committed_prompt_tx = self
                                    .in_flight_prompt_tx
                                    .take()
                                    .filter(|tx| tx.tx_id == tx_id);
                                if let Some(tx) = &committed_prompt_tx {
                                    self.sync_target_prompt_id_to_draft(
                                        &tx.target,
                                        tx.prompt_id.as_deref(),
                                    );
                                }
                                self.apply_committed_config(*candidate, false);
                                if had_quick_pref {
                                    // `self.config` already held the quick preference in memory before
                                    // commit, so check against `last_synced_state` (prev = None) (P1-2).
                                    let committed = self.config.clone();
                                    self.maybe_schedule_auto_upload(&committed, None);
                                }
                                self.config_save_state = ConfigSaveState::Saved;
                                self.saved_clear_at = Some(self.clock_now + 1.4);
                                if let Some(tx) = committed_prompt_tx {
                                    self.clear_prompt_notice_if_owned(tx.notice_target, &tx.target);
                                    let has_newer_same_target = self
                                        .queued_prompt_changes
                                        .iter()
                                        .any(|q| q.target == tx.target);
                                    if has_newer_same_target {
                                        self.defer_prompt_refresh(
                                            tx.target,
                                            tx.captured_request_id,
                                            tx.captured_image_seq,
                                        );
                                    } else {
                                        self.clear_deferred_prompt_refresh(&tx.target);
                                        self.dispatch_prompt_refresh(
                                            &tx.target,
                                            tx.captured_request_id,
                                            tx.captured_image_seq,
                                            false,
                                        );
                                    }
                                } else if !self.has_enable_prereq_notice() {
                                    self.settings_notice = None;
                                }
                                self.flush_queued_prompt_changes();
                            }
                            Err(e) => {
                                let disk_error = e.to_string();
                                let prompt_rollback_notice = self
                                    .in_flight_prompt_tx
                                    .take()
                                    .filter(|tx| tx.tx_id == tx_id)
                                    .map(|tx| (tx.notice_target, tx.target));
                                if let Some((nt, src)) = &prompt_rollback_notice {
                                    self.set_prompt_error_notice(
                                        *nt,
                                        src,
                                        format!("保存配置失败，正在回滚：{disk_error}"),
                                    );
                                }
                                let rollback_tx_id = self.alloc_config_tx_id();
                                // Initiate confirmed backend rollback to still-committed `self.config`.
                                self.pending_config_op = Some(PendingConfigOp::Rollback {
                                    tx_id: rollback_tx_id,
                                    disk_error: disk_error.clone(),
                                    webdav_pull_target_fp: None,
                                    prompt_rollback_notice: prompt_rollback_notice.clone(),
                                    is_conflict: false,
                                });
                                self.config_save_state = ConfigSaveState::Applying;
                                if self.send_backend_cmd_to(
                                    BackendCommand::UpdateConfigWithTx {
                                        tx_id: rollback_tx_id,
                                        config: Box::new(self.config.clone()),
                                    },
                                    NoticeTarget::Settings,
                                ) {
                                    if prompt_rollback_notice.is_none() {
                                        self.settings_notice = Some(format!(
                                            "写入磁盘失败，正在回滚运行时配置：{disk_error}"
                                        ));
                                    }
                                } else {
                                    self.pending_config_op = None;
                                    self.config_save_state = ConfigSaveState::Failed;
                                    self.mark_config_rollback_failed();
                                    if let Some((nt, src)) = &prompt_rollback_notice {
                                        self.set_prompt_error_notice(
                                            *nt,
                                            src,
                                            format!("写入磁盘失败且回滚命令发送失败：{disk_error}"),
                                        );
                                    }
                                    self.settings_notice = Some(format!(
                                        "写入磁盘失败且回滚命令发送失败：{disk_error}"
                                    ));
                                }
                            }
                        }
                    }
                    PendingConfigOp::WebDavPull {
                        candidate,
                        synced_hash,
                        target,
                        target_fp,
                        is_startup,
                        pull_snapshot,
                        ..
                    } => {
                        let target_still_matches =
                            self.webdav_enabled && self.current_webdav_fingerprint() == target_fp;
                        // Re-check for local edits OR WebDAV target/enable changes during Applying (P0-01, P1-5).
                        let current_candidate = self.build_candidate_config();
                        let local_changed_during_apply = !target_still_matches
                            || pull_snapshot.as_ref().is_some_and(|snap| {
                                let cur_cand_hash = syncable_config_hash(&current_candidate).ok();
                                cur_cand_hash != snap.base_candidate_hash
                                    || self.draft_revision != snap.base_draft_revision
                                    || self.auto_save_due_at.is_some()
                                    || self.auto_save_pending_after_apply
                            });
                        if local_changed_during_apply {
                            let rollback_tx_id = self.alloc_config_tx_id();
                            let reason = if target_still_matches {
                                "拉取应用期间检测到本地配置已修改，已保留本地草稿并回滚"
                            } else {
                                "拉取应用期间同步目标已变更或关闭，已取消应用并回滚"
                            }
                            .to_string();
                            self.pending_config_op = Some(PendingConfigOp::Rollback {
                                tx_id: rollback_tx_id,
                                disk_error: reason.clone(),
                                webdav_pull_target_fp: Some(target_fp),
                                prompt_rollback_notice: None,
                                is_conflict: true,
                            });
                            self.config_save_state = ConfigSaveState::Applying;
                            if self.send_backend_cmd_to(
                                BackendCommand::UpdateConfigWithTx {
                                    tx_id: rollback_tx_id,
                                    config: Box::new(self.config.clone()),
                                },
                                NoticeTarget::Settings,
                            ) {
                                if target_still_matches {
                                    self.webdav_status_is_error = true;
                                    self.webdav_status_text = Some(reason);
                                }
                            } else {
                                self.pending_config_op = None;
                                self.config_save_state = ConfigSaveState::Failed;
                                self.mark_config_rollback_failed();
                                self.clear_active_webdav_op();
                                if target_still_matches {
                                    self.webdav_status_is_error = true;
                                    self.webdav_status_text =
                                        Some("拉取冲突且后端回滚发送失败".into());
                                }
                            }
                            return true;
                        }

                        match ConfigStore::save_atomic(&self.config_path, &candidate) {
                            Ok(()) => {
                                self.quick_pref_disk_dirty = false;
                                self.apply_committed_config(*candidate, true);
                                self.config_save_state = ConfigSaveState::Saved;
                                self.saved_clear_at = Some(self.clock_now + 1.4);
                                if !self.has_enable_prereq_notice() {
                                    self.settings_notice = None;
                                }
                                self.clear_active_webdav_op();
                                // Only attribute synced state & status to current target if unchanged (P2-03).
                                if target_still_matches && self.webdav_enabled {
                                    self.clear_webdav_target_conflicted(&target);
                                    self.last_synced_state = Some((target, synced_hash));
                                    self.webdav_status_is_error = false;
                                    self.webdav_status_text = Some(if is_startup {
                                        "启动时已从 WebDAV 拉取并应用最新配置".into()
                                    } else {
                                        "已从 WebDAV 拉取并应用配置".into()
                                    });
                                } else {
                                    self.last_synced_state = None;
                                    self.webdav_status_is_error = false;
                                    self.webdav_status_text = None;
                                }
                                self.drain_pending_auto_upload();
                                self.flush_queued_prompt_changes();
                            }
                            Err(e) => {
                                let disk_error = e.to_string();
                                let rollback_tx_id = self.alloc_config_tx_id();
                                self.pending_config_op = Some(PendingConfigOp::Rollback {
                                    tx_id: rollback_tx_id,
                                    disk_error: disk_error.clone(),
                                    webdav_pull_target_fp: Some(target_fp),
                                    prompt_rollback_notice: None,
                                    is_conflict: false,
                                });
                                self.config_save_state = ConfigSaveState::Applying;
                                if self.send_backend_cmd_to(
                                    BackendCommand::UpdateConfigWithTx {
                                        tx_id: rollback_tx_id,
                                        config: Box::new(self.config.clone()),
                                    },
                                    NoticeTarget::Settings,
                                ) {
                                    if target_still_matches {
                                        self.webdav_status_is_error = true;
                                        self.webdav_status_text = Some(format!(
                                            "拉取配置写入磁盘失败，正在回滚：{disk_error}"
                                        ));
                                    }
                                    self.settings_notice = Some(format!(
                                        "写入磁盘失败，正在回滚运行时配置：{disk_error}"
                                    ));
                                } else {
                                    self.pending_config_op = None;
                                    self.config_save_state = ConfigSaveState::Failed;
                                    self.mark_config_rollback_failed();
                                    self.clear_active_webdav_op();
                                    if target_still_matches {
                                        self.webdav_status_is_error = true;
                                        self.webdav_status_text = Some(format!(
                                            "拉取配置写入磁盘失败且回滚发送失败：{disk_error}"
                                        ));
                                    }
                                    self.settings_notice = Some(format!(
                                        "写入磁盘失败且回滚命令发送失败：{disk_error}"
                                    ));
                                }
                            }
                        }
                    }
                    PendingConfigOp::Rollback {
                        disk_error,
                        webdav_pull_target_fp,
                        prompt_rollback_notice,
                        is_conflict,
                        ..
                    } => {
                        self.config_rollback_failed = false;
                        let target_still_matches = webdav_pull_target_fp
                            .as_ref()
                            .is_some_and(|orig_fp| self.current_webdav_fingerprint() == *orig_fp);
                        if webdav_pull_target_fp.is_some() {
                            self.clear_active_webdav_op();
                            if target_still_matches {
                                self.webdav_status_is_error = true;
                                self.webdav_status_text = Some(if is_conflict {
                                    disk_error.clone()
                                } else {
                                    format!("拉取配置未应用，已回滚至原配置：{disk_error}")
                                });
                            } else {
                                self.webdav_status_is_error = false;
                                self.webdav_status_text = None;
                            }
                        }
                        // Persist any quick-preference update made while Applying/Rollback was in flight.
                        // Whenever a WebDAV pull rolled back (conflict OR disk-write failure), record
                        // that target as conflicted even if password/enabled changed during Applying (P1-3).
                        if let Some(orig_fp) = webdav_pull_target_fp {
                            self.mark_webdav_target_conflicted(orig_fp.1);
                            self.pending_auto_upload_config = None;
                            self.flush_quick_pref_disk_dirty(false);
                        } else {
                            self.flush_quick_pref_disk_dirty(true);
                            self.drain_pending_auto_upload();
                        }
                        if is_conflict || self.build_candidate_config() == self.config {
                            self.config_save_state = ConfigSaveState::Idle;
                            if prompt_rollback_notice.is_none() {
                                self.settings_notice = None;
                            }
                            self.last_failed_candidate = None;
                            self.auto_save_pending_after_apply = false;
                            if self.build_candidate_config() == self.config {
                                self.auto_save_due_at = None;
                            } else if self.auto_save_due_at.is_none() {
                                self.auto_save_due_at = Some(self.clock_now + 0.10);
                            }
                        } else {
                            self.config_save_state = ConfigSaveState::Failed;
                            if prompt_rollback_notice.is_none() {
                                self.settings_notice = Some(format!(
                                    "写入磁盘失败，后端已确认回滚至原配置：{disk_error}"
                                ));
                            }
                            if self.auto_save_pending_after_apply
                                || self.draft_revision != self.saving_draft_revision
                            {
                                self.auto_save_pending_after_apply = false;
                                if self.auto_save_due_at.is_none() {
                                    self.auto_save_due_at = Some(self.clock_now + 0.10);
                                }
                            }
                        }
                        if let Some((nt, src)) = prompt_rollback_notice {
                            self.set_prompt_error_notice(
                                nt,
                                &src,
                                format!("保存配置失败，已回滚至原 Prompt：{disk_error}"),
                            );
                            self.dispatch_deferred_prompt_refresh_if_no_queued(&src);
                        }
                        self.flush_queued_prompt_changes();
                    }
                }
                true
            }
            BackendEvent::ConfigUpdateFailed { tx_id, error } => {
                let Some(pending) = &self.pending_config_op else {
                    return false;
                };
                if tx_id != pending.tx_id() {
                    return false;
                }
                let op = self.pending_config_op.take();
                if let Some(tx) = self
                    .in_flight_prompt_tx
                    .take()
                    .filter(|tx| tx.tx_id == tx_id)
                {
                    self.flush_quick_pref_disk_dirty(true);
                    self.config_save_state = ConfigSaveState::Failed;
                    self.set_prompt_error_notice(
                        tx.notice_target,
                        &tx.target,
                        format!("Prompt 切换被后端拒绝：{error}"),
                    );
                    self.dispatch_deferred_prompt_refresh_if_no_queued(&tx.target);
                    self.flush_queued_prompt_changes();
                    return true;
                }
                let is_rollback = matches!(op, Some(PendingConfigOp::Rollback { .. }));
                let prompt_rollback_notice = match &op {
                    Some(PendingConfigOp::Rollback {
                        prompt_rollback_notice,
                        ..
                    }) => prompt_rollback_notice.clone(),
                    _ => None,
                };
                let webdav_orig_fp = match &op {
                    Some(PendingConfigOp::WebDavPull { target_fp, .. }) => Some(target_fp.clone()),
                    Some(PendingConfigOp::Rollback {
                        webdav_pull_target_fp,
                        ..
                    }) => webdav_pull_target_fp.clone(),
                    _ => None,
                };
                let is_webdav_pull = webdav_orig_fp.is_some();
                let target_still_matches = webdav_orig_fp
                    .as_ref()
                    .is_some_and(|orig_fp| self.current_webdav_fingerprint() == *orig_fp);
                if let Some(orig_fp) = webdav_orig_fp {
                    self.clear_active_webdav_op();
                    self.mark_webdav_target_conflicted(orig_fp.1);
                    // Only show error under the same target/credentials.
                    if target_still_matches {
                        self.webdav_status_is_error = true;
                        self.webdav_status_text = Some(if is_rollback {
                            "拉取配置回滚失败，请检查本地配置状态".into()
                        } else {
                            "远端配置后端校验失败，未覆盖本地".into()
                        });
                    } else {
                        self.webdav_status_is_error = false;
                        self.webdav_status_text = None;
                    }
                }
                if !is_rollback
                    && !is_webdav_pull
                    && !self.config_rollback_failed
                    && self.build_candidate_config() == self.config
                {
                    // Persist any quick-preference made during the failed Save before returning (P1-3).
                    self.flush_quick_pref_disk_dirty(true);
                    // User already reverted the draft back to the active config while the failed
                    // save was in flight: recover cleanly to Idle instead of leaving stale errors.
                    self.config_save_state = ConfigSaveState::Idle;
                    self.settings_notice = None;
                    self.last_failed_candidate = None;
                    self.auto_save_pending_after_apply = false;
                    self.flush_queued_prompt_changes();
                    return true;
                }
                if is_webdav_pull && !is_rollback {
                    // Pulled config was rejected by backend; local drafts & disk remain untouched,
                    // and do NOT auto-upload over an unverified remote (P1-1, P1-4).
                    self.pending_auto_upload_config = None;
                    self.flush_quick_pref_disk_dirty(false);
                    self.config_save_state = ConfigSaveState::Idle;
                    self.settings_notice = Some("远端配置后端校验失败，未覆盖本地".into());
                    self.flush_queued_prompt_changes();
                    return true;
                }
                // Persist any quick-preference made during a failed Save/Rollback; never auto-upload
                // after a failed WebDAV pull rollback (P1-2, P1-3).
                if is_webdav_pull {
                    self.pending_auto_upload_config = None;
                    self.flush_quick_pref_disk_dirty(false);
                } else {
                    self.flush_quick_pref_disk_dirty(true);
                }
                self.config_save_state = ConfigSaveState::Failed;
                if is_rollback {
                    self.mark_config_rollback_failed();
                    if let Some((nt, src)) = prompt_rollback_notice {
                        self.set_prompt_error_notice(
                            nt,
                            &src,
                            format!("保存配置失败且回滚失败：{error}"),
                        );
                    }
                }
                if let Some(PendingConfigOp::Save { candidate, .. }) = &op {
                    self.last_failed_candidate = Some((**candidate).clone());
                }
                self.settings_notice = match op {
                    Some(PendingConfigOp::Rollback { disk_error, .. }) => Some(format!(
                        "写入磁盘失败（{disk_error}），且后端回滚失败：{error}"
                    )),
                    _ => Some(format!("后端配置应用失败，未覆盖磁盘：{error}")),
                };
                if self.auto_save_pending_after_apply {
                    self.auto_save_pending_after_apply = false;
                    self.auto_save_due_at = Some(self.clock_now + 0.10);
                }
                if !is_rollback {
                    self.flush_queued_prompt_changes();
                }
                true
            }
            BackendEvent::CacheStatsUpdated { stats, seq } => {
                if seq != 0 && seq < self.last_cache_event_seq {
                    return false;
                }
                self.last_cache_event_seq = self.last_cache_event_seq.max(seq);
                self.cache_stats = Some(stats);
                self.cache_stats_error = None;
                true
            }
            BackendEvent::CacheCleared { stats, seq } => {
                if seq != 0 && seq < self.last_cache_event_seq {
                    return false;
                }
                self.last_cache_event_seq = self.last_cache_event_seq.max(seq);
                self.cache_clearing = false;
                self.cache_stats = Some(stats);
                self.cache_stats_error = None;
                true
            }
            BackendEvent::CacheError { op, seq, error } => {
                if seq != 0 && seq < self.last_cache_event_seq {
                    return false;
                }
                self.last_cache_event_seq = self.last_cache_event_seq.max(seq);
                match op {
                    CacheOpKind::QueryStats => {
                        self.cache_stats_error = Some(error);
                    }
                    CacheOpKind::Clear => {
                        self.cache_clearing = false;
                        self.cache_stats_error = Some(error.clone());
                        self.settings_notice = Some(format!("清空缓存失败：{error}"));
                    }
                }
                true
            }
            BackendEvent::WebDavTestSucceeded {
                request_id,
                message,
            } => {
                let matches_active = request_id != 0
                    && self.active_webdav_request.as_ref().is_some_and(|req| {
                        req.request_id == request_id && req.kind == WebDavBusyKind::Testing
                    });
                if !matches_active {
                    return false;
                }
                self.clear_active_webdav_op();
                self.webdav_status_is_error = false;
                self.webdav_status_text = Some(message);
                self.drain_pending_auto_upload();
                true
            }
            BackendEvent::WebDavUploadSucceeded {
                request_id,
                is_auto,
                synced_hash,
                bytes,
            } => {
                let Some(active) = self.active_webdav_request.as_ref() else {
                    return false;
                };
                if request_id == 0
                    || active.request_id != request_id
                    || active.kind != WebDavBusyKind::Uploading
                {
                    return false;
                }
                let target = active.target.clone();
                self.clear_active_webdav_op();
                self.clear_webdav_target_conflicted(&target);
                self.webdav_status_is_error = false;
                self.last_synced_state = Some((target, synced_hash));
                let size_text = format_bytes(u64::try_from(bytes).unwrap_or(u64::MAX));
                self.webdav_status_text = Some(if is_auto {
                    format!("已自动上传配置至 WebDAV（{size_text}）")
                } else {
                    format!("配置已上传至 WebDAV（{size_text}）")
                });
                // Drain any config committed while this upload was in flight (without re-uploading
                // stale pre-upload `self.config` over an unsaved manual draft) (P1-1).
                self.drain_pending_auto_upload();
                true
            }
            BackendEvent::WebDavDownloadSucceeded {
                request_id,
                is_startup,
                remote_toml,
                synced_hash,
            } => {
                let Some(active) = self.active_webdav_request.as_ref() else {
                    return false;
                };
                if request_id == 0
                    || active.request_id != request_id
                    || active.kind != WebDavBusyKind::Downloading
                {
                    return false;
                }
                let Some(req) = self.active_webdav_request.take() else {
                    return false;
                };
                let current_candidate = self.build_candidate_config();
                let current_target = WebDavTargetIdentity::from_config(&current_candidate.webdav);
                if !self.webdav_enabled || current_target != req.target {
                    self.clear_active_webdav_op();
                    return false;
                }

                // Conflict guard (P0-01): never silently clobber local edits made while pull was in flight.
                if let Some(snap) = &req.pull_snapshot {
                    let cur_committed_hash = syncable_config_hash(&self.config).ok();
                    let cur_candidate_hash = syncable_config_hash(&current_candidate).ok();
                    let local_changed = cur_committed_hash != snap.base_committed_hash
                        || cur_candidate_hash != snap.base_candidate_hash
                        || self.draft_revision != snap.base_draft_revision
                        || self.auto_save_due_at.is_some()
                        || self.pending_config_op.is_some();
                    if local_changed {
                        self.clear_active_webdav_op();
                        // Pause auto-upload for this target until user explicitly resolves.
                        self.mark_webdav_target_conflicted(req.target);
                        self.pending_auto_upload_config = None;
                        self.webdav_status_is_error = true;
                        self.webdav_status_text = Some(
                            "拉取期间检测到本地配置已修改，已取消自动覆盖；请保存后手动拉取或上传"
                                .into(),
                        );
                        if !is_startup {
                            self.settings_notice = self.webdav_status_text.clone();
                        }
                        return true;
                    }
                }

                match parse_and_merge_pulled_toml(&self.config, &remote_toml) {
                    Ok(merged) => {
                        let local_hash = syncable_config_hash(&self.config).ok();
                        let merged_hash = syncable_config_hash(&merged).ok();
                        if is_startup && local_hash.is_some() && local_hash == merged_hash {
                            self.clear_active_webdav_op();
                            self.clear_webdav_target_conflicted(&req.target);
                            self.webdav_status_is_error = false;
                            self.last_synced_state = Some((req.target, synced_hash));
                            self.webdav_status_text = Some("启动检查完成，本地配置已是最新".into());
                            self.drain_pending_auto_upload();
                        } else {
                            self.apply_pulled_webdav_config(
                                merged,
                                synced_hash,
                                req.target,
                                is_startup,
                                req.pull_snapshot,
                            );
                        }
                    }
                    Err(err) => {
                        self.clear_active_webdav_op();
                        // Never auto-upload over an unverified/failed remote pull.
                        self.mark_webdav_target_conflicted(req.target);
                        self.pending_auto_upload_config = None;
                        self.webdav_status_is_error = true;
                        self.webdav_status_text = Some(format!("应用远端配置失败：{err}"));
                        if !is_startup {
                            self.settings_notice = Some(format!("拉取 WebDAV 配置失败：{err}"));
                        }
                    }
                }
                true
            }
            BackendEvent::WebDavOpFailed {
                op,
                request_id,
                is_auto,
                error,
            } => {
                let Some(active) = self.active_webdav_request.as_ref() else {
                    return false;
                };
                if request_id == 0 || active.request_id != request_id {
                    return false;
                }
                let failed_target = active.target.clone();
                self.clear_active_webdav_op();
                // A failed/timed-out upload may still have been committed server-side; clear
                // last_synced_state so a queued A in A->B(fail)->A is never falsely skipped (P1-4).
                if op == WebDavOpKind::Upload {
                    self.last_synced_state = None;
                }
                self.webdav_status_is_error = true;
                let prefix = match op {
                    WebDavOpKind::TestConnection => "连接测试失败",
                    WebDavOpKind::Upload => {
                        if is_auto {
                            "自动上传失败"
                        } else {
                            "上传失败"
                        }
                    }
                    WebDavOpKind::Download => {
                        if is_auto {
                            "启动拉取失败"
                        } else {
                            "拉取失败"
                        }
                    }
                };
                self.webdav_status_text = Some(format!("{prefix}：{error}"));
                if !is_auto {
                    self.settings_notice = Some(format!("WebDAV {prefix}：{error}"));
                }
                if op == WebDavOpKind::Download {
                    if error.contains("尚未找到配置文件") {
                        // Remote config does not exist yet (404): clear stale hash and drain queued upload (P1-3, P2-5).
                        self.last_synced_state = None;
                        self.drain_pending_auto_upload();
                    } else {
                        // Pause auto-upload over a remote that failed for network/auth/parse reasons.
                        self.mark_webdav_target_conflicted(failed_target);
                        self.pending_auto_upload_config = None;
                    }
                } else {
                    self.drain_pending_auto_upload();
                }
                true
            }
            BackendEvent::PaddleOcrModelStatus { seq, status } => {
                if seq >= self.paddle_status_seq {
                    self.paddle_status_seq = seq;
                    self.paddle_models_status = status;
                }
                true
            }
            BackendEvent::PaddleOcrDownloadProgress {
                op_id,
                variant,
                stage,
                downloaded_bytes,
                total_bytes,
            } => {
                // Strictly ignore stale/out-of-order progress events from cancelled or older ops.
                let Some(active) = self.paddle_download_active.as_mut() else {
                    return false;
                };
                if active.op_id != op_id || active.cancelling {
                    return false;
                }
                active.variant = variant;
                active.stage = stage;
                active.downloaded_bytes = downloaded_bytes;
                active.total_bytes = total_bytes;
                true
            }
            BackendEvent::PaddleOcrDownloadCompleted {
                op_id,
                variant,
                seq,
                status,
            } => {
                if seq >= self.paddle_status_seq {
                    self.paddle_status_seq = seq;
                    self.paddle_models_status = status;
                }
                if self
                    .paddle_download_active
                    .as_ref()
                    .is_some_and(|a| a.op_id == op_id)
                {
                    self.paddle_download_active = None;
                    self.paddle_download_error = None;
                    self.settings_notice =
                        Some(format!("{} 模型已下载完成并就绪", variant.short_label()));
                }
                true
            }
            BackendEvent::PaddleOcrDownloadCancelled {
                op_id,
                variant: _,
                seq,
                status,
            } => {
                if seq >= self.paddle_status_seq {
                    self.paddle_status_seq = seq;
                    self.paddle_models_status = status;
                }
                if self
                    .paddle_download_active
                    .as_ref()
                    .is_some_and(|a| a.op_id == op_id)
                {
                    self.paddle_download_active = None;
                }
                true
            }
            BackendEvent::PaddleOcrDownloadFailed {
                op_id,
                variant,
                seq,
                status,
                error,
            } => {
                if seq >= self.paddle_status_seq {
                    self.paddle_status_seq = seq;
                    self.paddle_models_status = status;
                }
                if self
                    .paddle_download_active
                    .as_ref()
                    .is_some_and(|a| a.op_id == op_id)
                {
                    self.paddle_download_active = None;
                    self.paddle_download_error =
                        Some((variant, format!("下载 {} 失败：{error}", variant.short_label())));
                }
                true
            }
            BackendEvent::PaddleOcrDeleteFailed {
                op_id: _,
                variant,
                seq,
                status,
                error,
            } => {
                if seq >= self.paddle_status_seq {
                    self.paddle_status_seq = seq;
                    self.paddle_models_status = status;
                }
                self.paddle_download_error =
                    Some((variant, format!("删除 {} 失败：{error}", variant.short_label())));
                true
            }
        }
    }

    #[must_use]
    pub fn log_dir_display(&self) -> String {
        crate::logging::default_log_dir(&self.config_path)
            .display()
            .to_string()
    }

    fn mark_config_rollback_failed(&mut self) {
        self.config_rollback_failed = true;
        self.cancel_queued_prompt_changes_after_rollback_failure();
        if self.auto_save_pending_after_apply
            || (self.draft_revision != self.saving_draft_revision
                && self.build_candidate_config() == self.config)
        {
            self.auto_save_pending_after_apply = false;
            if self.auto_save_due_at.is_none() {
                self.auto_save_due_at = Some(self.clock_now + 0.10);
            }
        }
    }

    pub fn poll_tick(&mut self, now: f64) -> bool {
        self.poll_tick_with_tx(now, None)
    }

    pub fn poll_tick_with_tx(&mut self, now: f64, mut tx: Option<&mut Tx>) -> bool {
        self.clock_now = now;
        self.reconcile_ocr_result_edit();
        let was_expanded = self.mini_window_expanded;
        let mut dirty = expire_flag(&mut self.copied_feedback, &mut self.copied_clear_at, now);
        dirty |= expire_flag(
            &mut self.ocr_copied_feedback,
            &mut self.ocr_copied_clear_at,
            now,
        );
        if let Some(until) = self.ocr_session.code_copied_clear_at
            && now >= until
        {
            self.ocr_session.code_copied_clear_at = None;
            if self.ocr_session.code_copied_action.take().is_some() {
                dirty = true;
            }
        }
        dirty |= self.math_client.changed();
        dirty |= self.poll_updater(tx.as_deref_mut());
        if let Some(until) = self.saved_clear_at
            && now >= until
        {
            self.saved_clear_at = None;
            if self.config_save_state == ConfigSaveState::Saved {
                self.config_save_state = ConfigSaveState::Idle;
                dirty = true;
            }
        }

        // Detect live edits to the Mini source input:
        // - Invalidate stale translation results immediately when text diverges.
        // - Schedule debounced auto-translation when non-empty so Enter is not required.
        // - Collapse and cancel immediately when cleared to empty.
        if !self.is_demo_scene {
            let trimmed_is_empty = self.source_input.text.trim().is_empty();
            let text_diverged_from_submitted = !self.last_submitted_text.is_empty()
                && self.source_input.text.trim() != self.last_submitted_text;
            let text_changed_since_observed =
                self.source_input.text.trim() != self.last_observed_source_text;
            let had_inflight = self.active_request_id.is_some()
                || !matches!(
                    self.translation_phase,
                    TranslationPhase::Idle | TranslationPhase::Cancelled
                );

            if text_diverged_from_submitted {
                self.last_submitted_text.clear();
                self.invalidate_translations();
                dirty = true;
            }

            if text_changed_since_observed {
                self.last_observed_source_text = self.source_input.text.trim().to_string();
                if trimmed_is_empty {
                    self.auto_translate_due_at = None;
                    self.mini_result_expanded = false;
                    self.sources_popover_open = false;
                    if had_inflight {
                        self.mini_submit_seq = self.mini_submit_seq.wrapping_add(1);
                        self.invalidate_translations();
                        self.translation_phase = TranslationPhase::Cancelled;
                        let _ = self.send_backend_cmd_to(
                            BackendCommand::CancelTranslation,
                            NoticeTarget::Mini,
                        );
                    }
                    dirty = true;
                } else if self.last_observed_source_text != self.last_submitted_text {
                    self.auto_translate_due_at = Some(now + AUTO_TRANSLATE_DEBOUNCE_SECS);
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.wake_after(Duration::from_secs_f64(AUTO_TRANSLATE_DEBOUNCE_SECS + 0.02));
                    }
                    dirty = true;
                }
            }

            if let Some(due) = self.auto_translate_due_at
                && now >= due
            {
                self.auto_translate_due_at = None;
                let trimmed = self.source_input.text.trim();
                if !trimmed.is_empty() && trimmed != self.last_submitted_text {
                    self.trigger_translate();
                    dirty = true;
                }
            }
        }

        let events = self
            .backend
            .as_mut()
            .map_or_default(BackendHandle::drain_events);
        for ev in events {
            if self.apply_backend_event(ev) {
                dirty = true;
            }
        }

        let changed_now = self.sync_mini_window_height_if_changed(false, tx.as_deref_mut());
        if changed_now
            || self.mini_window_expanded != was_expanded
            || self.mini_height_animation_pending
        {
            if self.mini_height_animation_pending
                && let Some(tx) = tx
            {
                tx.animated();
                self.mini_height_animation_pending = false;
            }
            dirty = true;
        }

        // Automatic debounced settings persistence: detects any edit across toggles, dropdowns,
        // and TextEdit fields without requiring a manual "Save" click.
        if !self.is_demo_scene && self.config_load_error.is_none() {
            let candidate = self.build_candidate_config();
            let cur_webdav_fp = (
                candidate.webdav.enabled,
                WebDavTargetIdentity::from_config(&candidate.webdav),
                candidate.webdav.password.clone(),
            );
            if cur_webdav_fp != self.last_observed_webdav_fingerprint {
                self.invalidate_webdav_on_target_change(cur_webdav_fp);
                dirty = true;
            }
            if !self.webdav_auto_upload && self.last_observed_webdav_auto_upload {
                self.pending_auto_upload_config = None;
                let active_is_auto_upload = self
                    .active_webdav_request
                    .as_ref()
                    .is_some_and(|r| r.kind == WebDavBusyKind::Uploading && r.is_auto);
                if active_is_auto_upload {
                    // Clear UI busy state so cancelling a queued backend auto-upload never strands the UI (P1-1).
                    self.clear_active_webdav_op();
                    self.webdav_status_text = None;
                    self.webdav_status_is_error = false;
                    if self.backend.is_some() {
                        let _ = self.send_backend_cmd_to(
                            BackendCommand::CancelWebDav,
                            NoticeTarget::Settings,
                        );
                    }
                } else if self.backend.is_some() {
                    let _ = self.send_backend_cmd_to(
                        BackendCommand::CancelPendingWebDavAutoUpload,
                        NoticeTarget::Settings,
                    );
                }
            }
            self.last_observed_webdav_auto_upload = self.webdav_auto_upload;
            if candidate != self.last_observed_candidate {
                self.last_observed_candidate = candidate.clone();
                self.draft_revision = self.draft_revision.wrapping_add(1);
                let rollback_in_flight = matches!(
                    self.pending_config_op,
                    Some(PendingConfigOp::Rollback { .. })
                );
                if candidate == self.config && !self.config_rollback_failed && !rollback_in_flight {
                    self.auto_save_due_at = None;
                    self.auto_save_pending_after_apply = false;
                    if self.config_save_state == ConfigSaveState::Failed
                        && self.pending_config_op.is_none()
                    {
                        self.config_save_state = ConfigSaveState::Idle;
                        self.settings_notice = None;
                        self.last_failed_candidate = None;
                    }
                } else {
                    self.auto_save_due_at = Some(now + AUTO_SAVE_DEBOUNCE_SECS);
                    if self.config_save_state == ConfigSaveState::Applying {
                        self.auto_save_pending_after_apply = true;
                    }
                }
                dirty = true;
            }

            if let Some(due) = self.auto_save_due_at {
                if self.config_save_state == ConfigSaveState::Applying {
                    self.auto_save_pending_after_apply = true;
                } else if now >= due {
                    self.auto_save_due_at = None;
                    self.auto_save_pending_after_apply = false;
                    if self.build_candidate_config() != self.config || self.config_rollback_failed {
                        self.save_config();
                    }
                    dirty = true;
                } else {
                    // Keep polling until the short debounce timer expires.
                    dirty = true;
                }
            }

            if let Some(due) = self.placement_save_due_at
                && now >= due
            {
                self.flush_window_placements_to_disk();
            }
        }

        dirty
    }
}

pub const fn language_label(lang: &Language) -> &str {
    match lang {
        Language::Auto => "自动检测",
        Language::ZhCn => "简体中文",
        Language::ZhTw => "繁體中文",
        Language::En => "英语",
        Language::Ja => "日语",
        Language::Ko => "韩语",
        Language::Fr => "法语",
        Language::De => "德语",
        Language::Es => "西班牙语",
        Language::Ru => "俄语",
        Language::Pt => "葡萄牙语",
        Language::It => "意大利语",
        Language::Ar => "阿拉伯语",
        Language::Custom(s) => s.as_str(),
    }
}

pub const fn target_language_label(lang: &Language) -> &str {
    match lang {
        Language::Auto => "自动切换",
        other => language_label(other),
    }
}

pub fn choice_index_for_language(choices: &[(Language, &str)], lang: &Language) -> usize {
    choices.iter().position(|(l, _)| l == lang).unwrap_or(0)
}

const fn font_size_to_idx(size: u16) -> usize {
    match size {
        ..=13 => 0,
        14..=15 => 1,
        16.. => 2,
    }
}

const fn idx_to_font_size(idx: usize) -> u16 {
    match idx {
        0 => 13,
        2 => 16,
        _ => 14,
    }
}

const fn mini_width_to_idx(width: u16) -> usize {
    match width {
        ..=560 => 0,
        561..=640 => 1,
        641.. => 2,
    }
}

const fn idx_to_mini_width(idx: usize) -> u16 {
    match idx {
        0 => 540,
        2 => 680,
        _ => 600,
    }
}

const fn opacity_pct_to_idx(pct: u8) -> usize {
    match pct {
        ..=76 => 0,
        77..=89 => 1,
        90.. => 2,
    }
}

const fn idx_to_opacity_pct(idx: usize) -> u8 {
    match idx {
        0 => 70,
        2 => 95,
        _ => 84,
    }
}

fn first_enabled_provider_id(providers: &[ProviderItem]) -> Option<String> {
    providers.iter().find(|p| p.enabled).map(|p| p.id.clone())
}

fn providers_from_config(
    translators: &[TranslatorConfig],
    prompts: &PromptConfig,
) -> Vec<ProviderItem> {
    translators
        .iter()
        .map(|t| {
            let (group, meta, active_prompt_id) = match &t.kind {
                TranslatorKind::Google { .. } => (
                    SourceGroup::Engine,
                    "传统引擎 · 内置免密钥通道".into(),
                    None,
                ),
                TranslatorKind::DeepL {
                    api_key, is_deeplx, ..
                } => {
                    let detail = if *is_deeplx {
                        "传统引擎 · DeepLX 兼容通道".into()
                    } else if api_key.trim().is_empty() {
                        "传统引擎 · 未配置 API Key".into()
                    } else {
                        format!("传统引擎 · API Key 已配置 ({})", mask_key(api_key))
                    };
                    (SourceGroup::Engine, detail, None)
                }
                TranslatorKind::OpenAi {
                    api_key,
                    model,
                    active_prompt_id,
                    ..
                } => {
                    let detail = if api_key.trim().is_empty() {
                        format!("AI 模型 · {model} · 未配置 API Key")
                    } else {
                        format!(
                            "AI 模型 · {model} · OpenAI Compatible ({})",
                            mask_key(api_key)
                        )
                    };
                    (SourceGroup::Ai, detail, active_prompt_id.clone())
                }
                TranslatorKind::Mock { latency_ms, .. } => (
                    SourceGroup::Engine,
                    format!("测试引擎 · Mock ({latency_ms} ms)"),
                    None,
                ),
            };
            ProviderItem {
                id: t.id.clone(),
                name: t.name.clone(),
                group,
                enabled: t.enabled,
                meta,
                active_prompt_id,
                config_fingerprint: translator_config_fingerprint(t, prompts),
                active_attempt_id: None,
                min_expected_attempt_id: None,
                pending_retry_seq: None,
                translation: String::new(),
                streaming: false,
                completed: false,
                error: None,
                latency_ms: None,
                from_cache: false,
            }
        })
        .collect()
}

fn mask_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.len() <= 8 {
        return "••••".into();
    }
    let prefix = &trimmed[..4];
    let suffix = &trimmed[trimmed.len() - 4..];
    format!("{prefix}••••{suffix}")
}

const fn expire_flag(flag: &mut bool, clear_at: &mut Option<f64>, now: f64) -> bool {
    if let Some(until) = *clear_at
        && now >= until
    {
        *flag = false;
        *clear_at = None;
        return true;
    }
    false
}

pub fn default_config_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("SLEX_CONFIG_PATH")
        && !override_path.is_empty()
    {
        return PathBuf::from(override_path);
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA")
            && !appdata.is_empty()
        {
            return Path::new(&appdata).join("Slex").join("config.toml");
        }
        if let Some(profile) = std::env::var_os("USERPROFILE")
            && !profile.is_empty()
        {
            return Path::new(&profile)
                .join("AppData")
                .join("Roaming")
                .join("Slex")
                .join("config.toml");
        }
        PathBuf::from("slex-config.toml")
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Path::new(&home)
                .join("Library")
                .join("Application Support")
                .join("Slex")
                .join("config.toml");
        }
        PathBuf::from("slex-config.toml")
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Path::new(&xdg).join("slex").join("config.toml");
        }
        std::env::var_os("HOME").map_or_else(
            || PathBuf::from("slex-config.toml"),
            |home| {
                Path::new(&home)
                    .join(".config")
                    .join("slex")
                    .join("config.toml")
            },
        )
    }
}

fn production_ocr_engines_from_config(
    engines: &[OcrEngineConfig],
    prompts: &PromptConfig,
) -> Vec<OcrEngineItem> {
    engines
        .iter()
        .filter(|e| e.enabled)
        .map(|e| {
            let (group, default_language_hint, active_prompt_id) = match &e.kind {
                OcrBackendConfig::VlmOpenAi {
                    active_prompt_id, ..
                } => (OcrGroup::Vlm, None, active_prompt_id.clone()),
                OcrBackendConfig::SystemNative { language_hint } => {
                    (OcrGroup::Local, language_hint.clone(), None)
                }
                OcrBackendConfig::PaddleOcrLocal { .. } | OcrBackendConfig::Mock { .. } => {
                    (OcrGroup::Local, None, None)
                }
                OcrBackendConfig::PaddleOcrApi { .. } => (OcrGroup::CloudApi, None, None),
            };
            OcrEngineItem {
                id: e.id.clone(),
                name: e.name.clone(),
                group,
                active_prompt_id,
                config_fingerprint: ocr_config_fingerprint(e, prompts, None),
                default_language_hint,
                recognized_text: String::new(),
                translated_text: String::new(),
                translations: Vec::new(),
                recognized_for_image_seq: None,
                recognized_lang_hint: None,
                ocr_from_cache: false,
                ocr_latency_ms: None,
                error: None,
            }
        })
        .collect()
}

fn demo_provider_items() -> Vec<ProviderItem> {
    vec![
        ProviderItem {
            id: "deepl".into(),
            name: "DeepL".into(),
            group: SourceGroup::Engine,
            enabled: true,
            meta: "传统引擎 · API Key 已配置 (sk-dl-••••8f2a)".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当每一处界面层级、边框与排版梯度都服务于清晰度而非装饰时，设计系统才能发挥最大效用。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(142),
            from_cache: false,
        },
        ProviderItem {
            id: "google".into(),
            name: "Google".into(),
            group: SourceGroup::Engine,
            enabled: true,
            meta: "传统引擎 · 内置免密钥通道".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当每个表面、边框和排版步骤都致力于清晰度而不是装饰时，设计系统的效果最佳。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(118),
            from_cache: false,
        },
        ProviderItem {
            id: "youdao".into(),
            name: "有道翻译".into(),
            group: SourceGroup::Engine,
            enabled: true,
            meta: "传统引擎 · 内置快速通道".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当每一个界面表面、边框与排版层次都服务于信息清晰而非多余装饰时，设计系统运作最为出色。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(156),
            from_cache: false,
        },
        ProviderItem {
            id: "baidu".into(),
            name: "百度翻译".into(),
            group: SourceGroup::Engine,
            enabled: false,
            meta: "传统引擎 · 未配置 App ID".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当所有界面、边框和排版层级均以清晰传达为目的而非单纯装饰时，设计系统表现最佳。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(184),
            from_cache: false,
        },
        ProviderItem {
            id: "openai".into(),
            name: "GPT-4o".into(),
            group: SourceGroup::Ai,
            enabled: true,
            meta: "AI 模型 · OpenAI Compatible (sk-proj-••••91c0)".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当每一层界面、每一道边框和每一级排版都服务于清晰表达而非多余装饰时，设计系统才能发挥最佳效果。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(320),
            from_cache: false,
        },
        ProviderItem {
            id: "claude".into(),
            name: "Claude 3.5".into(),
            group: SourceGroup::Ai,
            enabled: true,
            meta: "AI 模型 · Anthropic Messages API".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "设计系统之所以高效，在于每一处界面材质、分割线与字阶都服务于阅读清晰，而非流于装饰。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(348),
            from_cache: false,
        },
        ProviderItem {
            id: "gemini".into(),
            name: "Gemini 2.0".into(),
            group: SourceGroup::Ai,
            enabled: true,
            meta: "AI 模型 · Google AI Studio".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当设计系统中的每一处表面、边框与排版层级都服务于清晰传达而非装饰时，其效果最为出众。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(290),
            from_cache: false,
        },
        ProviderItem {
            id: "deepseek".into(),
            name: "DeepSeek V3".into(),
            group: SourceGroup::Ai,
            enabled: false,
            meta: "AI 模型 · 未配置 API Key".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当设计系统的每一处表面、边框和排版梯度都以清晰为先、摒弃装饰时，它才能发挥最佳作用。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(410),
            from_cache: false,
        },
        ProviderItem {
            id: "qwen".into(),
            name: "Qwen 2.5".into(),
            group: SourceGroup::Ai,
            enabled: false,
            meta: "AI 模型 · DashScope Compatible".into(),
            active_prompt_id: None,
            config_fingerprint: None,
            active_attempt_id: None,
            min_expected_attempt_id: None,
            pending_retry_seq: None,
            translation: "当每个界面层级、边框和排版阶梯都以清晰呈现而非装饰为目标时，设计系统的表现最佳。".into(),
            streaming: false,
            completed: true,
            error: None,
            latency_ms: Some(275),
            from_cache: false,
        },
    ]
}

fn demo_ocr_engines() -> Vec<OcrEngineItem> {
    let original = "## Slex Architecture Overview\n\n1. Zero-latency local capture & **native OCR**\n2. Concurrent multi-source translation streaming\n3. Inline math $e^{i\\pi} + 1 = 0$ and `Markdown` tables\n\n$$\n\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n$$";
    let translated = "## Slex 架构概览\n\n1. 零延迟本地截图与**原生 OCR** 识别\n2. 并发多源对照翻译与流式输出\n3. 支持行内公式 $e^{i\\pi} + 1 = 0$ 与 `Markdown` 排版\n\n$$\n\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n$$";

    vec![
        OcrEngineItem {
            id: "apple-vision".into(),
            name: "Apple Vision".into(),
            group: OcrGroup::Local,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
        OcrEngineItem {
            id: "paddle-ocr".into(),
            name: "PaddleOCR".into(),
            group: OcrGroup::Local,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
        OcrEngineItem {
            id: "rapid-ocr".into(),
            name: "RapidOCR".into(),
            group: OcrGroup::Local,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
        OcrEngineItem {
            id: "tesseract".into(),
            name: "Tesseract".into(),
            group: OcrGroup::Local,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
        OcrEngineItem {
            id: "gpt4o-vision".into(),
            name: "GPT-4o Vision".into(),
            group: OcrGroup::Vlm,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
        OcrEngineItem {
            id: "claude-vision".into(),
            name: "Claude 3.5".into(),
            group: OcrGroup::Vlm,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
        OcrEngineItem {
            id: "gemini-vision".into(),
            name: "Gemini 2.0".into(),
            group: OcrGroup::Vlm,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
        OcrEngineItem {
            id: "qwen-vl".into(),
            name: "Qwen-VL".into(),
            group: OcrGroup::Vlm,
            active_prompt_id: None,
            config_fingerprint: String::new(),
            default_language_hint: None,
            recognized_text: original.into(),
            translated_text: translated.into(),
            translations: Vec::new(),
            recognized_for_image_seq: Some(0),
            recognized_lang_hint: None,
            ocr_from_cache: false,
            ocr_latency_ms: None,
            error: None,
        },
    ]
}

const fn log_level_to_idx(level: LogLevel) -> usize {
    match level {
        LogLevel::Error => 0,
        LogLevel::Warn => 1,
        LogLevel::Info => 2,
        LogLevel::Debug => 3,
        LogLevel::Trace => 4,
    }
}

const fn idx_to_log_level(idx: usize) -> LogLevel {
    match idx {
        0 => LogLevel::Error,
        1 => LogLevel::Warn,
        3 => LogLevel::Debug,
        4 => LogLevel::Trace,
        _ => LogLevel::Info,
    }
}

const fn cache_ttl_to_idx(ttl_hours: u64) -> usize {
    match ttl_hours {
        0 => 3,
        1..=24 => 0,
        25..=168 => 1,
        _ => 2,
    }
}

const fn idx_to_cache_ttl(idx: usize) -> u64 {
    match idx {
        0 => 24,
        2 => 720,
        3 => 0,
        _ => 168,
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        let kb = bytes / KIB;
        let frac = ((bytes % KIB) * 10) / KIB;
        if frac == 0 {
            format!("{kb} KB")
        } else {
            format!("{kb}.{frac} KB")
        }
    } else {
        let mb = bytes / MIB;
        let frac = ((bytes % MIB) * 10) / MIB;
        format!("{mb}.{frac} MB")
    }
}

fn open_external_url(url: &str) -> Result<(), String> {
    let Some(valid_url) = validate_http_url(url) else {
        return Err("仅支持打开合法的 http:// 或 https:// 链接".into());
    };

    #[cfg(target_os = "macos")]
    let launcher = "open";
    #[cfg(target_os = "windows")]
    let launcher = "explorer.exe";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let launcher = "xdg-open";

    let child = std::process::Command::new(launcher)
        .arg(&valid_url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;

    // Reap the launcher child asynchronously so Unix platforms never accumulate zombie processes.
    // Keep recoverable ownership via Arc<Mutex<Option<Child>>> so if spawning the reaper thread
    // fails we can still reap the child inline instead of leaking a zombie.
    // Never log the full URL in diagnostics because QR URLs may carry auth tokens or secrets.
    let child_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let thread_slot = std::sync::Arc::clone(&child_slot);
    if let Err(err) = std::thread::Builder::new()
        .name("slex-url-reaper".into())
        .spawn(move || {
            let child = thread_slot
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(mut c) = child {
                match c.wait() {
                    Ok(status) if !status.success() => {
                        tracing::warn!(launcher, %status, "external URL launcher exited with error");
                    }
                    Err(e) => {
                        tracing::warn!(launcher, error = %e, "failed waiting for external URL launcher");
                    }
                    Ok(_) => {}
                }
            }
        })
    {
        tracing::warn!(launcher, error = %err, "failed to spawn URL launcher reaper thread; reaping inline");
        if let Some(mut c) = child_slot.lock().ok().and_then(|mut guard| guard.take()) {
            let _ = c.wait();
        }
        return Err(format!("无法回收浏览器启动进程：{err}"));
    }

    Ok(())
}
