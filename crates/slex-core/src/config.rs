use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::text::TextCleanOptions;
use crate::types::{Language, OcrMode};

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Root configuration persisted by `slex-core`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub language: LanguageConfig,
    #[serde(default)]
    pub text_clean: TextCleanOptions,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default = "default_translators")]
    pub translators: Vec<TranslatorConfig>,
    #[serde(default)]
    pub ocr: OcrConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub hotkeys: HotkeyConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default, skip_serializing_if = "PromptConfig::is_empty")]
    pub prompts: PromptConfig,
    #[serde(default, skip_serializing_if = "WebDavConfig::is_default")]
    pub webdav: WebDavConfig,
}

impl AppConfig {
    /// Migrates legacy persisted configurations in-place before validation.
    ///
    /// Specifically, `v0.7.0` configs could save `PaddleOcrApi` entries targeting
    /// `/api/v2/ocr/jobs` before the `model` field existed. Backfilling `DEFAULT_ASYNC_JOBS_MODEL`
    /// when `model` is blank keeps local startup and `WebDAV` pull backward-compatible.
    pub fn migrate_legacy(&mut self) {
        for eng in &mut self.ocr.engines {
            if let OcrBackendConfig::PaddleOcrApi {
                api_url, model, ..
            } = &mut eng.kind
                && model.trim().is_empty()
                && crate::ocr::paddle_api::is_async_jobs_endpoint(api_url)
            {
                *model = crate::ocr::paddle_api::DEFAULT_ASYNC_JOBS_MODEL.to_string();
            }
        }
    }

    /// Validates structural invariants (unique non-empty provider IDs, sane timeouts, UI bounds).
    pub fn validate(&self) -> CoreResult<()> {
        if self.network.timeout_secs == 0 {
            return Err(CoreError::Config(
                "network.timeout_secs must be greater than 0".into(),
            ));
        }
        if !(10..=28).contains(&self.ui.font_size) {
            return Err(CoreError::Config(
                "ui.font_size must be between 10 and 28".into(),
            ));
        }
        if !(460..=1200).contains(&self.ui.mini_width) {
            return Err(CoreError::Config(
                "ui.mini_width must be between 460 and 1200".into(),
            ));
        }
        if !(50..=100).contains(&self.ui.window_opacity_pct) {
            return Err(CoreError::Config(
                "ui.window_opacity_pct must be between 50 and 100".into(),
            ));
        }
        if !(100..=100_000).contains(&self.cache.max_entries) {
            return Err(CoreError::Config(
                "cache.max_entries must be between 100 and 100000".into(),
            ));
        }

        let mut seen_ids = HashSet::with_capacity(self.translators.len());
        for t in &self.translators {
            let trimmed = t.id.trim();
            if trimmed.is_empty() {
                return Err(CoreError::Config("translator id must not be empty".into()));
            }
            if !seen_ids.insert(trimmed.to_string()) {
                return Err(CoreError::Config(format!(
                    "duplicate translator id '{trimmed}'"
                )));
            }
            if let TranslatorKind::OpenAi {
                base_url,
                model,
                temperature,
                ..
            } = &t.kind
            {
                if !temperature.is_finite() || !(0.0..=2.0).contains(temperature) {
                    return Err(CoreError::Config(
                        "openai translator temperature must be a finite number between 0.0 and 2.0"
                            .into(),
                    ));
                }
                if t.enabled && (base_url.trim().is_empty() || model.trim().is_empty()) {
                    return Err(CoreError::Config(format!(
                        "enabled openai translator '{}' requires non-empty base_url and model",
                        t.name
                    )));
                }
            }
        }

        let mut seen_ocr_ids = HashSet::with_capacity(self.ocr.engines.len());
        for e in &self.ocr.engines {
            let trimmed = e.id.trim();
            if trimmed.is_empty() {
                return Err(CoreError::Config("ocr engine id must not be empty".into()));
            }
            if !seen_ocr_ids.insert(trimmed.to_string()) {
                return Err(CoreError::Config(format!(
                    "duplicate ocr engine id '{trimmed}'"
                )));
            }
            if e.enabled {
                match &e.kind {
                    OcrBackendConfig::VlmOpenAi {
                        base_url, model, ..
                    } if base_url.trim().is_empty() || model.trim().is_empty() => {
                        return Err(CoreError::Config(format!(
                            "enabled VLM OCR '{}' requires non-empty base_url and model",
                            e.name
                        )));
                    }
                    OcrBackendConfig::PaddleOcrApi {
                        api_url,
                        token,
                        model,
                        ..
                    } => {
                        crate::ocr::paddle_api::validate_paddle_api_config(
                            api_url,
                            !token.trim().is_empty(),
                            model,
                        )?;
                    }
                    _ => {}
                }
            }
        }

        let mut seen_trans_prompt_ids = HashSet::with_capacity(self.prompts.translation.len());
        for p in &self.prompts.translation {
            if p.id.is_empty() || p.id.trim() != p.id {
                return Err(CoreError::Config(
                    "translation prompt preset id must be non-empty without surrounding whitespace"
                        .into(),
                ));
            }
            if !seen_trans_prompt_ids.insert(p.id.clone()) {
                return Err(CoreError::Config(format!(
                    "duplicate translation prompt preset id '{}'",
                    p.id
                )));
            }
            if p.name.trim().is_empty() {
                return Err(CoreError::Config(format!(
                    "translation prompt preset '{}' name must not be empty",
                    p.id
                )));
            }
            if !p.user_prompt_template.contains("{text}") {
                return Err(CoreError::Config(format!(
                    "翻译 Prompt 预设 '{}' 的 User Prompt 模板必须包含 {{text}} 占位符",
                    p.name.trim()
                )));
            }
        }

        let mut seen_ocr_prompt_ids = HashSet::with_capacity(self.prompts.ocr.len());
        for p in &self.prompts.ocr {
            if p.id.is_empty() || p.id.trim() != p.id {
                return Err(CoreError::Config(
                    "ocr prompt preset id must be non-empty without surrounding whitespace".into(),
                ));
            }
            if !seen_ocr_prompt_ids.insert(p.id.clone()) {
                return Err(CoreError::Config(format!(
                    "duplicate ocr prompt preset id '{}'",
                    p.id
                )));
            }
            if p.name.trim().is_empty() {
                return Err(CoreError::Config(format!(
                    "ocr prompt preset '{}' name must not be empty",
                    p.id
                )));
            }
            if p.prompt.trim().is_empty() {
                return Err(CoreError::Config(format!(
                    "OCR Prompt 预设 '{}' 的提取提示词不能为空",
                    p.name.trim()
                )));
            }
        }
        Ok(())
    }
}

const fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            language: LanguageConfig::default(),
            text_clean: TextCleanOptions::default(),
            network: NetworkConfig::default(),
            translators: default_translators(),
            ocr: OcrConfig::default(),
            cache: CacheConfig::default(),
            hotkeys: HotkeyConfig::default(),
            ui: UiConfig::default(),
            prompts: PromptConfig::default(),
            webdav: WebDavConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageConfig {
    #[serde(default)]
    pub default_source: Language,
    #[serde(default)]
    pub default_target: Language,
    #[serde(default = "default_primary_target")]
    pub primary_target: Language,
    #[serde(default = "default_secondary_target")]
    pub secondary_target: Language,
}

const fn default_primary_target() -> Language {
    Language::ZhCn
}

const fn default_secondary_target() -> Language {
    Language::En
}

impl Default for LanguageConfig {
    fn default() -> Self {
        Self {
            default_source: Language::Auto,
            default_target: Language::Auto,
            primary_target: Language::ZhCn,
            secondary_target: Language::En,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    #[default]
    System,
    Direct,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Idle read timeout per chunk / response in seconds (does not prematurely kill long streams).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    #[serde(default)]
    pub proxy_mode: ProxyMode,
    #[serde(default)]
    pub proxy_url: Option<String>,
}

impl NetworkConfig {
    /// Resolves effective proxy mode while keeping legacy configs (which set `proxy_url` without
    /// `proxy_mode`) backward compatible.
    pub fn effective_proxy_mode(&self) -> ProxyMode {
        match self.proxy_mode {
            ProxyMode::Direct => ProxyMode::Direct,
            ProxyMode::Custom => ProxyMode::Custom,
            ProxyMode::System => {
                if self
                    .proxy_url
                    .as_deref()
                    .is_some_and(|u| !u.trim().is_empty())
                {
                    ProxyMode::Custom
                } else {
                    ProxyMode::System
                }
            }
        }
    }
}

const fn default_timeout_secs() -> u64 {
    30
}

const fn default_connect_timeout_secs() -> u64 {
    10
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            timeout_secs: default_timeout_secs(),
            connect_timeout_secs: default_connect_timeout_secs(),
            proxy_mode: ProxyMode::System,
            proxy_url: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranslatorConfig {
    pub id: String,
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(flatten)]
    pub kind: TranslatorKind,
}

const fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranslatorKind {
    /// OpenAI-compatible Chat Completions API (`OpenAI`, `DeepSeek`, `OpenRouter`, Ollama, etc.).
    OpenAi {
        base_url: String,
        #[serde(default)]
        api_key: String,
        model: String,
        #[serde(default = "default_llm_system_prompt")]
        system_prompt: String,
        #[serde(default = "default_llm_user_prompt")]
        user_prompt_template: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_prompt_id: Option<String>,
        #[serde(default = "default_temperature")]
        temperature: f32,
        #[serde(default = "default_enabled")]
        stream: bool,
    },
    /// Lightweight Google Translate web endpoint (no API key required).
    Google {
        #[serde(default = "default_google_endpoint")]
        endpoint: String,
    },
    /// `DeepL` official API (Free / Pro) or `DeepLX` compatible endpoint.
    DeepL {
        #[serde(default = "default_deepl_endpoint")]
        endpoint: String,
        #[serde(default)]
        api_key: String,
        #[serde(default)]
        is_deeplx: bool,
    },
    /// Deterministic mock engine for tests and headless UI verification.
    Mock {
        #[serde(default = "default_mock_latency")]
        latency_ms: u64,
        #[serde(default = "default_mock_chunk_delay")]
        chunk_delay_ms: u64,
        #[serde(default)]
        simulate_error: Option<String>,
    },
}

pub fn default_llm_system_prompt() -> String {
    "You are a professional, concise translator. Output only the translated text without explanations or markdown wrappers.".into()
}

pub fn default_llm_user_prompt() -> String {
    "Translate the following text from {source} to {target}:\n\n{text}".into()
}

/// Globally shared custom prompt presets for LLM translators and VLM OCR engines.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PromptConfig {
    #[serde(default)]
    pub translation: Vec<TranslationPromptPreset>,
    #[serde(default)]
    pub ocr: Vec<OcrPromptPreset>,
}

impl PromptConfig {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.translation.is_empty() && self.ocr.is_empty()
    }

