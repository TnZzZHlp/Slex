use std::time::Duration;

use futures_util::StreamExt;
use reqwest::redirect::Policy;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::config::{
    AppConfig, CONFIG_SCHEMA_VERSION, NetworkConfig, ProxyMode, WebDavConfig,
    default_webdav_remote_path,
};
use crate::error::{CoreError, CoreResult};
use crate::http::read_error_body_bounded;

/// Maximum allowed remote `config.toml` size (2 MiB) for both upload and download.
pub const MAX_REMOTE_CONFIG_BYTES: usize = 2 * 1024 * 1024;
/// Maximum allowed `PROPFIND` `207 Multi-Status` XML response size (256 KiB).
const MAX_PROPFIND_BODY_BYTES: usize = 256 * 1024;

const MAX_SAME_ORIGIN_REDIRECTS: usize = 3;
const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
const KNOWN_TOP_KEYS: &[&str] = &[
    "schema_version",
    "language",
    "text_clean",
    "network",
    "translators",
    "ocr",
    "cache",
    "hotkeys",
    "ui",
    "prompts",
    "webdav",
];

const KNOWN_SECTION_FIELDS: &[(&str, &[&str], &[&str])] = &[
    (
        "language",
        &[
            "default_source",
            "default_target",
            "primary_target",
            "secondary_target",
        ],
        &[
            "default_source",
            "default_target",
            "primary_target",
            "secondary_target",
        ],
    ),
    (
        "text_clean",
        &[
            "merge_line_breaks",
            "split_identifiers",
            "normalize_whitespace",
            "trim",
        ],
        &[
            "merge_line_breaks",
            "split_identifiers",
            "normalize_whitespace",
            "trim",
        ],
    ),
    (
        "network",
        &[
            "timeout_secs",
            "connect_timeout_secs",
            "proxy_mode",
            "proxy_url",
        ],
        &["timeout_secs", "connect_timeout_secs", "proxy_mode"],
    ),
    (
        "ocr",
        &[
            "default_engine_id",
            "engines",
            "backend",
            "default_mode",
            "output_view",
            "preferred_language",
            "render_markdown",
        ],
        &["engines", "default_mode", "output_view", "render_markdown"],
    ),
    (
        "cache",
        &["enabled", "ttl_hours", "max_entries"],
        &["enabled", "ttl_hours", "max_entries"],
    ),
    (
        "hotkeys",
        &[
            "translate_input",
            "translate_selection",
            "ocr_translate",
            "ocr_silent_copy",
            "disable_in_fullscreen",
        ],
        &[
            "translate_input",
            "translate_selection",
            "ocr_translate",
            "ocr_silent_copy",
            "disable_in_fullscreen",
        ],
    ),
    (
        "ui",
        &[
            "theme",
            "font_size",
            "mini_width",
            "default_pinned",
            "auto_copy_result",
            "auto_hide_on_blur",
            "window_opacity_pct",
            "log_level",
            "mini_window",
            "ocr_window",
            "settings_window",
            "active_translator_id",
            "mini_source_lang",
            "mini_target_lang",
        ],
        &[
            "theme",
            "font_size",
            "mini_width",
            "default_pinned",
            "auto_copy_result",
            "auto_hide_on_blur",
            "window_opacity_pct",
            "log_level",
        ],
    ),
];

/// Normalized identity of a `WebDAV` sync destination (excludes password).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WebDavTargetIdentity {
    pub server_url: String,
    pub username: String,
    pub remote_path: String,
}

impl WebDavTargetIdentity {
    /// Builds a normalized target identity from `WebDavConfig`.
    pub fn from_config(cfg: &WebDavConfig) -> Self {
        let server_url = validate_server_url(&cfg.server_url)
            .map_or_else(|_| cfg.server_url.trim().to_string(), |u| u.to_string());
        let remote_path = parse_remote_path_segments(&cfg.remote_path)
            .map_or_else(|_| cfg.remote_path.trim().to_string(), |segs| segs.join("/"));
        Self {
            server_url,
            username: cfg.username.trim().to_string(),
            remote_path,
        }
    }
}

/// Result metadata returned after a successful `WebDAV` upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebDavUploadResult {
    pub synced_hash: String,
    pub bytes: usize,
}

/// Result returned after a successful `WebDAV` download.
#[derive(Debug, Clone)]
pub struct WebDavDownloadResult {
    pub config: AppConfig,
    pub remote_toml: String,
    pub synced_hash: String,
}

/// Strips machine-local fields (desktop window placements and `WebDAV` credentials/settings)
/// so they are never uploaded to the remote `WebDAV` server.
pub fn prepare_sync_payload(local: &AppConfig) -> AppConfig {
    let mut sanitized = local.clone();
    sanitized.ui.mini_window = None;
    sanitized.ui.ocr_window = None;
    sanitized.ui.settings_window = None;
    sanitized.webdav = WebDavConfig::default();
    sanitized
}

/// Merges a pulled remote configuration onto `local`, preserving machine-local window placements
/// and local `[webdav]` settings, and validates the resulting configuration.
pub fn merge_pulled_config(local: &AppConfig, mut remote: AppConfig) -> CoreResult<AppConfig> {
    remote.ui.mini_window = local.ui.mini_window;
    remote.ui.ocr_window = local.ui.ocr_window;
    remote.ui.settings_window = local.ui.settings_window;
    remote.webdav = local.webdav.clone();
    remote.validate()?;
    Ok(remote)
}

/// Parses a pulled remote TOML string, validates its structure and schema version, and merges
/// it onto `local`, preserving machine-local window placements and `[webdav]` settings.
pub fn parse_and_merge_pulled_toml(local: &AppConfig, remote_toml: &str) -> CoreResult<AppConfig> {
    let remote = validate_remote_toml(remote_toml)?;
    merge_pulled_config(local, remote)
}

/// Computes a deterministic `blake3` hex digest over the syncable subset of `AppConfig`.
///
/// Changes to machine-local fields (`ui.*_window`, `webdav`) do not affect this hash.
pub fn syncable_config_hash(cfg: &AppConfig) -> CoreResult<String> {
    let sanitized = prepare_sync_payload(cfg);
    let toml_text = toml::to_string_pretty(&sanitized)
        .map_err(|e| CoreError::Config(format!("failed to serialize syncable config: {e}")))?;
    Ok(blake3::hash(toml_text.as_bytes()).to_hex().to_string())
}

/// Serializes the syncable subset of `AppConfig` to pretty TOML along with its content hash.
///
/// Enforces the same size, schema, and proxy validation rules as `download_config` so an
/// uploaded config is guaranteed to be downloadable.
pub fn serialize_sync_payload(cfg: &AppConfig) -> CoreResult<(String, String)> {
    cfg.validate()?;
    let sanitized = prepare_sync_payload(cfg);
    let toml_text = toml::to_string_pretty(&sanitized)
        .map_err(|e| CoreError::Config(format!("failed to serialize syncable config: {e}")))?;
    if toml_text.len() > MAX_REMOTE_CONFIG_BYTES {
        return Err(CoreError::WebDav(format!(
            "同步配置大小超过上限（{} MiB），无法上传",
            MAX_REMOTE_CONFIG_BYTES / (1024 * 1024)
        )));
    }
    let _ = validate_remote_toml(&toml_text)?;
    let hash = blake3::hash(toml_text.as_bytes()).to_hex().to_string();
    Ok((toml_text, hash))
}

/// Validates and parses a remote `WebDAV` configuration TOML payload without leaking raw values.
pub fn validate_remote_toml(raw_text: &str) -> CoreResult<AppConfig> {
    if raw_text.trim().is_empty() {
        return Err(CoreError::WebDav("远端配置文件为空，已中止拉取".into()));
    }
    let table = toml::from_str::<toml::Table>(raw_text)
        .map_err(|_| CoreError::WebDav("远端配置文件 TOML 语法无效".into()))?;

    // Check schema_version first so unsupported future versions always report a version error.
    if let Some(version_val) = table.get("schema_version") {
        let Some(version_int) = version_val.as_integer() else {
            return Err(CoreError::WebDav("远端配置版本字段类型无效".into()));
        };
        if version_int <= 0 || version_int > i64::from(CONFIG_SCHEMA_VERSION) {
            return Err(CoreError::WebDav(
                "远端配置版本不受当前客户端支持，请先升级 Slex".into(),
            ));
        }
    }

    // Reject unknown top-level keys to prevent partial/foreign TOML files from resetting local config.
    if table
        .keys()
        .any(|k| !KNOWN_TOP_KEYS.contains(&k.as_str()))
    {
        return Err(CoreError::WebDav(
            "远端文件包含未识别的顶层配置项，已中止拉取".into(),
        ));
    }

    // Reject empty known sections, unknown keys, or truncated sections missing required fields (P1-1).
    for (section, allowed_fields, required_fields) in KNOWN_SECTION_FIELDS {
        let Some(sec_tbl) = table.get(*section).and_then(toml::Value::as_table) else {
            return Err(CoreError::WebDav(
                "远端文件缺少必要的 Slex 配置节，已中止拉取".into(),
            ));
        };
        if sec_tbl.is_empty()
            || sec_tbl
                .keys()
                .any(|k| !allowed_fields.contains(&k.as_str()))
        {
            return Err(CoreError::WebDav(
                "远端文件包含空配置节或未识别字段，已中止拉取".into(),
            ));
        }
        if !required_fields
            .iter()
            .all(|req| sec_tbl.contains_key(*req))
        {
            return Err(CoreError::WebDav(
                "远端配置文件存在残缺配置节，已中止拉取".into(),
            ));
        }
    }

    // Require schema_version and a non-empty translators array.
    if !table.contains_key("schema_version") {
        return Err(CoreError::WebDav(
            "远端文件缺少 schema_version，已中止拉取".into(),
        ));
    }
    let has_translators = table
        .get("translators")
        .and_then(toml::Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    if !has_translators {
        return Err(CoreError::WebDav(
            "远端文件缺少必要的翻译来源配置，已中止拉取".into(),
        ));
    }

    // Strictly validate nested `translators` and `ocr.engines` item fields so typos (e.g. `api_keey`)
    // or missing `enabled` flags are never silently defaulted (P1-1).
    if let Some(translators) = table.get("translators").and_then(toml::Value::as_array) {
        for item in translators {
            validate_translator_item_table(item)?;
        }
    }
    if let Some(engines) = table
        .get("ocr")
        .and_then(toml::Value::as_table)
        .and_then(|ocr| ocr.get("engines"))
        .and_then(toml::Value::as_array)
    {
        if engines.is_empty() {
            return Err(CoreError::WebDav(
                "远端文件缺少有效的 OCR 引擎配置，已中止拉取".into(),
            ));
        }
        for item in engines {
            validate_ocr_engine_item_table(item)?;
        }
    } else {
        return Err(CoreError::WebDav(
            "远端文件缺少有效的 OCR 引擎配置，已中止拉取".into(),
        ));
    }

    if let Some(prompts_val) = table.get("prompts") {
        validate_prompts_table(prompts_val)?;
    }

    let mut remote_cfg = toml::from_str::<AppConfig>(raw_text)
        .map_err(|_| CoreError::WebDav("远端配置文件字段类型或结构无效".into()))?;
    remote_cfg.migrate_legacy();
    // Check enabled VLM OCR / OpenAI required fields before generic validate() so users receive
    // specific Chinese diagnostics while staying symmetrical with AppConfig::validate().
    for eng in &remote_cfg.ocr.engines {
        if eng.enabled {
            match &eng.kind {
                crate::config::OcrBackendConfig::VlmOpenAi {
                    base_url, model, ..
                } if base_url.trim().is_empty() || model.trim().is_empty() => {
                    return Err(CoreError::WebDav(
                        "已启用的 VLM OCR 引擎缺少接口地址或模型名称".into(),
                    ));
                }
                crate::config::OcrBackendConfig::PaddleOcrApi {
                    api_url,
                    token,
                    model,
                    ..
                } if crate::ocr::paddle_api::validate_paddle_api_config(
                    api_url,
                    !token.trim().is_empty(),
                    model,
                )
                .is_err() =>
                {
                    return Err(CoreError::WebDav(
                        "已启用的 PaddleOCR API 引擎配置无效（请检查接口地址与模型名称）".into(),
                    ));
                }
                _ => {}
            }
        }
    }
    for tr in &remote_cfg.translators {
        if tr.enabled
            && let crate::config::TranslatorKind::OpenAi {
                base_url, model, ..
            } = &tr.kind
            && (base_url.trim().is_empty() || model.trim().is_empty())
        {
            return Err(CoreError::WebDav(
                "已启用的 OpenAI 翻译来源缺少接口地址或模型名称".into(),
            ));
        }
    }
    remote_cfg.validate().map_err(|_| {
        CoreError::WebDav("远端配置参数校验未通过（可能存在重复 ID 或越界参数）".into())
    })?;
    // Pre-validate network proxy settings without echoing untrusted proxy strings (P1-4, P2-4).
    if remote_cfg.network.effective_proxy_mode() == ProxyMode::Custom {
        let Some(proxy_url) = remote_cfg
            .network
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(CoreError::WebDav(
                "远端配置启用了自定义代理但缺少代理地址，已中止拉取".into(),
            ));
        };
        if Url::parse(proxy_url).is_err() {
            return Err(CoreError::WebDav("远端配置的代理设置无效，已中止拉取".into()));
        }
    }
    if crate::http::build_http_client(&remote_cfg.network).is_err() {
        return Err(CoreError::WebDav("远端配置的代理设置无效，已中止拉取".into()));
    }
    Ok(remote_cfg)
}

fn validate_translator_item_table(val: &toml::Value) -> CoreResult<()> {
    let Some(tbl) = val.as_table() else {
        return Err(CoreError::WebDav("远端翻译来源配置格式无效".into()));
    };
    let Some(kind) = tbl.get("type").and_then(toml::Value::as_str) else {
        return Err(CoreError::WebDav("远端翻译来源缺少类型字段".into()));
    };
    let (allowed, required): (&[&str], &[&str]) = match kind {
        "open_ai" => (
            &[
                "id",
                "name",
                "enabled",
                "type",
                "base_url",
                "api_key",
                "model",
                "system_prompt",
                "user_prompt_template",
                "active_prompt_id",
                "temperature",
                "stream",
            ],
            &[
                "id",
                "name",
                "enabled",
                "type",
                "base_url",
                "api_key",
                "model",
                "system_prompt",
                "user_prompt_template",
                "temperature",
                "stream",
            ],
        ),
        "google" => (
            &["id", "name", "enabled", "type", "endpoint"],
            &["id", "name", "enabled", "type", "endpoint"],
        ),
        "deep_l" => (
            &[
                "id",
                "name",
                "enabled",
                "type",
                "endpoint",
                "api_key",
                "is_deeplx",
            ],
            &[
                "id",
                "name",
                "enabled",
                "type",
                "endpoint",
                "api_key",
                "is_deeplx",
            ],
        ),
        "mock" => (
            &[
                "id",
                "name",
                "enabled",
                "type",
                "latency_ms",
                "chunk_delay_ms",
                "simulate_error",
            ],
            &[
                "id",
                "name",
                "enabled",
                "type",
                "latency_ms",
                "chunk_delay_ms",
            ],
        ),
        _ => return Err(CoreError::WebDav("远端翻译来源包含未识别的类型".into())),
    };
    if tbl.keys().any(|k| !allowed.contains(&k.as_str()))
        || !required.iter().all(|req| tbl.contains_key(*req))
    {
        return Err(CoreError::WebDav(
            "远端翻译来源配置包含未识别或缺失字段，已中止拉取".into(),
        ));
    }
    Ok(())
}

fn validate_ocr_engine_item_table(val: &toml::Value) -> CoreResult<()> {
    let Some(tbl) = val.as_table() else {
        return Err(CoreError::WebDav("远端 OCR 引擎配置格式无效".into()));
    };
    let Some(kind) = tbl.get("type").and_then(toml::Value::as_str) else {
        return Err(CoreError::WebDav("远端 OCR 引擎缺少类型字段".into()));
    };
    let (allowed, required): (&[&str], &[&str]) = match kind {
        "system_native" => (
            &["id", "name", "enabled", "type", "language_hint"],
            &["id", "name", "enabled", "type"],
        ),
        "vlm_open_ai" | "vlm_openai" => (
            &[
                "id",
                "name",
                "enabled",
                "type",
                "base_url",
                "api_key",
                "model",
                "prompt",
                "active_prompt_id",
            ],
            &[
                "id", "name", "enabled", "type", "base_url", "api_key", "model", "prompt",
            ],
        ),
        "paddle_ocr_local" => (
            &[
                "id",
                "name",
                "enabled",
                "type",
                "variant",
                "download_source",
            ],
            &["id", "name", "enabled", "type"],
        ),
        "paddle_ocr_api" => (
            &[
                "id",
                "name",
                "enabled",
                "type",
                "api_url",
                "token",
                "model",
                "use_doc_orientation_classify",
                "use_doc_unwarping",
                "use_textline_orientation",
            ],
            &["id", "name", "enabled", "type", "api_url"],
        ),
        "mock" => (
            &["id", "name", "enabled", "type", "fixed_text"],
            &["id", "name", "enabled", "type", "fixed_text"],
        ),
        _ => return Err(CoreError::WebDav("远端 OCR 引擎包含未识别的类型".into())),
    };
    if tbl.keys().any(|k| !allowed.contains(&k.as_str()))
        || !required.iter().all(|req| tbl.contains_key(*req))
    {
        return Err(CoreError::WebDav(
            "远端 OCR 引擎配置包含未识别或缺失字段，已中止拉取".into(),
        ));
    }
    Ok(())
}