    /// Returns `Some(id)` only when `active_prompt_id` matches an existing translation preset.
    #[must_use]
    pub fn resolve_active_translation_prompt_id<'a>(
        &'a self,
        active_prompt_id: Option<&str>,
    ) -> Option<&'a str> {
        let pid = active_prompt_id?;
        self.translation
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.id.as_str())
    }

    /// Returns `Some(id)` only when `active_prompt_id` matches an existing OCR preset.
    #[must_use]
    pub fn resolve_active_ocr_prompt_id<'a>(
        &'a self,
        active_prompt_id: Option<&str>,
    ) -> Option<&'a str> {
        let pid = active_prompt_id?;
        self.ocr
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.id.as_str())
    }

    /// Resolves effective `(system_prompt, user_prompt_template)` for an LLM translator.
    /// Falls back to the provider's built-in prompts when `active_prompt_id` is `None`
    /// or references a preset that no longer exists.
    #[must_use]
    pub fn resolve_translation_prompt<'a>(
        &'a self,
        active_prompt_id: Option<&str>,
        fallback_system: &'a str,
        fallback_user: &'a str,
    ) -> (&'a str, &'a str) {
        if let Some(pid) = active_prompt_id
            && let Some(preset) = self.translation.iter().find(|p| p.id == pid)
        {
            return (
                preset.system_prompt.as_str(),
                preset.user_prompt_template.as_str(),
            );
        }
        (fallback_system, fallback_user)
    }

    /// Resolves effective extraction prompt for a VLM OCR engine.
    /// Falls back to the engine's built-in prompt when `active_prompt_id` is `None`
    /// or references a preset that no longer exists.
    #[must_use]
    pub fn resolve_ocr_prompt<'a>(
        &'a self,
        active_prompt_id: Option<&str>,
        fallback_prompt: &'a str,
    ) -> &'a str {
        if let Some(pid) = active_prompt_id
            && let Some(preset) = self.ocr.iter().find(|p| p.id == pid)
        {
            return preset.prompt.as_str();
        }
        fallback_prompt
    }
}

/// Custom prompt preset shared across all OpenAI-compatible LLM translators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranslationPromptPreset {
    pub id: String,
    pub name: String,
    #[serde(default = "default_llm_system_prompt")]
    pub system_prompt: String,
    #[serde(default = "default_llm_user_prompt")]
    pub user_prompt_template: String,
}

/// Custom prompt preset shared across all OpenAI-compatible VLM OCR engines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrPromptPreset {
    pub id: String,
    pub name: String,
    #[serde(default = "default_vlm_ocr_prompt")]
    pub prompt: String,
}

const fn default_temperature() -> f32 {
    0.2
}

fn default_google_endpoint() -> String {
    "https://translate.googleapis.com/translate_a/single".into()
}

fn default_deepl_endpoint() -> String {
    "https://api-free.deepl.com/v2/translate".into()
}

const fn default_mock_latency() -> u64 {
    20
}

const fn default_mock_chunk_delay() -> u64 {
    10
}