fn validate_prompts_table(val: &toml::Value) -> CoreResult<()> {
    const ALLOWED_PROMPT_SECTIONS: &[&str] = &["translation", "ocr"];
    const TRANS_FIELDS: &[&str] = &["id", "name", "system_prompt", "user_prompt_template"];
    const OCR_FIELDS: &[&str] = &["id", "name", "prompt"];

    let Some(tbl) = val.as_table() else {
        return Err(CoreError::WebDav("远端 Prompt 预设配置格式无效".into()));
    };
    if tbl
        .keys()
        .any(|k| !ALLOWED_PROMPT_SECTIONS.contains(&k.as_str()))
    {
        return Err(CoreError::WebDav(
            "远端 Prompt 预设包含未识别字段，已中止拉取".into(),
        ));
    }
    if let Some(trans_val) = tbl.get("translation") {
        let Some(arr) = trans_val.as_array() else {
            return Err(CoreError::WebDav(
                "远端翻译 Prompt 预设格式无效，已中止拉取".into(),
            ));
        };
        for item in arr {
            let Some(item_tbl) = item.as_table() else {
                return Err(CoreError::WebDav(
                    "远端翻译 Prompt 预设条目格式无效，已中止拉取".into(),
                ));
            };
            if item_tbl
                .keys()
                .any(|k| !TRANS_FIELDS.contains(&k.as_str()))
                || !TRANS_FIELDS.iter().all(|req| item_tbl.contains_key(*req))
            {
                return Err(CoreError::WebDav(
                    "远端翻译 Prompt 预设包含未识别或缺失字段，已中止拉取".into(),
                ));
            }
        }
    }
    if let Some(ocr_val) = tbl.get("ocr") {
        let Some(arr) = ocr_val.as_array() else {
            return Err(CoreError::WebDav(
                "远端 OCR Prompt 预设格式无效，已中止拉取".into(),
            ));
        };
        for item in arr {
            let Some(item_tbl) = item.as_table() else {
                return Err(CoreError::WebDav(
                    "远端 OCR Prompt 预设条目格式无效，已中止拉取".into(),
                ));
            };
            if item_tbl.keys().any(|k| !OCR_FIELDS.contains(&k.as_str()))
                || !OCR_FIELDS.iter().all(|req| item_tbl.contains_key(*req))
            {
                return Err(CoreError::WebDav(
                    "远端 OCR Prompt 预设包含未识别或缺失字段，已中止拉取".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Validates and normalizes a `WebDAV` server base URL.
pub fn validate_server_url(raw: &str) -> CoreResult<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::WebDav("请先填写 WebDAV 服务器地址".into()));
    }
    let mut url = Url::parse(trimmed).map_err(|_| {
        CoreError::WebDav("WebDAV 服务器地址格式无效，请填写合法的 http:// 或 https:// 地址".into())
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CoreError::WebDav(
            "WebDAV 服务器地址必须以 http:// 或 https:// 开头".into(),
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(CoreError::WebDav("WebDAV 服务器地址缺少有效主机名".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CoreError::WebDav(
            "服务器地址中请勿内嵌用户名或密码，请使用下方独立输入框".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CoreError::WebDav(
            "WebDAV 服务器地址不支持查询参数（?）或锚点（#）".into(),
        ));
    }
    if !url.path().ends_with('/') {
        let mut path = url.path().to_string();
        path.push('/');
        url.set_path(&path);
    }
    Ok(url)
}

/// Tests connectivity, authentication, and `WebDAV` capability against the configured server.
pub async fn test_connection(
    cfg: &WebDavConfig,
    network: &NetworkConfig,
    cancel: &CancellationToken,
) -> CoreResult<String> {
    let base_url = validate_server_url(&cfg.server_url)?;
    let client = build_webdav_http_client(network, true)?;

    let propfind_method = Method::from_bytes(b"PROPFIND")
        .map_err(|e| CoreError::WebDav(format!("invalid PROPFIND method: {e}")))?;
    let req = apply_auth(
        client
            .request(propfind_method, base_url.clone())
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(PROPFIND_BODY),
        cfg,
    );
    let resp = send_with_cancel(req, cancel, "连接测试").await?;
    let status = resp.status();

    if status == StatusCode::METHOD_NOT_ALLOWED {
        let fallback_req = apply_auth(client.request(Method::OPTIONS, base_url.clone()), cfg);
        let fallback_resp = send_with_cancel(fallback_req, cancel, "连接测试").await?;
        let fallback_status = fallback_resp.status();
        if fallback_status.is_success() {
            let has_valid_dav_header = fallback_resp
                .headers()
                .get("dav")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| !v.trim().is_empty());
            if !has_valid_dav_header {
                return Err(CoreError::WebDav(
                    "连接失败：服务器响应成功，但未声明 WebDAV 能力（缺少 DAV 响应头）".into(),
                ));
            }
            // Verify credentials with an authenticated HEAD probe when credentials are set,
            // requiring a 2xx response since some servers allow anonymous OPTIONS (P2-5, P2-6).
            if !cfg.username.trim().is_empty() || !cfg.password.is_empty() {
                let auth_probe = apply_auth(client.head(base_url), cfg);
                let probe_resp = send_with_cancel(auth_probe, cancel, "鉴权测试").await?;
                if !probe_resp.status().is_success() {
                    return Err(map_http_error(probe_resp, cancel, "连接测试").await);
                }
            }
            return Ok("WebDAV 连接成功".into());
        }
        return Err(map_http_error(fallback_resp, cancel, "连接测试").await);
    }

    if status == StatusCode::MULTI_STATUS {
        let final_url = resp.url().clone();
        let raw_bytes =
            read_body_bounded(resp, MAX_PROPFIND_BODY_BYTES, "WebDAV 目录响应", cancel).await?;
        let body = String::from_utf8_lossy(&raw_bytes);
        if !validate_propfind_207_body(&body, &final_url, true) {
            return Err(CoreError::WebDav(
                "连接测试失败：WebDAV 服务器未返回有效的目录 Multi-Status 响应".into(),
            ));
        }
        return Ok("WebDAV 连接成功".into());
    }

    Err(map_http_error(resp, cancel, "连接测试").await)
}

/// Uploads the sanitized syncable `AppConfig` TOML to the configured `WebDAV` remote path.
///
/// Mutating requests (`PUT` / `MKCOL`) strictly disallow HTTP redirects so sensitive config
/// payloads are never forwarded to another host or downgraded.
/// `retry_cancel` aborts follow-up `MKCOL` / retry `PUT` calls when the user switches targets
/// or disables sync, without cancelling an already-dispatched `PUT` on the wire.
pub async fn upload_config(
    app_cfg: &AppConfig,
    cancel: &CancellationToken,
) -> CoreResult<WebDavUploadResult> {
    upload_config_with_retry_cancel(app_cfg, cancel, cancel).await
}

/// Same as [`upload_config`] with a separate `retry_cancel` token for follow-up `MKCOL` / retry `PUT`.
pub async fn upload_config_with_retry_cancel(
    app_cfg: &AppConfig,
    cancel: &CancellationToken,
    retry_cancel: &CancellationToken,
) -> CoreResult<WebDavUploadResult> {
    if retry_cancel.is_cancelled() || cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let base_url = validate_server_url(&app_cfg.webdav.server_url)?;
    let segments = parse_remote_path_segments(&app_cfg.webdav.remote_path)?;
    let remote_url = build_remote_url(&base_url, &segments, false)?;
    let (payload, synced_hash) = serialize_sync_payload(app_cfg)?;
    let bytes = payload.len();

    let mutating_client = build_webdav_http_client(&app_cfg.network, false)?;
    if retry_cancel.is_cancelled() || cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    let resp = put_payload(
        &mutating_client,
        &remote_url,
        &payload,
        &app_cfg.webdav,
        cancel,
    )
    .await?;
    let status = resp.status();
    if is_put_success(status) {
        info!(bytes, "uploaded config to WebDAV");
        return Ok(WebDavUploadResult { synced_hash, bytes });
    }

    if (status == StatusCode::NOT_FOUND || status == StatusCode::CONFLICT) && segments.len() > 1 {
        if retry_cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        debug!(
            status = status.as_u16(),
            "WebDAV parent directory missing, running MKCOL"
        );
        ensure_parent_collections(
            &mutating_client,
            &base_url,
            &segments,
            &app_cfg.webdav,
            cancel,
            retry_cancel,
        )
        .await?;
        if retry_cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let retry_resp = put_payload(
            &mutating_client,
            &remote_url,
            &payload,
            &app_cfg.webdav,
            cancel,
        )
        .await?;
        if is_put_success(retry_resp.status()) {
            info!(bytes, "uploaded config to WebDAV after MKCOL");
            return Ok(WebDavUploadResult { synced_hash, bytes });
        }
        return Err(map_http_error(retry_resp, cancel, "上传配置").await);
    }

    Err(map_http_error(resp, cancel, "上传配置").await)
}

/// Downloads and validates a remote `AppConfig` TOML from the configured `WebDAV` path.
pub async fn download_config(
    cfg: &WebDavConfig,
    network: &NetworkConfig,
    cancel: &CancellationToken,
) -> CoreResult<WebDavDownloadResult> {
    let base_url = validate_server_url(&cfg.server_url)?;
    let segments = parse_remote_path_segments(&cfg.remote_path)?;
    let remote_url = build_remote_url(&base_url, &segments, false)?;

    let client = build_webdav_http_client(network, true)?;
    let req = apply_auth(client.get(remote_url), cfg);
    let resp = send_with_cancel(req, cancel, "拉取配置").await?;
    let status = resp.status();

    if status == StatusCode::NOT_FOUND {
        return Err(CoreError::WebDav(
            "远端尚未找到配置文件，请先上传配置或检查远端路径".into(),
        ));
    }
    if status != StatusCode::OK {
        return Err(map_http_error(resp, cancel, "拉取配置").await);
    }

    let raw_bytes =
        read_body_bounded(resp, MAX_REMOTE_CONFIG_BYTES, "远端配置文件", cancel).await?;
    let raw_text = String::from_utf8(raw_bytes)
        .map_err(|_| CoreError::WebDav("远端配置文件不是有效的 UTF-8 文本".into()))?;
    let remote_cfg = validate_remote_toml(&raw_text)?;
    let (canonical_toml, synced_hash) = serialize_sync_payload(&remote_cfg)?;

    info!(bytes = raw_text.len(), "downloaded config from WebDAV");
    Ok(WebDavDownloadResult {
        config: remote_cfg,
        remote_toml: canonical_toml,
        synced_hash,
    })
}

const fn is_put_success(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::OK | StatusCode::CREATED | StatusCode::NO_CONTENT
    )
}

/// Validates a `PROPFIND` `207 Multi-Status` XML body with case-sensitive, element-by-element
/// scoped `DAV:` namespace tracking and `DAV:href` path matching (P2-6, P2-7):
/// - Preserves XML case sensitivity for prefixes and namespace URI `"DAV:"`.
/// - Walks every child element in order without skipping intermediate containers, so namespace
///   rebindings on any intermediate element are respected.
/// - Verifies `DAV:multistatus` -> `DAV:response` (with matching `DAV:href`) -> `DAV:propstat`
///   containing BOTH a `DAV:status` starting with HTTP 200 AND (when `require_collection` is `true`)
///   `DAV:prop` -> `DAV:resourcetype` -> `DAV:collection`.
fn validate_propfind_207_body(body: &str, expected_url: &Url, require_collection: bool) -> bool {
    let root_ns: Vec<String> = Vec::new();
    let Some((ms_ns, ms_inner)) = parse_root_dav_element(body, "multistatus", &root_ns) else {
        return false;
    };

    for child in XmlChildren::new(ms_inner, &ms_ns) {
        if !child.is_dav("response") {
            continue;
        }
        let mut href_matches = false;
        let mut has_valid_propstat = false;
        for resp_child in XmlChildren::new(child.inner, &child.dav_prefixes) {
            if resp_child.is_dav("href") {
                if href_matches_url(resp_child.inner, expected_url) {
                    href_matches = true;
                }
                continue;
            }
            if !resp_child.is_dav("propstat") {
                continue;
            }
            let mut has_200_status = false;
            let mut has_dav_collection = false;
            for ps_child in XmlChildren::new(resp_child.inner, &resp_child.dav_prefixes) {
                if ps_child.is_dav("status") {
                    let mut parts = ps_child.inner.split_whitespace();
                    let proto = parts.next().unwrap_or("");
                    let code = parts.next().unwrap_or("");
                    if (proto.eq_ignore_ascii_case("HTTP/1.1")
                        || proto.eq_ignore_ascii_case("HTTP/1.0")
                        || proto.eq_ignore_ascii_case("HTTP/2")
                        || proto.eq_ignore_ascii_case("HTTP/2.0"))
                        && code == "200"
                    {
                        has_200_status = true;
                    }
                } else if require_collection && ps_child.is_dav("prop") {
                    for prop_child in XmlChildren::new(ps_child.inner, &ps_child.dav_prefixes) {
                        if prop_child.is_dav("resourcetype") {
                            for rt_child in
                                XmlChildren::new(prop_child.inner, &prop_child.dav_prefixes)
                            {
                                if rt_child.is_dav("collection") {
                                    has_dav_collection = true;
                                }
                            }
                        }
                    }
                }
            }
            if has_200_status && (!require_collection || has_dav_collection) {
                has_valid_propstat = true;
            }
        }
        if href_matches && has_valid_propstat {
            return true;
        }
    }
    false
}

fn href_matches_url(raw_href: &str, expected_url: &Url) -> bool {
    let decoded = decode_xml_text(raw_href.trim());
    let expected_path = normalize_path_str(expected_url.path());
    if let Ok(abs_url) = Url::parse(&decoded) {
        let same_origin = abs_url.scheme() == expected_url.scheme()
            && abs_url.host_str() == expected_url.host_str()
            && abs_url.port_or_known_default() == expected_url.port_or_known_default();
        return same_origin && normalize_path_str(abs_url.path()) == expected_path;
    }
    normalize_path_str(&decoded) == expected_path
}

fn normalize_path_str(path: &str) -> &str {
    let without_trailing = path.trim_end_matches('/');
    if without_trailing.is_empty() {
        "/"
    } else {
        without_trailing
    }
}

/// Unwraps `<![CDATA[...]]>` sections and decodes predefined & numeric XML character references.
fn decode_xml_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(cdata_start) = rest.find("<![CDATA[") {
            out.push_str(&decode_xml_entities(&rest[..cdata_start]));
            let after_open = &rest[cdata_start + "<![CDATA[".len()..];
            if let Some(cdata_end) = after_open.find("]]>") {
                out.push_str(&after_open[..cdata_end]);
                rest = &after_open[cdata_end + "]]>".len()..];
            } else {
                out.push_str(&decode_xml_entities(&rest[cdata_start..]));
                break;
            }
        } else {
            out.push_str(&decode_xml_entities(rest));
            break;
        }
    }
    out
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let Some(semi) = after_amp.find(';') else {
            out.push('&');
            rest = after_amp;
            continue;
        };
        let entity = &after_amp[..semi];
        let decoded = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity.strip_prefix('#').and_then(|num| {
                let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X'))
                {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    num.parse::<u32>().ok()?
                };
                char::from_u32(code)
            }),
        };
        if let Some(ch) = decoded {
            out.push(ch);
        } else {
            out.push('&');
            out.push_str(entity);
            out.push(';');
        }
        rest = &after_amp[semi + 1..];
    }
    out.push_str(rest);
    out
}

struct XmlChild<'a> {
    prefix: &'a str,
    local: &'a str,
    inner: &'a str,
    dav_prefixes: Vec<String>,
}