fn default_translators() -> Vec<TranslatorConfig> {
    vec![
        TranslatorConfig {
            id: "google".into(),
            name: "Google Translate".into(),
            enabled: true,
            kind: TranslatorKind::Google {
                endpoint: default_google_endpoint(),
            },
        },
        TranslatorConfig {
            id: "openai_custom".into(),
            name: "OpenAI 兼容".into(),
            enabled: false,
            kind: TranslatorKind::OpenAi {
                base_url: String::new(),
                api_key: String::new(),
                model: String::new(),
                system_prompt: default_llm_system_prompt(),
                user_prompt_template: default_llm_user_prompt(),
                active_prompt_id: None,
                temperature: default_temperature(),
                stream: true,
            },
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrEngineConfig {
    pub id: String,
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(flatten)]
    pub kind: OcrBackendConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcrOutputView {
    #[default]
    Original,
    Translated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OcrConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_engine_id: Option<String>,
    #[serde(default = "default_ocr_engines")]
    pub engines: Vec<OcrEngineConfig>,
    #[serde(default)]
    pub default_mode: OcrMode,
    #[serde(default)]
    pub output_view: OcrOutputView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_language: Option<String>,
    #[serde(default = "default_enabled")]
    pub render_markdown: bool,
}

impl OcrConfig {
    /// Returns the preferred enabled engine ID (`default_engine_id` if enabled, else the first enabled).
    pub fn resolve_default_engine_id(&self) -> Option<&str> {
        if let Some(pref) = self.default_engine_id.as_deref()
            && self.engines.iter().any(|e| e.enabled && e.id == pref)
        {
            return Some(pref);
        }
        self.engines
            .iter()
            .find(|e| e.enabled)
            .map(|e| e.id.as_str())
    }
}

impl<'de> Deserialize<'de> for OcrConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawOcrConfig {
            #[serde(default)]
            default_engine_id: Option<String>,
            #[serde(default)]
            engines: Option<Vec<OcrEngineConfig>>,
            /// Legacy single-backend field migrated automatically into `engines`.
            #[serde(default)]
            backend: Option<OcrBackendConfig>,
            #[serde(default)]
            default_mode: OcrMode,
            #[serde(default)]
            output_view: OcrOutputView,
            #[serde(default)]
            preferred_language: Option<String>,
            #[serde(default = "default_enabled")]
            render_markdown: bool,
        }

        let raw = RawOcrConfig::deserialize(deserializer)?;
        let (default_engine_id, engines) = if let Some(engines) = raw.engines {
            (raw.default_engine_id, engines)
        } else if let Some(legacy_backend) = raw.backend {
            match legacy_backend {
                OcrBackendConfig::SystemNative { language_hint } => (
                    Some("system_native".into()),
                    vec![OcrEngineConfig {
                        id: "system_native".into(),
                        name: default_system_ocr_name().into(),
                        enabled: true,
                        kind: OcrBackendConfig::SystemNative { language_hint },
                    }],
                ),
                OcrBackendConfig::VlmOpenAi {
                    base_url,
                    api_key,
                    model,
                    prompt,
                    active_prompt_id,
                } => {
                    let display_name = if model.trim().is_empty() {
                        "VLM OCR".into()
                    } else {
                        format!("VLM · {}", model.trim())
                    };
                    (
                        Some("vlm_openai".into()),
                        vec![
                            OcrEngineConfig {
                                id: "vlm_openai".into(),
                                name: display_name,
                                enabled: true,
                                kind: OcrBackendConfig::VlmOpenAi {
                                    base_url,
                                    api_key,
                                    model,
                                    prompt,
                                    active_prompt_id,
                                },
                            },
                            OcrEngineConfig {
                                id: "system_native".into(),
                                name: default_system_ocr_name().into(),
                                enabled: false,
                                kind: OcrBackendConfig::SystemNative {
                                    language_hint: None,
                                },
                            },
                        ],
                    )
                }
                OcrBackendConfig::PaddleOcrLocal {
                    variant,
                    download_source,
                } => (
                    Some("paddle_ocr_local".into()),
                    vec![OcrEngineConfig {
                        id: "paddle_ocr_local".into(),
                        name: format!("PP-OCRv6 · {}", variant.short_label()),
                        enabled: true,
                        kind: OcrBackendConfig::PaddleOcrLocal {
                            variant,
                            download_source,
                        },
                    }],
                ),
                OcrBackendConfig::PaddleOcrApi {
                    api_url,
                    token,
                    model,
                    use_doc_orientation_classify,
                    use_doc_unwarping,
                    use_textline_orientation,
                } => (
                    Some("paddle_ocr_api".into()),
                    vec![OcrEngineConfig {
                        id: "paddle_ocr_api".into(),
                        name: "PaddleOCR 官方 API".into(),
                        enabled: true,
                        kind: OcrBackendConfig::PaddleOcrApi {
                            api_url,
                            token,
                            model,
                            use_doc_orientation_classify,
                            use_doc_unwarping,
                            use_textline_orientation,
                        },
                    }],
                ),
                OcrBackendConfig::Mock { fixed_text } => (
                    Some("mock_ocr".into()),
                    vec![OcrEngineConfig {
                        id: "mock_ocr".into(),
                        name: "Mock OCR".into(),
                        enabled: true,
                        kind: OcrBackendConfig::Mock { fixed_text },
                    }],
                ),
            }
        } else {
            (raw.default_engine_id, default_ocr_engines())
        };

        Ok(Self {
            default_engine_id,
            engines,
            default_mode: raw.default_mode,
            output_view: raw.output_view,
            preferred_language: raw.preferred_language,
            render_markdown: raw.render_markdown,
        })
    }
}

pub const fn default_system_ocr_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Apple Vision"
    } else if cfg!(target_os = "windows") {
        "Windows OCR"
    } else {
        "系统原生 OCR"
    }
}

pub fn default_ocr_engines() -> Vec<OcrEngineConfig> {
    vec![OcrEngineConfig {
        id: "system_native".into(),
        name: default_system_ocr_name().into(),
        enabled: true,
        kind: OcrBackendConfig::SystemNative {
            language_hint: None,
        },
    }]
}

impl Default for OcrConfig {
    fn default() -> Self {
        Self {
            default_engine_id: None,
            engines: default_ocr_engines(),
            default_mode: OcrMode::TranslateAndShow,
            output_view: OcrOutputView::Original,
            preferred_language: None,
            render_markdown: true,
        }
    }
}

/// Local PP-OCRv6 model size tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaddleOcrModelVariant {
    /// `PP-OCRv6_small` (~7.7M params, ~31 MB ONNX, 50 languages, higher accuracy).
    #[default]
    Small,
    /// `PP-OCRv6_tiny` (~1.5M params, ~6.2 MB ONNX, 49 languages, ultra-lightweight).
    Tiny,
}

impl PaddleOcrModelVariant {
    pub const ALL: [Self; 2] = [Self::Small, Self::Tiny];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Tiny => "tiny",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Small => "PP-OCRv6_small (7.7M)",
            Self::Tiny => "PP-OCRv6_tiny (1.5M)",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Small => "PP-OCRv6_small（7.7M · 高精度 · ~31MB）",
            Self::Tiny => "PP-OCRv6_tiny（1.5M · 极速轻量 · ~6.2MB）",
        }
    }

    pub const fn det_repo(self) -> &'static str {
        match self {
            Self::Small => "PaddlePaddle/PP-OCRv6_small_det_onnx",
            Self::Tiny => "PaddlePaddle/PP-OCRv6_tiny_det_onnx",
        }
    }

    pub const fn rec_repo(self) -> &'static str {
        match self {
            Self::Small => "PaddlePaddle/PP-OCRv6_small_rec_onnx",
            Self::Tiny => "PaddlePaddle/PP-OCRv6_tiny_rec_onnx",
        }
    }
}

/// Mirror / origin used to download PP-OCRv6 ONNX models and ONNX Runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelDownloadSource {
    /// `ModelScope` (faster in mainland China).
    #[default]
    ModelScope,
    /// `HuggingFace` official repository.
    HuggingFace,
}

impl ModelDownloadSource {
    pub const ALL: [Self; 2] = [Self::ModelScope, Self::HuggingFace];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModelScope => "model_scope",
            Self::HuggingFace => "hugging_face",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::ModelScope => "ModelScope（国内推荐）",
            Self::HuggingFace => "HuggingFace（官方源）",
        }
    }
}

/// Resolves `<config_dir>/models/paddleocr` alongside `config.toml` and `cache.db`.
pub fn default_models_dir_for_config(config_path: &Path) -> PathBuf {
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base.join("models").join("paddleocr")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OcrBackendConfig {
    /// OS-native OCR (Windows `WinRT` / macOS Vision) injected from `slex-platform`.
    SystemNative {
        #[serde(default)]
        language_hint: Option<String>,
    },
    /// OpenAI-compatible Vision LLM endpoint plugged into the same `Image -> Text` OCR trait.
    #[serde(alias = "vlm_openai")]
    VlmOpenAi {
        base_url: String,
        #[serde(default)]
        api_key: String,
        model: String,
        #[serde(default = "default_vlm_ocr_prompt")]
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_prompt_id: Option<String>,
    },
    /// Local offline PP-OCRv6 ONNX engine (`PP-OCRv6_small` 7.7M or `PP-OCRv6_tiny` 1.5M).
    PaddleOcrLocal {
        #[serde(default)]
        variant: PaddleOcrModelVariant,
        #[serde(default)]
        download_source: ModelDownloadSource,
    },
    /// Baidu AI Studio / `PaddleOCR` official serving or async Jobs v2 API (`Kmfl2ycs0` / `Cmkz2m0ma`).
    PaddleOcrApi {
        api_url: String,
        #[serde(default)]
        token: String,
        #[serde(default)]
        model: String,
        #[serde(default)]
        use_doc_orientation_classify: bool,
        #[serde(default)]
        use_doc_unwarping: bool,
        #[serde(default)]
        use_textline_orientation: bool,
    },
    /// Deterministic mock OCR engine for testing and headless UI verification.
    Mock {
        #[serde(default = "default_mock_ocr_text")]
        fixed_text: String,
    },
}

pub fn default_vlm_ocr_prompt() -> String {
    "Extract all visible content from this image accurately as clean Markdown. Preserve headings, lists, tables, and code blocks. Format inline math with $...$ and display equations with $$...$$ (LaTeX/KaTeX). Output only the extracted content without wrapping the whole response in a markdown code fence.".into()
}

fn default_mock_ocr_text() -> String {
    "Hello from Slex Mock OCR".into()
}

impl Default for OcrBackendConfig {
    fn default() -> Self {
        Self::SystemNative {
            language_hint: None,
        }
    }
}

/// Persistent translation & OCR cache configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Cache entry TTL in hours. `0` means entries never expire.
    #[serde(default = "default_cache_ttl_hours")]
    pub ttl_hours: u64,
    /// Maximum number of entries retained per table (translation / OCR) via LRU eviction.
    #[serde(default = "default_cache_max_entries")]
    pub max_entries: u32,
}

const fn default_cache_ttl_hours() -> u64 {
    168
}

const fn default_cache_max_entries() -> u32 {
    2_000
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl_hours: default_cache_ttl_hours(),
            max_entries: default_cache_max_entries(),
        }
    }
}