impl XmlChild<'_> {
    fn is_dav(&self, local_name: &str) -> bool {
        self.local == local_name && self.dav_prefixes.iter().any(|p| p == self.prefix)
    }
}

struct XmlChildren<'a> {
    rest: &'a str,
    inherited_dav: &'a [String],
}

impl<'a> XmlChildren<'a> {
    const fn new(inner: &'a str, inherited_dav: &'a [String]) -> Self {
        Self {
            rest: inner,
            inherited_dav,
        }
    }
}

impl<'a> Iterator for XmlChildren<'a> {
    type Item = XmlChild<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let lt = self.rest.find('<')?;
            let after_lt = &self.rest[lt + 1..];
            if let Some(after_comment) = after_lt.strip_prefix("!--") {
                let end = after_comment.find("-->")?;
                self.rest = &after_comment[end + 3..];
                continue;
            }
            if let Some(after_cdata) = after_lt.strip_prefix("![CDATA[") {
                let end = after_cdata.find("]]>")?;
                self.rest = &after_cdata[end + 3..];
                continue;
            }
            let gt = find_tag_end(after_lt)?;
            let tag_header = &after_lt[..gt];
            let after_open = &after_lt[gt + 1..];
            if tag_header.starts_with('/')
                || tag_header.starts_with('?')
                || tag_header.starts_with('!')
            {
                self.rest = after_open;
                continue;
            }
            let self_closing = tag_header.ends_with('/');
            let header_no_slash = tag_header.trim_end_matches('/');
            let (tag_name, attrs) = header_no_slash
                .find(char::is_whitespace)
                .map_or((header_no_slash, ""), |ws| {
                    (&header_no_slash[..ws], &header_no_slash[ws..])
                });
            let (prefix, local) = tag_name
                .rsplit_once(':')
                .map_or(("", tag_name), |(p, l)| (p, l));
            let Some(dav_prefixes) = apply_xmlns_scope(self.inherited_dav, attrs) else {
                // Malformed XML attributes invalidate the entire element tree (P2-6).
                self.rest = "";
                return None;
            };
            if self_closing {
                self.rest = after_open;
                return Some(XmlChild {
                    prefix,
                    local,
                    inner: "",
                    dav_prefixes,
                });
            }
            let (inner, tail) = find_matching_close(after_open, tag_name)?;
            self.rest = tail;
            return Some(XmlChild {
                prefix,
                local,
                inner,
                dav_prefixes,
            });
        }
    }
}

fn parse_root_dav_element<'a>(
    xml: &'a str,
    local_name: &str,
    inherited: &'a [String],
) -> Option<(Vec<String>, &'a str)> {
    let child = XmlChildren::new(xml, inherited).next()?;
    child
        .is_dav(local_name)
        .then_some((child.dav_prefixes, child.inner))
}

/// Finds the matching `</tag_name>` accounting for nested `<tag_name ...>` elements.
fn find_matching_close<'a>(after_open: &'a str, tag_name: &str) -> Option<(&'a str, &'a str)> {
    let mut depth: usize = 1;
    let mut pos: usize = 0;
    while let Some(rel_lt) = after_open[pos..].find('<') {
        let abs_lt = pos + rel_lt;
        let slice = &after_open[abs_lt + 1..];
        if let Some(after_comment) = slice.strip_prefix("!--") {
            let end = after_comment.find("-->")?;
            pos = abs_lt + 1 + 3 + end + 3;
            continue;
        }
        let gt = find_tag_end(slice)?;
        let header = &slice[..gt];
        let next_pos = abs_lt + 1 + gt + 1;
        if let Some(close_name) = header.strip_prefix('/') {
            if close_name.trim() == tag_name {
                depth -= 1;
                if depth == 0 {
                    return Some((&after_open[..abs_lt], &after_open[next_pos..]));
                }
            }
        } else if !header.starts_with('?') && !header.starts_with('!') && !header.ends_with('/') {
            let open_name = header.split_whitespace().next().unwrap_or("");
            if open_name == tag_name {
                depth += 1;
            }
        }
        pos = next_pos;
    }
    None
}

/// Finds the closing `>` of an XML tag while skipping `>` characters inside quoted attribute values.
fn find_tag_end(after_lt: &str) -> Option<usize> {
    let mut in_quote: Option<u8> = None;
    for (i, b) in after_lt.bytes().enumerate() {
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            in_quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}

/// Applies case-sensitive `xmlns` / `xmlns:prefix` attribute declarations onto `inherited`
/// DAV-bound prefixes using a strict quote-aware XML attribute parser.
/// Returns `None` if `attrs` contains malformed XML attribute syntax (e.g. stray `/foo`,
/// missing `=`, unquoted value, or unclosed quote).
fn apply_xmlns_scope(inherited: &[String], attrs: &str) -> Option<Vec<String>> {
    let mut active = inherited.to_vec();
    let mut seen_attr_names: Vec<&str> = Vec::new();
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'"'
            && bytes[i] != b'\''
        {
            i += 1;
        }
        if i == name_start {
            return None;
        }
        let attr_name = &attrs[name_start..i];
        // Duplicate attribute names on the same element are ill-formed XML (P2-5).
        if seen_attr_names.contains(&attr_name) {
            return None;
        }
        seen_attr_names.push(attr_name);
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return None;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        i += 1; // skip opening quote
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let attr_val = attrs[val_start..i].trim();
        i += 1; // skip closing quote

        let prefix = if attr_name == "xmlns" {
            Some(String::new())
        } else {
            attr_name.strip_prefix("xmlns:").map(str::to_string)
        };
        if let Some(p) = prefix {
            if attr_val == "DAV:" {
                if !active.contains(&p) {
                    active.push(p);
                }
            } else {
                active.retain(|existing| existing != &p);
            }
        }
    }
    Some(active)
}