/// Platform-agnostic hotkey bindings consumed by the App layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyConfig {
    #[serde(default = "default_hk_input")]
    pub translate_input: String,
    #[serde(default = "default_hk_selection")]
    pub translate_selection: String,
    #[serde(default = "default_hk_ocr")]
    pub ocr_translate: String,
    #[serde(default = "default_hk_ocr_silent")]
    pub ocr_silent_copy: String,
    /// When enabled, global hotkeys are ignored while another foreground application is fullscreen.
    #[serde(default = "default_enabled")]
    pub disable_in_fullscreen: bool,
}

fn default_hk_input() -> String {
    "Alt+A".into()
}

fn default_hk_selection() -> String {
    "Alt+D".into()
}

fn default_hk_ocr() -> String {
    "Alt+S".into()
}

fn default_hk_ocr_silent() -> String {
    "Alt+Shift+S".into()
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            translate_input: default_hk_input(),
            translate_selection: default_hk_selection(),
            ocr_translate: default_hk_ocr(),
            ocr_silent_copy: default_hk_ocr_silent(),
            disable_in_fullscreen: true,
        }
    }
}

/// Configurable runtime log verbosity persisted in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    #[must_use]
    pub const fn as_filter_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info,wgpu_core=warn,wgpu_hal=warn,naga=warn",
            Self::Debug => "debug,wgpu_core=warn,wgpu_hal=warn,naga=warn",
            Self::Trace => "trace",
        }
    }
}

/// UI appearance & window behavior preferences persisted alongside backend settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

/// Persisted desktop window position and size (in native physical pixels + display scale,
/// matching Rune's `WindowPlacement` coordinate space).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowPlacement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_window_scale")]
    pub scale: f64,
    #[serde(default)]
    pub maximized: bool,
}

const fn default_window_scale() -> f64 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiConfig {
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default = "default_ui_font_size")]
    pub font_size: u16,
    #[serde(default = "default_ui_mini_width")]
    pub mini_width: u16,
    #[serde(default = "default_enabled")]
    pub default_pinned: bool,
    #[serde(default)]
    pub auto_copy_result: bool,
    #[serde(default = "default_enabled")]
    pub auto_hide_on_blur: bool,
    #[serde(default = "default_ui_opacity_pct")]
    pub window_opacity_pct: u8,
    #[serde(default)]
    pub log_level: LogLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mini_window: Option<SavedWindowPlacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_window: Option<SavedWindowPlacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_window: Option<SavedWindowPlacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_translator_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mini_source_lang: Option<Language>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mini_target_lang: Option<Language>,
}

const fn default_ui_font_size() -> u16 {
    14
}

const fn default_ui_mini_width() -> u16 {
    600
}

const fn default_ui_opacity_pct() -> u8 {
    84
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: ThemePreference::System,
            font_size: default_ui_font_size(),
            mini_width: default_ui_mini_width(),
            default_pinned: true,
            auto_copy_result: false,
            auto_hide_on_blur: true,
            window_opacity_pct: default_ui_opacity_pct(),
            log_level: LogLevel::Info,
            mini_window: None,
            ocr_window: None,
            settings_window: None,
            active_translator_id: None,
            mini_source_lang: None,
            mini_target_lang: None,
        }
    }
}

/// `WebDAV` remote configuration synchronization settings (kept machine-local and excluded from sync payloads).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebDavConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub server_url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_webdav_remote_path")]
    pub remote_path: String,
    #[serde(default)]
    pub auto_upload_on_change: bool,
    #[serde(default)]
    pub auto_pull_on_startup: bool,
}

pub fn default_webdav_remote_path() -> String {
    "slex/config.toml".into()
}

impl WebDavConfig {
    /// Returns `true` when all fields match `WebDavConfig::default()`.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Returns `true` when `server_url` is a valid `http://` or `https://` URL without
    /// embedded credentials, query parameters, or fragments.
    pub fn is_configured(&self) -> bool {
        crate::webdav::validate_server_url(&self.server_url).is_ok()
    }
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server_url: String::new(),
            username: String::new(),
            password: String::new(),
            remote_path: default_webdav_remote_path(),
            auto_upload_on_change: false,
            auto_pull_on_startup: false,
        }
    }
}

/// Crash-safe, concurrency-safe TOML configuration persistence.
pub struct ConfigStore;