fn build_webdav_http_client(
    cfg: &NetworkConfig,
    allow_same_origin_redirects: bool,
) -> CoreResult<Client> {
    let redirect_policy = if allow_same_origin_redirects {
        Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_SAME_ORIGIN_REDIRECTS {
                return attempt.error("too many redirects");
            }
            let Some(orig) = attempt.previous().first() else {
                return attempt.stop();
            };
            let next = attempt.url();
            let same_origin = next.scheme() == orig.scheme()
                && next.host_str() == orig.host_str()
                && next.port_or_known_default() == orig.port_or_known_default();
            if same_origin {
                attempt.follow()
            } else {
                attempt.error("blocked cross-origin or scheme-downgrade redirect")
            }
        })
    } else {
        Policy::none()
    };

    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs.max(1)))
        .read_timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
        .redirect(redirect_policy)
        .user_agent("Slex/0.2");

    match cfg.effective_proxy_mode() {
        ProxyMode::Direct => {
            builder = builder.no_proxy();
        }
        ProxyMode::Custom => {
            let Some(proxy_url) = cfg
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(CoreError::WebDav(
                    "已选择自定义代理，请先填写有效的代理地址".into(),
                ));
            };
            if Url::parse(proxy_url).is_err() {
                return Err(CoreError::WebDav("自定义代理地址格式无效".into()));
            }
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|_| CoreError::WebDav("自定义代理地址格式无效".into()))?;
            builder = builder.proxy(proxy);
        }
        ProxyMode::System => {}
    }

    builder
        .build()
        .map_err(|_| CoreError::Network("failed to build WebDAV HTTP client".into()))
}

fn apply_auth(req: RequestBuilder, cfg: &WebDavConfig) -> RequestBuilder {
    let user = cfg.username.trim();
    if user.is_empty() && cfg.password.is_empty() {
        req
    } else {
        req.basic_auth(user, Some(&cfg.password))
    }
}

async fn put_payload(
    client: &Client,
    url: &Url,
    payload: &str,
    cfg: &WebDavConfig,
    cancel: &CancellationToken,
) -> CoreResult<Response> {
    let req = apply_auth(
        client
            .put(url.clone())
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(payload.to_owned()),
        cfg,
    );
    send_with_cancel(req, cancel, "上传配置").await
}

async fn ensure_parent_collections(
    client: &Client,
    base_url: &Url,
    segments: &[String],
    cfg: &WebDavConfig,
    cancel: &CancellationToken,
    retry_cancel: &CancellationToken,
) -> CoreResult<()> {
    let mkcol = Method::from_bytes(b"MKCOL")
        .map_err(|e| CoreError::WebDav(format!("invalid MKCOL method: {e}")))?;
    let propfind = Method::from_bytes(b"PROPFIND")
        .map_err(|e| CoreError::WebDav(format!("invalid PROPFIND method: {e}")))?;

    let parent_count = segments.len().saturating_sub(1);
    for depth in 1..=parent_count {
        if retry_cancel.is_cancelled() || cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let dir_url = build_remote_url(base_url, &segments[..depth], true)?;
        let req = apply_auth(client.request(mkcol.clone(), dir_url.clone()), cfg);
        let resp = send_with_cancel(req, cancel, "创建远端目录").await?;
        let status = resp.status();
        if matches!(
            status,
            StatusCode::CREATED | StatusCode::OK | StatusCode::NO_CONTENT
        ) {
            continue;
        }
        // RFC 4918 §9.3.1: 405 indicates a resource already exists at the Request-URI,
        // or the server forbids MKCOL. Verify with PROPFIND Depth: 0 that it is a collection.
        if status == StatusCode::METHOD_NOT_ALLOWED {
            if retry_cancel.is_cancelled() || cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let probe_req = apply_auth(
                client
                    .request(propfind.clone(), dir_url.clone())
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml; charset=utf-8")
                    .body(PROPFIND_BODY),
                cfg,
            );
            let probe_resp = send_with_cancel(probe_req, cancel, "校验远端目录").await?;
            if probe_resp.status() == StatusCode::MULTI_STATUS {
                let final_url = probe_resp.url().clone();
                let raw_bytes = read_body_bounded(
                    probe_resp,
                    MAX_PROPFIND_BODY_BYTES,
                    "WebDAV 目录响应",
                    cancel,
                )
                .await?;
                let body = String::from_utf8_lossy(&raw_bytes);
                if validate_propfind_207_body(&body, &final_url, true) {
                    continue;
                }
                return Err(CoreError::WebDav(
                    "创建远端目录失败：目标路径已存在但不是有效的 WebDAV 目录".into(),
                ));
            }
            return Err(map_http_error(probe_resp, cancel, "校验远端目录").await);
        }
        return Err(map_http_error(resp, cancel, "创建远端目录").await);
    }
    Ok(())
}

async fn send_with_cancel(
    req: RequestBuilder,
    cancel: &CancellationToken,
    action: &str,
) -> CoreResult<Response> {
    tokio::select! {
        () = cancel.cancelled() => Err(CoreError::Cancelled),
        res = req.send() => res.map_err(|e| {
            let sanitized = e.without_url();
            if sanitized.is_timeout() {
                CoreError::WebDav(format!("{action}超时，请检查网络连接或代理设置"))
            } else if sanitized.is_redirect() {
                CoreError::WebDav(format!("{action}被安全策略拒绝：不支持跨源或降级重定向"))
            } else if sanitized.is_connect() {
                CoreError::WebDav(format!("{action}失败：无法连接到 WebDAV 服务器"))
            } else {
                CoreError::WebDav(format!("{action}网络错误：{sanitized}"))
            }
        }),
    }
}

async fn read_body_bounded(
    response: Response,
    max_bytes: usize,
    resource_label: &str,
    cancel: &CancellationToken,
) -> CoreResult<Vec<u8>> {
    let mut buf = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let maybe_chunk = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            chunk = stream.next() => chunk,
        };
        let Some(chunk_res) = maybe_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|e| {
            let sanitized = e.without_url();
            CoreError::WebDav(format!("读取远端响应失败：{sanitized}"))
        })?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            let limit_str = if max_bytes >= 1024 * 1024 {
                format!("{} MiB", max_bytes / (1024 * 1024))
            } else {
                format!("{} KiB", max_bytes / 1024)
            };
            return Err(CoreError::WebDav(format!(
                "{resource_label}超过大小上限（{limit_str}）"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn map_http_error(resp: Response, cancel: &CancellationToken, action: &str) -> CoreError {
    let status = resp.status();
    // Drain bounded body without echoing raw server response text to avoid leaking sensitive data.
    let _ = read_error_body_bounded(resp, cancel).await;
    let code = status.as_u16();
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            CoreError::WebDav(format!("{action}鉴权失败（HTTP {code}），请检查用户名或密码"))
        }
        StatusCode::NOT_FOUND => {
            CoreError::WebDav(format!("{action}失败：远端路径不存在（HTTP 404）"))
        }
        StatusCode::METHOD_NOT_ALLOWED => {
            CoreError::WebDav(format!("{action}失败：服务器不支持该 WebDAV 操作（HTTP 405）"))
        }
        StatusCode::CONFLICT => {
            CoreError::WebDav(format!("{action}失败：远端目录冲突或父目录不存在（HTTP 409）"))
        }
        s if s.is_redirection() => CoreError::WebDav(format!(
            "{action}失败：服务器返回重定向（HTTP {code}），请检查服务器地址与远端路径"
        )),
        s if s.is_server_error() => {
            CoreError::WebDav(format!("{action}失败：WebDAV 服务器内部错误（HTTP {code}）"))
        }
        _ => CoreError::WebDav(format!("{action}失败：服务器返回异常状态（HTTP {code}）")),
    }
}

fn parse_remote_path_segments(raw: &str) -> CoreResult<Vec<String>> {
    let effective = if raw.trim().is_empty() {
        default_webdav_remote_path()
    } else {
        raw.trim().to_string()
    };
    let mut segments = Vec::new();
    for seg in effective.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(CoreError::WebDav(
                "远端文件路径不能包含 '..' 上级目录跳转".into(),
            ));
        }
        segments.push(seg.to_string());
    }
    if segments.is_empty() {
        return Err(CoreError::WebDav("请填写有效的远端配置文件路径".into()));
    }
    Ok(segments)
}

fn build_remote_url(base_url: &Url, segments: &[String], trailing_slash: bool) -> CoreResult<Url> {
    let mut url = base_url.clone();
    {
        let mut path_segs = url
            .path_segments_mut()
            .map_err(|()| CoreError::WebDav("WebDAV 服务器地址不支持路径拼接".into()))?;
        path_segs.pop_if_empty();
        for seg in segments {
            path_segs.push(seg);
        }
        if trailing_slash {
            path_segs.push("");
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::config::{SavedWindowPlacement, ThemePreference};

    #[test]
    fn sync_payload_excludes_all_local_windows_and_webdav() {
        let mut local = AppConfig::default();
        local.ui.theme = ThemePreference::Dark;
        let p = SavedWindowPlacement {
            x: 100,
            y: 200,
            width: 600,
            height: 400,
            scale: 2.0,
            maximized: false,
        };
        local.ui.mini_window = Some(p);
        local.ui.ocr_window = Some(p);
        local.ui.settings_window = Some(p);
        local.webdav = WebDavConfig {
            enabled: true,
            server_url: "https://dav.example.com/dav/".into(),
            username: "alice".into(),
            password: "secret-password".into(),
            remote_path: "slex/config.toml".into(),
            auto_upload_on_change: true,
            auto_pull_on_startup: true,
        };

        let payload = prepare_sync_payload(&local);
        assert_eq!(payload.ui.theme, ThemePreference::Dark);
        assert!(payload.ui.mini_window.is_none());
        assert!(payload.ui.ocr_window.is_none());
        assert!(payload.ui.settings_window.is_none());
        assert_eq!(payload.webdav, WebDavConfig::default());

        let (toml_str, _) = serialize_sync_payload(&local).unwrap();
        assert!(!toml_str.contains("secret-password"));
        assert!(!toml_str.contains("dav.example.com"));
        assert!(!toml_str.contains("[webdav]"));
    }

    #[test]
    fn merge_pulled_config_preserves_all_local_windows_and_webdav() {
        let mut local = AppConfig::default();
        let p1 = SavedWindowPlacement {
            x: 50,
            y: 60,
            width: 580,
            height: 360,
            scale: 1.5,
            maximized: false,
        };
        local.ui.mini_window = Some(p1);
        local.ui.ocr_window = Some(p1);
        local.ui.settings_window = Some(p1);
        local.webdav.enabled = true;
        local.webdav.server_url = "https://dav.local/".into();
        local.webdav.password = "keep-me".into();

        let mut remote = AppConfig::default();
        remote.ui.theme = ThemePreference::Dark;
        remote.ui.font_size = 16;
        remote.ui.mini_window = Some(SavedWindowPlacement {
            x: 999,
            y: 999,
            width: 800,
            height: 600,
            scale: 1.0,
            maximized: true,
        });
        remote.webdav.password = "remote-overwrite".into();

        let merged = merge_pulled_config(&local, remote).unwrap();
        assert_eq!(merged.ui.theme, ThemePreference::Dark);
        assert_eq!(merged.ui.font_size, 16);
        assert_eq!(merged.ui.mini_window, local.ui.mini_window);
        assert_eq!(merged.ui.ocr_window, local.ui.ocr_window);
        assert_eq!(merged.ui.settings_window, local.ui.settings_window);
        assert_eq!(merged.webdav, local.webdav);
    }

    #[test]
    fn syncable_hash_ignores_webdav_and_window_placement() {
        let mut cfg1 = AppConfig::default();
        let h1 = syncable_config_hash(&cfg1).unwrap();

        cfg1.webdav.server_url = "https://dav.example.com/".into();
        cfg1.webdav.password = "pw".into();
        cfg1.ui.mini_window = Some(SavedWindowPlacement {
            x: 1,
            y: 2,
            width: 500,
            height: 300,
            scale: 1.0,
            maximized: false,
        });
        let h2 = syncable_config_hash(&cfg1).unwrap();
        assert_eq!(h1, h2);

        cfg1.ui.theme = ThemePreference::Dark;
        let h3 = syncable_config_hash(&cfg1).unwrap();
        assert_ne!(h1, h3);
    }

    #[test]
    fn validates_urls_paths_and_rejects_bad_inputs() {
        assert!(validate_server_url("ftp://example.com").is_err());
        assert!(validate_server_url("").is_err());
        assert!(validate_server_url("https://").is_err());
        assert!(validate_server_url("https://user:pass@example.com/dav").is_err());
        assert!(validate_server_url("https://example.com/dav?token=abc").is_err());
        assert!(validate_server_url("https://example.com/dav#frag").is_err());
        assert!(validate_server_url("HTTPS://Example.COM/dav/nested").is_ok());

        assert!(parse_remote_path_segments("../secret.toml").is_err());
        assert!(parse_remote_path_segments("slex/../config.toml").is_err());

        let base = validate_server_url("https://dav.example.com/dav/root").unwrap();
        let url = build_remote_url(
            &base,
            &parse_remote_path_segments("/slex/中文 my#config?1.toml").unwrap(),
            false,
        )
        .unwrap();
        assert!(url.as_str().starts_with("https://dav.example.com/dav/root/slex/"));
        assert!(url.query().is_none());
        assert!(url.fragment().is_none());
    }

    #[test]
    fn rejects_empty_unrelated_minimal_oversized_and_future_schema_toml() {
        assert!(validate_remote_toml("").is_err());
        assert!(validate_remote_toml("# just a comment\n   ").is_err());
        assert!(validate_remote_toml("unrelated_key = 123\n").is_err());
        assert!(validate_remote_toml("schema_version = 1\n").is_err());
        assert!(validate_remote_toml("[ui]\n").is_err());
        assert!(validate_remote_toml("[network]\nunrelated = \"value\"\n").is_err());
        assert!(validate_remote_toml("[ui]\nfont_size = 16\nunknown = \"x\"\n").is_err());

        // Full valid config with future schema_version=999 must hit the version check without echoing 999.
        let (mut valid_toml, _) = serialize_sync_payload(&AppConfig::default()).unwrap();
        valid_toml = valid_toml.replacen("schema_version = 1", "schema_version = 999", 1);
        let ver_err = validate_remote_toml(&valid_toml).unwrap_err().to_string();
        assert!(ver_err.contains("版本"), "expected version error, got: {ver_err}");
        assert!(!ver_err.contains("999"));

        // Invalid custom proxy without `://` must be rejected symmetrically on BOTH upload and download
        // without echoing the raw proxy string (P1-2, P1-4).
        let mut bad_proxy_cfg = AppConfig::default();
        bad_proxy_cfg.network.proxy_mode = ProxyMode::Custom;
        bad_proxy_cfg.network.proxy_url = Some("secret-proxy-token-without-scheme".into());
        assert!(serialize_sync_payload(&bad_proxy_cfg).is_err());
        let bad_proxy_toml = toml::to_string_pretty(&prepare_sync_payload(&bad_proxy_cfg)).unwrap();
        let proxy_err = validate_remote_toml(&bad_proxy_toml).unwrap_err().to_string();
        assert!(proxy_err.contains("代理"));
        assert!(!proxy_err.contains("secret-proxy-token-without-scheme"));

        // Typo in nested translator field (`api_keey`), NaN temperature, and custom proxy with empty URL must all be rejected.
        let (full_valid, _) = serialize_sync_payload(&AppConfig::default()).unwrap();
        let typo_toml = full_valid.replacen("api_key =", "api_keey =", 1);
        assert!(validate_remote_toml(&typo_toml).is_err());

        let nan_temp_toml = full_valid.replacen("temperature = 0.2", "temperature = nan", 1);
        assert!(validate_remote_toml(&nan_temp_toml).is_err());

        let mut empty_custom_proxy = AppConfig::default();
        empty_custom_proxy.network.proxy_mode = ProxyMode::Custom;
        empty_custom_proxy.network.proxy_url = Some("   ".into());
        assert!(serialize_sync_payload(&empty_custom_proxy).is_err());

        // Truncated [ui] section missing required fields must be rejected (P1-1).
        let mut tbl: toml::Table = toml::from_str(&full_valid).unwrap();
        if let Some(ui_tbl) = tbl.get_mut("ui").and_then(toml::Value::as_table_mut) {
            ui_tbl.retain(|k, _| k == "theme");
        }
        let truncated_ui = toml::to_string_pretty(&tbl).unwrap();
        let trunc_err = validate_remote_toml(&truncated_ui).unwrap_err().to_string();
        assert!(trunc_err.contains("残缺"), "got: {trunc_err}");

        // Partial config with empty translators or missing sections must be rejected (P1-1).
        assert!(validate_remote_toml(
            "schema_version = 1\ntranslators = []\n[ui]\nfont_size = 14\n[language]\ndefault_source = \"auto\"\n"
        ).is_err());

        // Syntax, enum, and duplicate-ID errors must hit their exact error branch and NEVER leak raw values.
        let bad_syntax = "api_key = \"sk-super-secret-leak-check\" =\n";
        let err1 = validate_remote_toml(bad_syntax).unwrap_err().to_string();
        assert!(err1.contains("语法无效"), "got: {err1}");
        assert!(!err1.contains("sk-super-secret-leak-check"));

        let (base_valid, _) = serialize_sync_payload(&AppConfig::default()).unwrap();
        let bad_enum = base_valid.replacen("theme = \"system\"", "theme = \"sk-secret-enum-value\"", 1);
        let err2 = validate_remote_toml(&bad_enum).unwrap_err().to_string();
        assert!(err2.contains("字段类型或结构无效"), "got: {err2}");
        assert!(!err2.contains("sk-secret-enum-value"));

        let mut dup_cfg = AppConfig::default();
        dup_cfg.translators[0].id = "sk-secret-dup-id".into();
        dup_cfg.translators[1].id = "sk-secret-dup-id".into();
        let bad_dup = toml::to_string_pretty(&prepare_sync_payload(&dup_cfg)).unwrap();
        let err3 = validate_remote_toml(&bad_dup).unwrap_err().to_string();
        assert!(err3.contains("参数校验未通过"), "got: {err3}");
        assert!(!err3.contains("sk-secret-dup-id"));

        // Upload payload exceeding 2 MiB is rejected symmetrically.
        let mut huge_cfg = AppConfig::default();
        if let crate::config::TranslatorKind::OpenAi { system_prompt, .. } =
            &mut huge_cfg.translators[1].kind
        {
            *system_prompt = "x".repeat(MAX_REMOTE_CONFIG_BYTES + 1024);
        }
        let err = serialize_sync_payload(&huge_cfg).unwrap_err().to_string();
        assert!(err.contains("超过上限"));
    }

    #[allow(clippy::struct_excessive_bools)]
    #[derive(Default)]
    struct MockDavState {
        files: HashMap<String, Vec<u8>>,
        dirs: HashSet<String>,
        mkcol_log: Vec<String>,
        require_auth: Option<String>,
        propfind_405: bool,
        options_without_dav: bool,
        put_404_when_missing_parent: bool,
        redirect_put_to: Option<String>,
        get_status_override: Option<&'static str>,
        propfind_207_error_body: bool,
        forbid_mkcol: bool,
    }

    async fn spawn_mock_dav_server(state: Arc<Mutex<MockDavState>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_str.lines();
                    let req_line = lines.next().unwrap_or("");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");

                    let mut content_len = 0usize;
                    let mut auth_header: Option<String> = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("authorization") {
                                auth_header = Some(v.trim().to_string());
                            }
                        }
                    }

                    while buf.len() < header_end + content_len {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = buf[header_end..header_end + content_len].to_vec();

                    let (status_line, extra_headers, resp_body) = {
                        let mut st = state.lock().unwrap();
                        if let Some(expected) = &st.require_auth
                            && auth_header.as_deref() != Some(expected.as_str())
                        {
                            (
                                "HTTP/1.1 401 Unauthorized",
                                String::new(),
                                b"secret-server-echo".to_vec(),
                            )
                        } else {
                            match method {
                                "PROPFIND" => {
                                    if st.propfind_405 {
                                        (
                                            "HTTP/1.1 405 Method Not Allowed",
                                            String::new(),
                                            Vec::new(),
                                        )
                                    } else if st.propfind_207_error_body {
                                        (
                                            "HTTP/1.1 207 Multi-Status",
                                            String::new(),
                                            b"<multistatus><response><status>HTTP/1.1 403 Forbidden</status></response></multistatus>".to_vec(),
                                        )
                                    } else {
                                        let norm = path.trim_end_matches('/');
                                        if norm.is_empty() || st.dirs.contains(norm) {
                                            (
                                                "HTTP/1.1 207 Multi-Status",
                                                String::new(),
                                                format!(
                                                    "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>{path}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"
                                                )
                                                .into_bytes(),
                                            )
                                        } else {
                                            (
                                                "HTTP/1.1 404 Not Found",
                                                String::new(),
                                                Vec::new(),
                                            )
                                        }
                                    }
                                }
                                "OPTIONS" => {
                                    let hdrs = if st.options_without_dav {
                                        // Plain HTTP server advertising GET/PUT without DAV header
                                        "Allow: OPTIONS, GET, PUT\r\n".into()
                                    } else {
                                        "DAV: 1, 2\r\nAllow: OPTIONS, GET, PUT, PROPFIND, MKCOL\r\n"
                                            .into()
                                    };
                                    ("HTTP/1.1 200 OK", hdrs, Vec::new())
                                }
                                "MKCOL" => {
                                    let dir = path.trim_end_matches('/').to_string();
                                    st.mkcol_log.push(dir.clone());
                                    if st.forbid_mkcol {
                                        ("HTTP/1.1 403 Forbidden", String::new(), Vec::new())
                                    } else if st.dirs.contains(&dir) {
                                        (
                                            "HTTP/1.1 405 Method Not Allowed",
                                            String::new(),
                                            Vec::new(),
                                        )
                                    } else {
                                        let parent =
                                            dir.rsplit_once('/').map_or("", |(p, _)| p);
                                        if !parent.is_empty() && !st.dirs.contains(parent) {
                                            ("HTTP/1.1 409 Conflict", String::new(), Vec::new())
                                        } else {
                                            st.dirs.insert(dir);
                                            ("HTTP/1.1 201 Created", String::new(), Vec::new())
                                        }
                                    }
                                }
                                "PUT" => {
                                    if let Some(target) = &st.redirect_put_to {
                                        (
                                            "HTTP/1.1 307 Temporary Redirect",
                                            format!("Location: {target}\r\n"),
                                            Vec::new(),
                                        )
                                    } else {
                                        let parent = path
                                            .rsplit_once('/')
                                            .map_or("", |(p, _)| p)
                                            .to_string();
                                        if !parent.is_empty() && !st.dirs.contains(&parent) {
                                            if st.put_404_when_missing_parent {
                                                ("HTTP/1.1 404 Not Found", String::new(), Vec::new())
                                            } else {
                                                ("HTTP/1.1 409 Conflict", String::new(), Vec::new())
                                            }
                                        } else {
                                            st.files.insert(path.to_string(), body);
                                            ("HTTP/1.1 201 Created", String::new(), Vec::new())
                                        }
                                    }
                                }
                                "GET" => st.get_status_override.map_or_else(
                                    || {
                                        st.files.get(path).map_or_else(
                                            || {
                                                (
                                                    "HTTP/1.1 404 Not Found",
                                                    String::new(),
                                                    b"not found".to_vec(),
                                                )
                                            },
                                            |data| ("HTTP/1.1 200 OK", String::new(), data.clone()),
                                        )
                                    },
                                    |override_status| {
                                        // Return a valid TOML body on 206 so the test proves the
                                        // status check (not empty-body check) rejects 206!
                                        let body = if override_status.contains("206") {
                                            st.files.get(path).cloned().unwrap_or_default()
                                        } else {
                                            Vec::new()
                                        };
                                        (override_status, String::new(), body)
                                    },
                                ),
                                _ => ("HTTP/1.1 405 Method Not Allowed", String::new(), Vec::new()),
                            }
                        }
                    };

                    let resp_head = format!(
                        "{status_line}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = socket.write_all(resp_head.as_bytes()).await;
                    let _ = socket.write_all(&resp_body).await;
                });
            }
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn webdav_test_upload_recursive_mkcol_and_download_roundtrip() {
        use base64::Engine;
        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("user:pass123")
        );
        let state = Arc::new(Mutex::new(MockDavState {
            require_auth: Some(expected_auth),
            ..MockDavState::default()
        }));
        let base_url = spawn_mock_dav_server(Arc::clone(&state)).await;
        let cancel = CancellationToken::new();

        let mut cfg = AppConfig::default();
        cfg.network.proxy_mode = ProxyMode::Direct;
        cfg.ui.theme = ThemePreference::Dark;
        cfg.ui.font_size = 16;
        cfg.webdav = WebDavConfig {
            enabled: true,
            server_url: base_url.clone(),
            username: "user".into(),
            password: "wrong".into(),
            remote_path: "nested/slex/config.toml".into(),
            auto_upload_on_change: false,
            auto_pull_on_startup: false,
        };

        // Wrong password fails with auth error and does not leak raw response body
        let err = test_connection(&cfg.webdav, &cfg.network, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("鉴权失败"));
        assert!(!err.contains("secret-server-echo"));

        // Correct password succeeds
        cfg.webdav.password = "pass123".into();
        let msg = test_connection(&cfg.webdav, &cfg.network, &cancel)
            .await
            .unwrap();
        assert!(msg.contains("连接成功"));

        // Upload creates parent collections strictly in top-down order via MKCOL after 409
        let uploaded = upload_config(&cfg, &cancel).await.unwrap();
        assert!(uploaded.bytes > 0);
        assert_eq!(uploaded.synced_hash, syncable_config_hash(&cfg).unwrap());
        {
            let st = state.lock().unwrap();
            assert_eq!(st.mkcol_log, vec!["/nested", "/nested/slex"]);
        }

        // Download parses back and matches sanitized config
        let downloaded = download_config(&cfg.webdav, &cfg.network, &cancel)
            .await
            .unwrap();
        assert_eq!(downloaded.config.ui.theme, ThemePreference::Dark);
        assert_eq!(downloaded.config.ui.font_size, 16);
        assert_eq!(downloaded.config.webdav, WebDavConfig::default());
        assert_eq!(downloaded.synced_hash, uploaded.synced_hash);
    }

    #[tokio::test]
    async fn webdav_blocks_put_redirect_and_rejects_204_and_non_dav_options() {
        let state = Arc::new(Mutex::new(MockDavState {
            propfind_405: true,
            options_without_dav: true,
            redirect_put_to: Some("http://evil.invalid/steal".into()),
            get_status_override: Some("HTTP/1.1 204 No Content"),
            ..MockDavState::default()
        }));
        let base_url = spawn_mock_dav_server(Arc::clone(&state)).await;
        let cancel = CancellationToken::new();

        let mut cfg = AppConfig::default();
        cfg.network.proxy_mode = ProxyMode::Direct;
        cfg.webdav.enabled = true;
        cfg.webdav.server_url = base_url;

        // Plain HTTP OPTIONS without DAV header must NOT pass connection test
        assert!(test_connection(&cfg.webdav, &cfg.network, &cancel).await.is_err());

        // Enabling DAV header makes OPTIONS fallback pass
        state.lock().unwrap().options_without_dav = false;
        assert!(test_connection(&cfg.webdav, &cfg.network, &cancel).await.is_ok());

        // 307 redirect on PUT must be blocked rather than forwarding sensitive config
        let put_err = upload_config(&cfg, &cancel).await.unwrap_err().to_string();
        assert!(put_err.contains("重定向"));

        // Seed a valid config body so 206 proves the status check (not empty-body check) fails!
        let (valid_toml, _) = serialize_sync_payload(&cfg).unwrap();
        state
            .lock()
            .unwrap()
            .files
            .insert("/slex/config.toml".into(), valid_toml.into_bytes());

        // 204 No Content and 206 Partial Content on GET must both fail with HTTP status error
        let err_204 = download_config(&cfg.webdav, &cfg.network, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err_204.contains("HTTP 204"), "got: {err_204}");
        state.lock().unwrap().get_status_override = Some("HTTP/1.1 206 Partial Content");
        let err_206 = download_config(&cfg.webdav, &cfg.network, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err_206.contains("HTTP 206"), "got: {err_206}");

        // 207 Multi-Status containing only 403 must fail test_connection
        {
            let mut st = state.lock().unwrap();
            st.propfind_405 = false;
            st.propfind_207_error_body = true;
        }
        assert!(test_connection(&cfg.webdav, &cfg.network, &cancel).await.is_err());

        let root_url = Url::parse("https://dav.example.com/").unwrap();
        let dav_url = Url::parse("https://dav.example.com/dav/").unwrap();
        let target_url = Url::parse("https://dav.example.com/target/").unwrap();
        let amp_url = Url::parse("https://dav.example.com/a&b/").unwrap();

        // Helper validation checks:
        assert!(!validate_propfind_207_body("", &root_url, true));
        assert!(!validate_propfind_207_body(
            "<multistatus><response><href>/</href><propstat><prop><resourcetype><collection/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>",
            &root_url,
            true
        ));
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop/><d:status>HTTP/1.1 200 OK</d:status></d:propstat><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href></d:response><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:multistatus>",
            &root_url,
            true
        ));
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\" xmlns:x=\"urn:other\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><x:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"dav:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><wrap xmlns:d=\"urn:other\"><d:collection/></wrap></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        assert!(validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/dav/</d:href><d:propstat><d:prop><d:resourcetype><collection xmlns=\"DAV:\"/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &dav_url,
            true
        ));
        // Wrong origin in absolute href (https://evil.example/dav/) must be rejected (P2-4):
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>https://evil.example/dav/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &dav_url,
            true
        ));
        // Wrong href (/other/ returns 200 while /target/ returns 403) must be rejected (P2-7):
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/other/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response><d:response><d:href>/target/</d:href><d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 403 Forbidden</d:status></d:propstat></d:response></d:multistatus>",
            &target_url,
            true
        ));
        assert!(validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        // Forged xmlns inside an attribute value, `>` inside an attribute value, and HTTP/1.1 2000:
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"urn:other\" note=\" xmlns:d='DAV:'\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        assert!(validate_propfind_207_body(
            "<d:multistatus note=\"a>b\" xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 2000 Invalid</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        // XML entity-escaped, numeric char ref (`&#38;` / `&#x26;`), and CDATA hrefs all match `/a&b/` (P2-4):
        assert!(validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/a&amp;b/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &amp_url,
            true
        ));
        assert!(validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/a&#38;b/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &amp_url,
            true
        ));
        assert!(validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href><![CDATA[/a&b/]]></d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &amp_url,
            true
        ));
        // Duplicate xmlns attribute on the same element is ill-formed XML and must be rejected (P2-5):
        assert!(!validate_propfind_207_body(
            "<d:multistatus xmlns:d=\"urn:other\" xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
        // Malformed slash in attributes must terminate AND be rejected as invalid XML (P1-1, P2-6):
        assert!(!validate_propfind_207_body(
            "<d:multistatus /foo xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            &root_url,
            true
        ));
    }

    #[test]
    fn webdav_sync_roundtrip_with_custom_translation_and_ocr_prompts() {
        use crate::config::{
            OcrBackendConfig, OcrEngineConfig, OcrPromptPreset, TranslationPromptPreset,
            TranslatorKind,
        };

        let mut cfg = AppConfig::default();
        cfg.prompts.translation.push(TranslationPromptPreset {
            id: "academic".into(),
            name: "学术论文".into(),
            system_prompt: "Translate formally.".into(),
            user_prompt_template: "Translate ({source}->{target}):\n{text}".into(),
        });
        cfg.prompts.ocr.push(OcrPromptPreset {
            id: "math_only".into(),
            name: "仅公式".into(),
            prompt: "Extract LaTeX equations only.".into(),
        });
        if let TranslatorKind::OpenAi {
            active_prompt_id, ..
        } = &mut cfg.translators[1].kind
        {
            *active_prompt_id = Some("academic".into());
        }
        cfg.ocr.engines.push(OcrEngineConfig {
            id: "vlm_1".into(),
            name: "VLM".into(),
            enabled: false,
            kind: OcrBackendConfig::VlmOpenAi {
                base_url: "https://api.openai.com/v1".into(),
                api_key: String::new(),
                model: "gpt-4o-mini".into(),
                prompt: "default".into(),
                active_prompt_id: Some("math_only".into()),
            },
        });

        let (toml_str, _hash) = serialize_sync_payload(&cfg).unwrap();
        let local = AppConfig::default();
        let merged = parse_and_merge_pulled_toml(&local, &toml_str).unwrap();
        assert_eq!(merged.prompts, cfg.prompts);
        match &merged.translators[1].kind {
            TranslatorKind::OpenAi {
                active_prompt_id, ..
            } => assert_eq!(active_prompt_id.as_deref(), Some("academic")),
            other => panic!("expected OpenAi, got {other:?}"),
        }
        match &merged.ocr.engines[1].kind {
            OcrBackendConfig::VlmOpenAi {
                active_prompt_id, ..
            } => assert_eq!(active_prompt_id.as_deref(), Some("math_only")),
            other => panic!("expected VlmOpenAi, got {other:?}"),
        }

        // Unknown nested field under `[prompts]` (syntactically valid TOML) must be rejected by whitelist.
        let mut parsed_val: toml::Value = toml::from_str(&toml_str).unwrap();
        parsed_val
            .get_mut("prompts")
            .and_then(toml::Value::as_table_mut)
            .unwrap()
            .insert("unknown_key".into(), toml::Value::Boolean(true));
        let bad_section_toml = toml::to_string_pretty(&parsed_val).unwrap();
        let err = parse_and_merge_pulled_toml(&local, &bad_section_toml).unwrap_err();
        assert!(
            err.to_string().contains("远端 Prompt 预设包含未识别字段"),
            "expected prompts whitelist error, got: {err}"
        );

        // Unknown field inside `prompts.translation[0]` must be rejected by item whitelist.
        let mut bad_trans_val: toml::Value = toml::from_str(&toml_str).unwrap();
        bad_trans_val
            .get_mut("prompts")
            .and_then(toml::Value::as_table_mut)
            .unwrap()
            .get_mut("translation")
            .and_then(toml::Value::as_array_mut)
            .unwrap()[0]
            .as_table_mut()
            .unwrap()
            .insert("extra".into(), toml::Value::String("x".into()));
        let bad_trans_toml = toml::to_string_pretty(&bad_trans_val).unwrap();
        let err = parse_and_merge_pulled_toml(&local, &bad_trans_toml).unwrap_err();
        assert!(
            err.to_string()
                .contains("远端翻译 Prompt 预设包含未识别或缺失字段"),
            "expected translation item whitelist error, got: {err}"
        );

        // Missing required field inside `prompts.ocr[0]` must be rejected by item whitelist.
        let mut bad_ocr_val: toml::Value = toml::from_str(&toml_str).unwrap();
        bad_ocr_val
            .get_mut("prompts")
            .and_then(toml::Value::as_table_mut)
            .unwrap()
            .get_mut("ocr")
            .and_then(toml::Value::as_array_mut)
            .unwrap()[0]
            .as_table_mut()
            .unwrap()
            .remove("prompt");
        let bad_ocr_toml = toml::to_string_pretty(&bad_ocr_val).unwrap();
        let err = parse_and_merge_pulled_toml(&local, &bad_ocr_toml).unwrap_err();
        assert!(
            err.to_string()
                .contains("远端 OCR Prompt 预设包含未识别或缺失字段"),
            "expected ocr item whitelist error, got: {err}"
        );
    }

    #[test]
    fn webdav_sync_roundtrip_with_paddle_ocr_local_and_api_and_rejects_unknown_fields() {
        use crate::config::{
            ModelDownloadSource, OcrBackendConfig, OcrEngineConfig, PaddleOcrModelVariant,
        };

        let local = AppConfig::default();
        let mut remote = AppConfig::default();
        remote.ocr.engines.push(OcrEngineConfig {
            id: "paddle_local_1".into(),
            name: "PP-OCRv6 Tiny".into(),
            enabled: true,
            kind: OcrBackendConfig::PaddleOcrLocal {
                variant: PaddleOcrModelVariant::Tiny,
                download_source: ModelDownloadSource::HuggingFace,
            },
        });
        remote.ocr.engines.push(OcrEngineConfig {
            id: "paddle_api_1".into(),
            name: "AI Studio OCR".into(),
            enabled: true,
            kind: OcrBackendConfig::PaddleOcrApi {
                api_url: "https://aistudio.baidu.com/ocr".into(),
                token: "tok-secret".into(),
                model: "PaddleOCR-VL-1.5".into(),
                use_doc_orientation_classify: true,
                use_doc_unwarping: false,
                use_textline_orientation: true,
            },
        });

        let (toml_str, _hash) = serialize_sync_payload(&remote).unwrap();
        let merged = parse_and_merge_pulled_toml(&local, &toml_str).unwrap();
        assert_eq!(merged.ocr.engines, remote.ocr.engines);

        // Unknown field inside paddle_ocr_local must be rejected by whitelist.
        let mut bad_val: toml::Value = toml::from_str(&toml_str).unwrap();
        bad_val["ocr"]["engines"].as_array_mut().unwrap()[1]
            .as_table_mut()
            .unwrap()
            .insert("typo_field".into(), toml::Value::Boolean(true));
        let bad_toml = toml::to_string_pretty(&bad_val).unwrap();
        assert!(parse_and_merge_pulled_toml(&local, &bad_toml).is_err());

        // Plaintext remote HTTP with token must be rejected both before upload and during pull.
        let mut insecure = remote;
        if let OcrBackendConfig::PaddleOcrApi { api_url, .. } = &mut insecure.ocr.engines[2].kind {
            *api_url = "http://remote.example.com/ocr".into();
        }
        assert!(serialize_sync_payload(&insecure).is_err());
        let insecure_toml = toml_str.replacen(
            "https://aistudio.baidu.com/ocr",
            "http://remote.example.com/ocr",
            1,
        );
        assert!(parse_and_merge_pulled_toml(&local, &insecure_toml).is_err());

        // Legacy v0.7.0 remote config with async `/api/v2/ocr/jobs` and NO `model` field must
        // pull cleanly and backfill the default model (`PP-OCRv5`).
        let mut legacy_val: toml::Value = toml::from_str(&toml_str).unwrap();
        let api_tbl = legacy_val["ocr"]["engines"].as_array_mut().unwrap()[2]
            .as_table_mut()
            .unwrap();
        api_tbl.insert(
            "api_url".into(),
            toml::Value::String("https://paddleocr.aistudio-app.com/api/v2/ocr/jobs".into()),
        );
        api_tbl.remove("model");
        let legacy_toml = toml::to_string_pretty(&legacy_val).unwrap();
        let merged_legacy = parse_and_merge_pulled_toml(&local, &legacy_toml).unwrap();
        match &merged_legacy.ocr.engines[2].kind {
            OcrBackendConfig::PaddleOcrApi { model, .. } => {
                assert_eq!(model, "PP-OCRv5");
            }
            other => panic!("expected PaddleOcrApi, got {other:?}"),
        }
    }
}