impl ConfigStore {
    /// Loads configuration from `path`, returning `AppConfig::default()` ONLY when the file
    /// genuinely does not exist (`ErrorKind::NotFound`). Permission and I/O errors are surfaced.
    pub fn load_or_default(path: &Path) -> CoreResult<AppConfig> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(AppConfig::default()),
            Err(e) => return Err(CoreError::Io(e)),
        };

        let mut cfg = toml::from_str::<AppConfig>(&raw)
            .map_err(|e| CoreError::Config(format!("failed to parse {}: {e}", path.display())))?;
        cfg.migrate_legacy();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates, serializes `config` to TOML, flushes via `sync_all`, and atomically replaces `path`.
    pub fn save_atomic(path: &Path, config: &AppConfig) -> CoreResult<()> {
        config.validate()?;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let serialized = toml::to_string_pretty(config)
            .map_err(|e| CoreError::Config(format!("failed to serialize config: {e}")))?;

        let pid = std::process::id();
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp_path = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;

        let write_result = (|| -> std::io::Result<()> {
            file.write_all(serialized.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);

        if let Err(e) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(e));
        }

        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(e));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn roundtrip_atomic_config_save_and_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");

        assert_eq!(
            ConfigStore::load_or_default(&path).unwrap(),
            AppConfig::default()
        );

        let mut cfg = AppConfig::default();
        cfg.network.timeout_secs = 45;
        cfg.network.proxy_url = Some("http://127.0.0.1:7890".into());
        cfg.text_clean.split_identifiers = true;

        ConfigStore::save_atomic(&path, &cfg).unwrap();
        let loaded = ConfigStore::load_or_default(&path).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn rejects_duplicate_provider_ids() {
        let mut cfg = AppConfig::default();
        cfg.translators.push(cfg.translators[0].clone());
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("duplicate translator id"));
    }

    #[test]
    fn rejects_duplicate_ocr_engine_ids() {
        let mut cfg = AppConfig::default();
        cfg.ocr.engines.push(cfg.ocr.engines[0].clone());
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("duplicate ocr engine id"));
    }

    #[test]
    fn legacy_single_ocr_backend_migrates_to_engines_list() {
        let legacy_vlm: AppConfig = toml::from_str(
            r#"
[ocr]
default_mode = "silent_copy_to_clipboard"

[ocr.backend]
type = "vlm_openai"
base_url = "https://api.openai.com/v1"
api_key = "sk-legacy"
model = "gpt-4o-mini"
prompt = "extract"
"#,
        )
        .unwrap();
        assert_eq!(legacy_vlm.ocr.default_mode, OcrMode::SilentCopyToClipboard);
        assert_eq!(legacy_vlm.ocr.engines.len(), 2);
        assert_eq!(legacy_vlm.ocr.engines[0].id, "vlm_openai");
        assert!(legacy_vlm.ocr.engines[0].enabled);
        assert_eq!(legacy_vlm.ocr.engines[1].id, "system_native");
        assert!(!legacy_vlm.ocr.engines[1].enabled);
        assert_eq!(
            legacy_vlm.ocr.resolve_default_engine_id(),
            Some("vlm_openai")
        );
    }

    #[test]
    fn hotkey_disable_in_fullscreen_defaults_and_persists() {
        let legacy: AppConfig = toml::from_str(
            r#"
[hotkeys]
translate_input = "Alt+Q"
"#,
        )
        .unwrap();
        assert!(legacy.hotkeys.disable_in_fullscreen);
        assert_eq!(legacy.hotkeys.translate_input, "Alt+Q");

        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = AppConfig::default();
        cfg.hotkeys.disable_in_fullscreen = false;
        ConfigStore::save_atomic(&path, &cfg).unwrap();
        let loaded = ConfigStore::load_or_default(&path).unwrap();
        assert!(!loaded.hotkeys.disable_in_fullscreen);
    }

    #[test]
    fn ocr_config_defaults_and_persists_render_markdown() {
        let legacy: AppConfig = toml::from_str("[ocr]\n").unwrap();
        assert!(legacy.ocr.render_markdown);

        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = AppConfig::default();
        cfg.ocr.render_markdown = false;
        ConfigStore::save_atomic(&path, &cfg).unwrap();
        let loaded = ConfigStore::load_or_default(&path).unwrap();
        assert!(!loaded.ocr.render_markdown);
    }

    #[test]
    fn validate_enforces_required_fields_only_for_enabled_openai_and_vlm() {
        // Default config has disabled empty custom OpenAI and must validate cleanly.
        let base = AppConfig::default();
        assert!(base.validate().is_ok());

        // Disabled VLM with empty fields also validates cleanly.
        let mut disabled_vlm = base.clone();
        disabled_vlm.ocr.engines.push(OcrEngineConfig {
            id: "vlm_empty".into(),
            name: "VLM OCR".into(),
            enabled: false,
            kind: OcrBackendConfig::VlmOpenAi {
                base_url: String::new(),
                api_key: String::new(),
                model: String::new(),
                prompt: default_vlm_ocr_prompt(),
                active_prompt_id: None,
            },
        });
        assert!(disabled_vlm.validate().is_ok());

        // Enabled OpenAI translator missing base_url, model, or whitespace-only must fail.
        for (url, model) in [
            ("", ""),
            ("", "gpt-4o-mini"),
            ("https://api.openai.com/v1", ""),
            ("   ", "   "),
        ] {
            let mut cfg = base.clone();
            cfg.translators.push(TranslatorConfig {
                id: "oai_bad".into(),
                name: "Bad OpenAI".into(),
                enabled: true,
                kind: TranslatorKind::OpenAi {
                    base_url: url.into(),
                    api_key: String::new(),
                    model: model.into(),
                    system_prompt: default_llm_system_prompt(),
                    user_prompt_template: default_llm_user_prompt(),
                    active_prompt_id: None,
                    temperature: default_temperature(),
                    stream: true,
                },
            });
            assert!(
                cfg.validate().is_err(),
                "expected enabled OpenAI with url={url:?}, model={model:?} to fail validation"
            );
        }

        // Enabled VLM OCR missing base_url, model, or whitespace-only must fail.
        for (url, model) in [
            ("", ""),
            ("", "gpt-4o-mini"),
            ("https://api.openai.com/v1", ""),
            ("   ", "\t "),
        ] {
            let mut cfg = base.clone();
            cfg.ocr.engines.push(OcrEngineConfig {
                id: "vlm_bad".into(),
                name: "Bad VLM".into(),
                enabled: true,
                kind: OcrBackendConfig::VlmOpenAi {
                    base_url: url.into(),
                    api_key: String::new(),
                    model: model.into(),
                    prompt: default_vlm_ocr_prompt(),
                    active_prompt_id: None,
                },
            });
            assert!(
                cfg.validate().is_err(),
                "expected enabled VLM with url={url:?}, model={model:?} to fail validation"
            );
        }
    }

    #[test]
    fn prompt_presets_roundtrip_resolve_and_validate() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut cfg = AppConfig::default();
        cfg.prompts.translation.push(TranslationPromptPreset {
            id: "academic".into(),
            name: "学术论文".into(),
            system_prompt: "Translate in formal academic tone.".into(),
            user_prompt_template: "Paper ({source}->{target}): {text}".into(),
        });
        cfg.prompts.ocr.push(OcrPromptPreset {
            id: "math_only".into(),
            name: "仅公式".into(),
            prompt: "Extract only LaTeX equations.".into(),
        });
        if let TranslatorKind::OpenAi {
            active_prompt_id, ..
        } = &mut cfg.translators[1].kind
        {
            *active_prompt_id = Some("academic".into());
        }

        ConfigStore::save_atomic(&path, &cfg).unwrap();
        let loaded = ConfigStore::load_or_default(&path).unwrap();
        assert_eq!(loaded, cfg);

        // Resolve matching preset, None (default), and stale/deleted preset ID.
        assert_eq!(
            loaded
                .prompts
                .resolve_translation_prompt(Some("academic"), "fb_sys", "fb_usr"),
            (
                "Translate in formal academic tone.",
                "Paper ({source}->{target}): {text}"
            )
        );
        assert_eq!(
            loaded
                .prompts
                .resolve_translation_prompt(None, "fb_sys", "fb_usr"),
            ("fb_sys", "fb_usr")
        );
        assert_eq!(
            loaded
                .prompts
                .resolve_translation_prompt(Some("deleted_id"), "fb_sys", "fb_usr"),
            ("fb_sys", "fb_usr")
        );
        assert_eq!(
            loaded
                .prompts
                .resolve_ocr_prompt(Some("math_only"), "fb_ocr"),
            "Extract only LaTeX equations."
        );
        assert_eq!(
            loaded.prompts.resolve_ocr_prompt(None, "fb_ocr"),
            "fb_ocr"
        );
        assert_eq!(
            loaded.prompts.resolve_ocr_prompt(Some("missing"), "fb_ocr"),
            "fb_ocr"
        );

        // Reject duplicate preset IDs, whitespace-padded IDs, empty names, missing `{text}`, and blank OCR prompts.
        let mut dup = cfg.clone();
        dup.prompts
            .translation
            .push(dup.prompts.translation[0].clone());
        assert!(dup.validate().is_err());

        let mut padded_id = cfg.clone();
        padded_id.prompts.translation[0].id = " academic ".into();
        assert!(padded_id.validate().is_err());

        let mut missing_text = cfg.clone();
        missing_text.prompts.translation[0].user_prompt_template = "Translate to Chinese".into();
        assert!(missing_text.validate().is_err());

        let mut blank_ocr_prompt = cfg.clone();
        blank_ocr_prompt.prompts.ocr[0].prompt = "   ".into();
        assert!(blank_ocr_prompt.validate().is_err());

        let mut empty_name = cfg;
        empty_name.prompts.ocr[0].name = "   ".into();
        assert!(empty_name.validate().is_err());
    }

    #[test]
    fn legacy_v070_paddle_async_jobs_config_without_model_migrates_on_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let legacy_toml = r#"
schema_version = 1

[ocr]
[[ocr.engines]]
id = "paddle_ocr_api"
name = "PaddleOCR 官方 API"
enabled = true
type = "paddle_ocr_api"
api_url = "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs"
token = "test-token"
use_doc_orientation_classify = false
use_doc_unwarping = false
use_textline_orientation = false
"#;
        fs::write(&path, legacy_toml).unwrap();

        let loaded = ConfigStore::load_or_default(&path).unwrap();
        let eng = loaded
            .ocr
            .engines
            .iter()
            .find(|e| e.id == "paddle_ocr_api")
            .unwrap();
        match &eng.kind {
            OcrBackendConfig::PaddleOcrApi { api_url, model, .. } => {
                assert_eq!(api_url, "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs");
                assert_eq!(model, "PP-OCRv5");
            }
            other => panic!("expected PaddleOcrApi, got {other:?}"),
        }
    }
}
