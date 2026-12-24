use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderValue, LOCATION, RETRY_AFTER};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::config::NetworkConfig;
use crate::error::{CoreError, CoreResult};
use crate::http::{build_pinned_download_client, read_error_body_bounded};
use crate::ocr::OcrEngine;
use crate::types::{ImageData, OcrBlock, OcrResult, Rect, validate_http_url};

/// Default model name used for the official async `/api/v2/ocr/jobs` preset and when migrating
/// pre-`v0.7.1` configurations that saved `/api/v2/ocr/jobs` before the `model` field existed.
pub const DEFAULT_ASYNC_JOBS_MODEL: &str = "PP-OCRv5";

/// Maximum `PaddleOCR` API OCR result payload size (16 MiB).
const MAX_API_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum async job submit/poll metadata response size (256 KiB).
const MAX_METADATA_RESPONSE_BYTES: usize = 256 * 1024;
/// Maximum local file upload size documented by the official Baidu AI Studio Jobs API v2 (50 MiB).
const MAX_UPLOAD_FILE_BYTES: usize = 50 * 1024 * 1024;
/// Maximum total OCR pages / JSONL records per response.
const MAX_OCR_PAGES: usize = 1000;
/// Maximum total OCR blocks emitted from a single API response.
const MAX_OCR_BLOCKS: usize = 50_000;
/// Maximum total accumulated text bytes (including separators) from a single API response (8 MiB).
const MAX_OCR_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum length of a validated async job identifier.
const MAX_JOB_ID_LEN: usize = 128;
/// Maximum manually validated redirect hops when downloading signed `jsonUrl` results.
const MAX_DOWNLOAD_REDIRECTS: usize = 3;
/// Maximum character length of sanitized server-provided diagnostic error messages.
const MAX_SANITIZED_ERROR_CHARS: usize = 300;
/// Initial polling interval for AI Studio async `/api/v2/ocr/jobs` tasks (scales up to 5s).
const ASYNC_POLL_INITIAL_INTERVAL: Duration = Duration::from_millis(1500);
/// Maximum steady-state polling interval (matches official 5s example).
const ASYNC_POLL_MAX_INTERVAL: Duration = Duration::from_secs(5);
/// Maximum consecutive transient polling errors (HTTP 429 / 502 / 503 / 504) before failing.
const MAX_TRANSIENT_POLL_RETRIES: usize = 5;
/// Maximum `Retry-After` delay honored on a single transient polling response.
const MAX_RETRY_AFTER_SECS: u64 = 30;
/// Hard total timeout covering encode + submit + poll + download + parse for an async OCR job.
const ASYNC_JOB_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard total timeout covering encode + request + response + parse for a sync OCR API call.
const SYNC_API_TIMEOUT: Duration = Duration::from_secs(60);

/// Returns `true` when `api_url` targets the versioned Baidu AI Studio async Jobs v2 API
/// (e.g. `https://paddleocr.aistudio-app.com/api/v2/ocr/jobs`).
pub fn is_async_jobs_endpoint(api_url: &str) -> bool {
    Url::parse(api_url.trim()).is_ok_and(|u| {
        let path = u.path().trim_end_matches('/');
        path.ends_with("/api/v2/ocr/jobs")
    })
}

const fn is_loopback_host(host: Option<&Host<&str>>) -> bool {
    match host {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn is_same_loopback_origin(target: &Url, api_url: &Url) -> bool {
    is_loopback_host(api_url.host().as_ref())
        && is_loopback_host(target.host().as_ref())
        && target.scheme() == api_url.scheme()
        && target.host() == api_url.host()
        && target.port_or_known_default() == api_url.port_or_known_default()
}

const fn is_global_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_public_v4(v4),
        IpAddr::V6(v6) => is_global_public_v6(v6),
    }
}

/// Comprehensive IANA RFC 6890 special-purpose IPv4 filter.
const fn is_global_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Current network (0.0.0.0/8)
        || o[0] == 0
        // Shared address space / CGNAT (100.64.0.0/10)
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // IETF Protocol Assignments (192.0.0.0/24)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // Deprecated 6to4 Relay Anycast (192.88.99.0/24)
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        // Benchmarking (198.18.0.0/15)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // Reserved (240.0.0.0/4)
        || o[0] >= 240)
}

/// Strict IANA IPv6 global-unicast allowlist (`2000::/3`) minus special-purpose transition,
/// protocol-assignment, and documentation prefixes.
const fn is_global_public_v6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    // Only 2000::/3 is allocated for global unicast; this automatically excludes ::/96, ::1,
    // 64:ff9b::/96, 64:ff9b:1::/48, 100::/64, fc00::/7, fe80::/10, fec0::/10, ff00::/8, etc.
    if (seg[0] & 0xe000) != 0x2000 {
        return false;
    }
    // Exclude 2001::/23 (Teredo, IETF protocol assignments, Benchmarking, ORCHID)
    if seg[0] == 0x2001 && (seg[1] & 0xfe00) == 0 {
        return false;
    }
    // Exclude 2001:db8::/32 (Documentation, RFC 3849)
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    // Exclude 2002::/16 (6to4 embeds IPv4, RFC 3056)
    if seg[0] == 0x2002 {
        return false;
    }
    // Exclude 3fff::/20 (Documentation, RFC 9637)
    if seg[0] == 0x3fff && (seg[1] & 0xf000) == 0 {
        return false;
    }
    true
}

/// Validates `api_url` for `PaddleOCR` API usage.
///
/// When `has_token` is `true`, plaintext `http://` is restricted to loopback hosts (`localhost`,
/// `127.0.0.1`, `::1`) so credentials and screenshots are never accidentally sent in cleartext
/// over the public internet.
pub fn validate_paddle_api_url(api_url: &str, has_token: bool) -> CoreResult<String> {
    let canonical = validate_http_url(api_url).ok_or_else(|| {
        CoreError::Config("PaddleOCR API 需要有效的 http(s):// 接口地址".into())
    })?;
    if has_token
        && let Ok(parsed) = Url::parse(&canonical)
        && parsed.scheme() == "http"
        && !is_loopback_host(parsed.host().as_ref())
    {
        return Err(CoreError::Config(
            "携带 Access Token 的远程 PaddleOCR API 必须使用 https:// 地址（仅本地回环地址允许 http://）"
                .into(),
        ));
    }
    Ok(canonical)
}

/// Validates both URL and required `model` field (mandatory for async `/api/v2/ocr/jobs` endpoints).
pub fn validate_paddle_api_config(
    api_url: &str,
    has_token: bool,
    model: &str,
) -> CoreResult<String> {
    let canonical = validate_paddle_api_url(api_url, has_token)?;
    if is_async_jobs_endpoint(&canonical) && model.trim().is_empty() {
        return Err(CoreError::Config(
            "使用异步 PaddleOCR Jobs API (/api/v2/ocr/jobs) 时必须填写模型名称（如 PP-OCRv5、PaddleOCR-VL-1.5）"
                .into(),
        ));
    }
    Ok(canonical)
}

/// Validates an async `jobId` returned by the server so it cannot inject path segments, queries,
/// fragments, or traversal sequences into the polling URL.
pub fn validate_job_id(raw: &str) -> CoreResult<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_JOB_ID_LEN {
        return Err(CoreError::Ocr(
            "异步任务返回的 jobId 为空或长度超限".into(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(CoreError::Ocr(
            "异步任务返回的 jobId 包含非法字符，已拒绝构造轮询地址".into(),
        ));
    }
    Ok(trimmed)
}

/// Builds the polling URL `{api_url}/{job_id}` using structured `Url` path manipulation while
/// preserving original query parameters, clearing fragments, and verifying origin stability.
pub fn build_poll_url(canonical_api_url: &str, job_id: &str) -> CoreResult<String> {
    let valid_id = validate_job_id(job_id)?;
    let orig = Url::parse(canonical_api_url)
        .map_err(|_| CoreError::Config("PaddleOCR API URL 解析失败".into()))?;
    let mut poll = orig.clone();
    poll.set_fragment(None);
    {
        let mut segs = poll
            .path_segments_mut()
            .map_err(|()| CoreError::Ocr("无法构造 PaddleOCR 异步轮询路径".into()))?;
        segs.pop_if_empty();
        segs.push(valid_id);
    }
    if poll.scheme() != orig.scheme()
        || poll.host() != orig.host()
        || poll.port_or_known_default() != orig.port_or_known_default()
    {
        return Err(CoreError::Ocr("轮询 URL 源站一致性校验失败".into()));
    }
    Ok(poll.into())
}

/// Sanitizes server-provided diagnostic error text by redacting URL query strings, bearer/token
/// auth strings, and configured tokens, collapsing control characters, and bounding output length.
fn sanitize_error_message(raw: &str, secret_token: &str) -> String {
    // Redact URL queries BEFORE inserting `<redacted>` for `secret_token` so `<` from a token
    // replacement inside a query string cannot terminate URL scanning before later parameters.
    let mut text = redact_url_queries(raw);
    text = redact_auth_schemes(&text);
    if !secret_token.is_empty() {
        text = text.replace(secret_token, "<redacted>");
    }

    // Collapse control characters / whitespace into single spaces and enforce a strict char cap.
    let mut cleaned = String::with_capacity(text.len().min(MAX_SANITIZED_ERROR_CHARS + 3));
    let mut prev_space = true;
    let mut char_count = 0usize;
    let mut truncated = false;

    for ch in text.chars() {
        let normalized = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if normalized == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if char_count >= MAX_SANITIZED_ERROR_CHARS {
            truncated = true;
            break;
        }
        cleaned.push(normalized);
        char_count += 1;
    }

    let trimmed = cleaned.trim_end();
    if truncated {
        format!("{trimmed}...")
    } else {
        trimmed.to_string()
    }
}

fn redact_url_queries(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    // 1. Redact query strings on absolute http(s):// URLs (preserving IPv6 `[...]` hosts).
    while let Some(pos) = find_http_scheme(rest) {
        out.push_str(&rest[..pos]);
        let url_slice = &rest[pos..];
        let url_end = url_slice
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '}'))
            .unwrap_or(url_slice.len());
        let candidate = &url_slice[..url_end];
        if let Some(q_idx) = candidate.find('?') {
            out.push_str(&candidate[..q_idx]);
            out.push_str("?<redacted>");
        } else {
            out.push_str(candidate);
        }
        rest = &url_slice[url_end..];
    }
    out.push_str(rest);

    // 2. Redact query strings on relative URLs / standalone `?key=val` sequences in strict O(n)
    //    time: every segment up to the next delimiter is inspected once and never rescanned.
    let mut final_out = String::with_capacity(out.len());
    let mut rem = out.as_str();
    while let Some(q_pos) = rem.find('?') {
        final_out.push_str(&rem[..q_pos]);
        let after_q = &rem[q_pos + 1..];
        if let Some(stripped) = after_q.strip_prefix("<redacted>") {
            final_out.push_str("?<redacted>");
            rem = stripped;
            continue;
        }
        let seg_end = after_q
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '}'))
            .unwrap_or(after_q.len());
        let query_candidate = &after_q[..seg_end];
        if query_candidate.contains('=') {
            final_out.push_str("?<redacted>");
        } else {
            final_out.push('?');
            final_out.push_str(query_candidate);
        }
        rem = &after_q[seg_end..];
    }
    final_out.push_str(rem);
    final_out
}

fn find_http_scheme(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i..].len() >= 8 && bytes[i..i + 8].eq_ignore_ascii_case(b"https://") {
            return Some(i);
        }
        if bytes[i..].len() >= 7 && bytes[i..i + 7].eq_ignore_ascii_case(b"http://") {
            return Some(i);
        }
    }
    None
}

fn redact_auth_schemes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let scheme_len = if bytes[i..].len() >= 6
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
        {
            Some(6)
        } else if bytes[i..].len() >= 5 && bytes[i..i + 5].eq_ignore_ascii_case(b"token") {
            Some(5)
        } else {
            None
        };

        if let Some(s_len) = scheme_len {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let ws_start = i + s_len;
            if boundary_ok && ws_start < bytes.len() && bytes[ws_start].is_ascii_whitespace() {
                let mut tok_start = ws_start;
                while tok_start < bytes.len() && bytes[tok_start].is_ascii_whitespace() {
                    tok_start += 1;
                }
                if tok_start < bytes.len() {
                    out.push_str(&input[i..ws_start]);
                    out.push(' ');
                    i = tok_start;
                    while i < bytes.len()
                        && !bytes[i].is_ascii_whitespace()
                        && !matches!(bytes[i], b'"' | b'\'' | b',' | b'}' | b')')
                    {
                        i += 1;
                    }
                    out.push_str("<redacted>");
                    continue;
                }
            }
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

struct ValidatedDownloadTarget {
    url: Url,
    pinned_dns: Option<(String, Vec<SocketAddr>)>,
}

/// Validates a result download URL (`jsonUrl` or a redirect target) against SSRF, plaintext
/// downgrade, and DNS rebinding attacks, returning the pre-validated DNS `SocketAddr`s to pin
/// at connection time.
///
/// - Same-origin loopback targets (identical scheme, host, and effective port as a loopback
///   `api_url`) are allowed for local self-hosted deployments and unit tests.
/// - Every other destination MUST use `https://`, MUST NOT be loopback, and MUST resolve
///   exclusively to global public IP addresses.
async fn validate_result_download_url(
    raw: &str,
    api_url: &Url,
    cancel: &CancellationToken,
) -> CoreResult<ValidatedDownloadTarget> {
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let canonical = validate_http_url(raw)
        .ok_or_else(|| CoreError::Ocr("异步任务返回的结果下载 URL 无效".into()))?;
    let parsed = Url::parse(&canonical)
        .map_err(|_| CoreError::Ocr("异步任务返回的结果下载 URL 无法解析".into()))?;

    let same_loopback = is_same_loopback_origin(&parsed, api_url);

    if !same_loopback && parsed.scheme() != "https" {
        return Err(CoreError::Ocr(
            "安全策略拒绝通过明文 http:// 下载非同源回环的异步 OCR 结果".into(),
        ));
    }

    match parsed.host() {
        Some(Host::Ipv4(ip)) => {
            if same_loopback {
                return Ok(ValidatedDownloadTarget {
                    url: parsed,
                    pinned_dns: None,
                });
            }
            if !is_global_public_v4(ip) {
                return Err(CoreError::Ocr(
                    "安全策略拒绝访问非公网 IP 地址的异步 OCR 结果链接".into(),
                ));
            }
            Ok(ValidatedDownloadTarget {
                url: parsed,
                pinned_dns: None,
            })
        }
        Some(Host::Ipv6(ip)) => {
            if same_loopback {
                return Ok(ValidatedDownloadTarget {
                    url: parsed,
                    pinned_dns: None,
                });
            }
            if !is_global_public_ip(IpAddr::V6(ip)) {
                return Err(CoreError::Ocr(
                    "安全策略拒绝访问非公网 IPv6 地址的异步 OCR 结果链接".into(),
                ));
            }
            Ok(ValidatedDownloadTarget {
                url: parsed,
                pinned_dns: None,
            })
        }
        Some(Host::Domain(domain)) => {
            let domain_owned = domain.to_string();
            let port = parsed.port_or_known_default().unwrap_or(443);

            if is_loopback_host(parsed.host().as_ref()) {
                if !same_loopback {
                    return Err(CoreError::Ocr(
                        "安全策略拒绝将异步 OCR 结果重定向到非同源本地回环地址".into(),
                    ));
                }
                let lookup_res = tokio::select! {
                    () = cancel.cancelled() => return Err(CoreError::Cancelled),
                    res = tokio::net::lookup_host((domain_owned.as_str(), port)) => res,
                };
                let addrs: Vec<SocketAddr> = lookup_res
                    .map_err(|_| CoreError::Network("解析本地回环 OCR 结果域名失败".into()))?
                    .collect();
                if addrs.is_empty() || !addrs.iter().all(|s| s.ip().is_loopback()) {
                    return Err(CoreError::Ocr(
                        "本地回环结果域名解析到非回环地址，已拒绝下载".into(),
                    ));
                }
                return Ok(ValidatedDownloadTarget {
                    url: parsed,
                    pinned_dns: Some((domain_owned, addrs)),
                });
            }

            let lookup_res = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                res = tokio::net::lookup_host((domain_owned.as_str(), port)) => res,
            };
            let addrs: Vec<SocketAddr> = lookup_res
                .map_err(|_| CoreError::Network("解析异步 OCR 结果下载域名失败".into()))?
                .collect();
            if addrs.is_empty() {
                return Err(CoreError::Network(
                    "异步 OCR 结果下载域名未返回任何可用地址".into(),
                ));
            }
            if !addrs.iter().all(|s| is_global_public_ip(s.ip())) {
                return Err(CoreError::Ocr(
                    "安全策略拒绝访问解析到内网/保留地址的异步 OCR 结果域名".into(),
                ));
            }
            Ok(ValidatedDownloadTarget {
                url: parsed,
                pinned_dns: Some((domain_owned, addrs)),
            })
        }
        None => Err(CoreError::Ocr("异步 OCR 结果下载 URL 缺少主机名".into())),
    }
}

/// Baidu AI Studio / `PaddleOCR` official API backend.
///
/// Automatically adapts between:
/// - **Async Jobs v2 API** (`https://paddleocr.aistudio-app.com/api/v2/ocr/jobs`):
///   `Authorization: bearer <TOKEN>`, `multipart/form-data` upload with `model` + `optionalPayload`,
///   job polling (`GET {url}/{jobId}`), and JSONL download from `data.resultUrl.jsonUrl`.
/// - **Sync Serving API** (`Kmfl2ycs0` / `Cmkz2m0ma`):
///   `Authorization: token <TOKEN>`, JSON payload with Base64 `file` + `fileType: 1`, parsing both
///   `result.ocrResults[].prunedResult` and `result.layoutParsingResults[].markdown.text`.
pub struct PaddleOcrApiEngine {
    pub id: String,
    pub name: String,
    pub api_url: String,
    pub token: String,
    pub model: String,
    pub use_doc_orientation_classify: bool,
    pub use_doc_unwarping: bool,
    pub use_textline_orientation: bool,
    /// Redirect-disabled client used for authenticated API calls.
    pub http: Client,
    /// Network settings used to construct dedicated per-hop DNS-pinned download clients.
    pub network: NetworkConfig,
    /// Initial async polling interval (overridable in tests for deterministic speed).
    poll_initial_interval: Duration,
    /// Hard async job timeout (overridable in tests).
    async_timeout: Duration,
    /// Hard sync API timeout (overridable in tests).
    sync_timeout: Duration,
}

impl PaddleOcrApiEngine {
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    #[must_use]
    pub const fn new(
        id: String,
        name: String,
        api_url: String,
        token: String,
        model: String,
        use_doc_orientation_classify: bool,
        use_doc_unwarping: bool,
        use_textline_orientation: bool,
        http: Client,
        network: NetworkConfig,
    ) -> Self {
        Self {
            id,
            name,
            api_url,
            token,
            model,
            use_doc_orientation_classify,
            use_doc_unwarping,
            use_textline_orientation,
            http,
            network,
            poll_initial_interval: ASYNC_POLL_INITIAL_INTERVAL,
            async_timeout: ASYNC_JOB_TIMEOUT,
            sync_timeout: SYNC_API_TIMEOUT,
        }
    }

    async fn recognize_sync(
        &self,
        canonical_url: &str,
        png_bytes: Vec<u8>,
        cancel: &CancellationToken,
    ) -> CoreResult<(String, Vec<OcrBlock>)> {
        let use_doc_orient = self.use_doc_orientation_classify;
        let use_doc_unwarp = self.use_doc_unwarping;
        let use_textline_orient = self.use_textline_orientation;
        let cancel_encode = cancel.clone();

        // Perform Base64 encoding and JSON payload serialization off the Tokio runtime.
        // Official synchronous Serving APIs (`Kmfl2ycs0` / `Cmkz2m0ma`) bind the model to the
        // endpoint URL and do not specify a `model` body property; omit it for strict compatibility.
        let body_handle = tokio::task::spawn_blocking(move || -> CoreResult<Vec<u8>> {
            if cancel_encode.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let file_base64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
            if cancel_encode.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let body = json!({
                "file": file_base64,
                "fileType": 1,
                "useDocOrientationClassify": use_doc_orient,
                "useDocUnwarping": use_doc_unwarp,
                "useTextlineOrientation": use_textline_orient,
                "visualize": false,
            });
            serde_json::to_vec(&body)
                .map_err(|e| CoreError::Serialization(format!("序列化 PaddleOCR 请求体失败: {e}")))
        });
        let body_bytes = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = body_handle => {
                res.map_err(|e| CoreError::Ocr(format!("构造同步 OCR 请求体任务失败: {e}")))??
            }
        };

        let mut request = self
            .http
            .post(canonical_url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body_bytes);
        let trimmed_token = self.token.trim();
        if !trimmed_token.is_empty() {
            let auth_value = HeaderValue::from_str(&format!("token {trimmed_token}"))
                .map_err(|e| CoreError::Config(format!("invalid PaddleOCR API token: {e}")))?;
            request = request.header(AUTHORIZATION, auth_value);
        }

        let response = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = request.send() => res.map_err(|e| CoreError::Network(e.without_url().to_string()))?,
        };

        let status = response.status();
        if !status.is_success() {
            let err_body = read_error_body_bounded(response, cancel).await;
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                body: sanitize_error_message(&err_body, trimmed_token),
            });
        }

        let raw_bytes = read_body_bounded(response, MAX_API_RESPONSE_BYTES, cancel).await?;
        let cancel_parse = cancel.clone();
        let secret = trimmed_token.to_string();
        let parse_handle =
            tokio::task::spawn_blocking(move || -> CoreResult<(String, Vec<OcrBlock>)> {
                parse_paddle_api_bytes_cancellable(&raw_bytes, &secret, &cancel_parse)
            });
        tokio::select! {
            () = cancel.cancelled() => Err(CoreError::Cancelled),
            res = parse_handle => res.map_err(|e| CoreError::Ocr(format!("解析 OCR 响应任务失败: {e}")))?,
        }
    }

    async fn recognize_async_job(
        &self,
        canonical_url: &str,
        png_bytes: Vec<u8>,
        cancel: &CancellationToken,
    ) -> CoreResult<(String, Vec<OcrBlock>)> {
        let model = self.model.trim();
        if model.is_empty() {
            return Err(CoreError::Config(
                "异步 PaddleOCR Jobs API 必须填写模型名称（如 PP-OCRv5、PaddleOCR-VL-1.5）".into(),
            ));
        }
        if png_bytes.len() > MAX_UPLOAD_FILE_BYTES {
            return Err(CoreError::Ocr(format!(
                "上传图片体积超过官方 Jobs API 上限 ({} bytes > {MAX_UPLOAD_FILE_BYTES} bytes)",
                png_bytes.len()
            )));
        }

        let api_parsed = Url::parse(canonical_url)
            .map_err(|_| CoreError::Config("PaddleOCR API URL 解析失败".into()))?;

        let lower_model = model.to_ascii_lowercase();
        let mut opt_map = serde_json::Map::new();
        opt_map.insert(
            "useDocOrientationClassify".into(),
            Value::Bool(self.use_doc_orientation_classify),
        );
        opt_map.insert(
            "useDocUnwarping".into(),
            Value::Bool(self.use_doc_unwarping),
        );
        if lower_model.starts_with("pp-ocr") || self.use_textline_orientation {
            opt_map.insert(
                "useTextlineOrientation".into(),
                Value::Bool(self.use_textline_orientation),
            );
        }
        if lower_model.starts_with("paddleocr-vl") || lower_model.starts_with("pp-structure") {
            opt_map.insert("useChartRecognition".into(), Value::Bool(false));
        }
        let optional_payload = Value::Object(opt_map);

        let file_part = Part::bytes(png_bytes)
            .file_name("screenshot.png")
            .mime_str("image/png")
            .map_err(|e| CoreError::Ocr(format!("构造上传文件表单失败: {e}")))?;
        let form = Form::new()
            .text("model", model.to_string())
            .text("optionalPayload", optional_payload.to_string())
            .part("file", file_part);

        let trimmed_token = self.token.trim();
        let auth_header = if trimmed_token.is_empty() {
            None
        } else {
            Some(
                HeaderValue::from_str(&format!("bearer {trimmed_token}"))
                    .map_err(|e| CoreError::Config(format!("invalid PaddleOCR API token: {e}")))?,
            )
        };

        // 1. Submit async OCR job via multipart/form-data (never auto-retried without idempotency).
        let mut submit_req = self.http.post(canonical_url).multipart(form);
        if let Some(auth) = &auth_header {
            submit_req = submit_req.header(AUTHORIZATION, auth.clone());
        }
        let submit_resp = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = submit_req.send() => res.map_err(|e| CoreError::Network(e.without_url().to_string()))?,
        };
        let submit_status = submit_resp.status();
        if !submit_status.is_success() {
            let err_body = read_error_body_bounded(submit_resp, cancel).await;
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            return Err(CoreError::HttpStatus {
                status: submit_status.as_u16(),
                body: sanitize_error_message(&err_body, trimmed_token),
            });
        }
        let submit_bytes =
            read_body_bounded(submit_resp, MAX_METADATA_RESPONSE_BYTES, cancel).await?;
        let submit_env: AsyncSubmitEnvelope =
            parse_json_off_runtime(submit_bytes, cancel, "解析异步任务提交响应失败").await?;
        check_envelope_codes(
            submit_env.error_code.as_ref(),
            submit_env.error_msg.as_deref(),
            submit_env.code.as_ref(),
            submit_env.msg.as_deref(),
            trimmed_token,
        )?;

        let raw_job_id = submit_env
            .data
            .and_then(|d| d.job_id)
            .ok_or_else(|| CoreError::Ocr("异步任务提交响应缺少 data.jobId".into()))?;
        let poll_url = build_poll_url(canonical_url, &raw_job_id)?;

        // 2. Poll job status until `done` or `failed`, with progressive interval and bounded
        //    recovery on transient HTTP 429 / 502 / 503 / 504 responses.
        let mut poll_interval = self.poll_initial_interval;
        let mut transient_failures = 0usize;
        let jsonl_url = loop {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }

            let mut poll_req = self.http.get(&poll_url);
            if let Some(auth) = &auth_header {
                poll_req = poll_req.header(AUTHORIZATION, auth.clone());
            }
            let poll_resp = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                res = poll_req.send() => res.map_err(|e| CoreError::Network(e.without_url().to_string()))?,
            };
            let poll_status = poll_resp.status();
            if matches!(poll_status.as_u16(), 429 | 502 | 503 | 504) {
                transient_failures += 1;
                if transient_failures <= MAX_TRANSIENT_POLL_RETRIES {
                    let retry_delay = parse_retry_after_header(poll_resp.headers()).unwrap_or_else(
                        || {
                            let mult = 1u32 << (transient_failures - 1).min(3);
                            self.poll_initial_interval
                                .saturating_mul(mult)
                                .min(Duration::from_secs(15))
                        },
                    );
                    tokio::select! {
                        () = cancel.cancelled() => return Err(CoreError::Cancelled),
                        () = tokio::time::sleep(retry_delay) => continue,
                    }
                }
            }
            if !poll_status.is_success() {
                let err_body = read_error_body_bounded(poll_resp, cancel).await;
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                return Err(CoreError::HttpStatus {
                    status: poll_status.as_u16(),
                    body: sanitize_error_message(&err_body, trimmed_token),
                });
            }
            transient_failures = 0;

            let poll_bytes =
                read_body_bounded(poll_resp, MAX_METADATA_RESPONSE_BYTES, cancel).await?;
            let poll_env: AsyncPollEnvelope =
                parse_json_off_runtime(poll_bytes, cancel, "解析异步任务状态响应失败").await?;
            check_envelope_codes(
                poll_env.error_code.as_ref(),
                poll_env.error_msg.as_deref(),
                poll_env.code.as_ref(),
                poll_env.msg.as_deref(),
                trimmed_token,
            )?;

            let data = poll_env
                .data
                .ok_or_else(|| CoreError::Ocr("异步任务状态响应缺少 data 对象".into()))?;
            let state = data
                .state
                .as_deref()
                .ok_or_else(|| CoreError::Ocr("异步任务状态响应缺少 data.state".into()))?;

            match state {
                "pending" | "running" => {
                    tokio::select! {
                        () = cancel.cancelled() => return Err(CoreError::Cancelled),
                        () = tokio::time::sleep(poll_interval) => {}
                    }
                    // Progressive cadence up to 5s (matching official polling guidance).
                    poll_interval = poll_interval
                        .saturating_add(self.poll_initial_interval)
                        .min(ASYNC_POLL_MAX_INTERVAL.max(self.poll_initial_interval));
                }
                "done" => {
                    let url = data
                        .result_url
                        .and_then(|r| r.json_url)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            CoreError::Ocr("异步任务已完成但缺少 data.resultUrl.jsonUrl".into())
                        })?;
                    break url;
                }
                "failed" => {
                    let msg = data
                        .error_msg
                        .as_deref()
                        .map_or_else(
                            || "unknown async OCR job error".to_string(),
                            |m| sanitize_error_message(m, trimmed_token),
                        );
                    return Err(CoreError::Ocr(format!("PaddleOCR 异步任务失败: {msg}")));
                }
                other => {
                    let safe_state = sanitize_error_message(other, trimmed_token);
                    return Err(CoreError::Ocr(format!(
                        "PaddleOCR 异步任务返回未知状态: {safe_state}"
                    )));
                }
            }
        };

        // 3. Download result JSONL with hop-by-hop SSRF + HTTPS + DNS-pinned validation.
        let jsonl_bytes = self
            .download_validated_result(&jsonl_url, &api_parsed, cancel)
            .await?;

        // 4. Parse JSONL off the Tokio runtime with cooperative cancellation and memory caps.
        let cancel_parse = cancel.clone();
        let secret = trimmed_token.to_string();
        let parse_handle =
            tokio::task::spawn_blocking(move || -> CoreResult<(String, Vec<OcrBlock>)> {
                if cancel_parse.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                let jsonl_text = String::from_utf8(jsonl_bytes).map_err(|e| {
                    CoreError::Serialization(format!("异步 OCR 结果非有效 UTF-8: {e}"))
                })?;
                parse_paddle_jsonl_response_cancellable(&jsonl_text, &secret, &cancel_parse)
            });
        tokio::select! {
            () = cancel.cancelled() => Err(CoreError::Cancelled),
            res = parse_handle => res.map_err(|e| CoreError::Ocr(format!("解析异步 OCR 结果任务失败: {e}")))?,
        }
    }

    async fn download_validated_result(
        &self,
        initial_url: &str,
        api_url: &Url,
        cancel: &CancellationToken,
    ) -> CoreResult<Vec<u8>> {
        let mut target = validate_result_download_url(initial_url, api_url, cancel).await?;

        for hop in 0..=MAX_DOWNLOAD_REDIRECTS {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let pinned_ref = target
                .pinned_dns
                .as_ref()
                .map(|(h, addrs)| (h.as_str(), addrs.as_slice()));
            let hop_client = build_pinned_download_client(&self.network, pinned_ref)?;

            let resp = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                res = hop_client.get(target.url.as_str()).send() => {
                    res.map_err(|e| CoreError::Network(format!("下载异步 OCR 结果失败: {}", e.without_url())))?
                }
            };
            let status = resp.status();
            if status.is_redirection() {
                if hop == MAX_DOWNLOAD_REDIRECTS {
                    return Err(CoreError::Ocr("异步 OCR 结果下载重定向次数过多".into()));
                }
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| CoreError::Ocr("异步 OCR 结果重定向缺少 Location 头".into()))?;
                let next = target
                    .url
                    .join(loc)
                    .map_err(|_| CoreError::Ocr("异步 OCR 结果重定向目标地址无效".into()))?;
                target = validate_result_download_url(next.as_str(), api_url, cancel).await?;
                continue;
            }
            if !status.is_success() {
                // Never propagate raw storage-gateway error bodies, which frequently echo signed
                // download URLs, query signatures, or request metadata.
                return Err(CoreError::Ocr(format!(
                    "下载异步 OCR 结果失败（HTTP {}）",
                    status.as_u16()
                )));
            }
            return read_body_bounded(resp, MAX_API_RESPONSE_BYTES, cancel).await;
        }

        Err(CoreError::Ocr("异步 OCR 结果下载重定向超限".into()))
    }
}

#[async_trait]
impl OcrEngine for PaddleOcrApiEngine {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    async fn recognize(
        &self,
        image: &ImageData,
        _language_hint: Option<&str>,
        cancel: CancellationToken,
    ) -> CoreResult<OcrResult> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let start = Instant::now();
        let trimmed_token = self.token.trim();
        let canonical_url =
            validate_paddle_api_config(&self.api_url, !trimmed_token.is_empty(), &self.model)?;

        let is_async = is_async_jobs_endpoint(&canonical_url);
        let timeout_dur = if is_async {
            self.async_timeout
        } else {
            self.sync_timeout
        };
        let deadline = tokio::time::Instant::now() + timeout_dur;
        // Child cancellation token ensures that if the total timeout fires, all in-flight
        // `spawn_blocking` encoders/parsers and async tasks are cancelled cooperatively.
        let op_cancel = cancel.child_token();

        let img_owned = image.clone();
        let pipeline = async {
            let cancel_enc = op_cancel.clone();
            let encode_handle = tokio::task::spawn_blocking(move || {
                if cancel_enc.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                img_owned.to_png_bytes()
            });
            let png_bytes = tokio::select! {
                () = op_cancel.cancelled() => return Err(CoreError::Cancelled),
                res = encode_handle => {
                    res.map_err(|e| CoreError::Ocr(format!("image encoding task failed: {e}")))??
                }
            };

            if is_async {
                self.recognize_async_job(&canonical_url, png_bytes, &op_cancel)
                    .await
            } else {
                self.recognize_sync(&canonical_url, png_bytes, &op_cancel)
                    .await
            }
        };

        let result = tokio::time::timeout_at(deadline, pipeline).await;
        let (text, blocks) = match result {
            Ok(inner) => inner?,
            Err(_elapsed) => {
                op_cancel.cancel();
                return Err(CoreError::Ocr(if is_async {
                    format!(
                        "PaddleOCR 异步识别任务总超时（{}s）",
                        timeout_dur.as_secs()
                    )
                } else {
                    format!(
                        "PaddleOCR 同步识别请求超时（{}s）",
                        timeout_dur.as_secs()
                    )
                }));
            }
        };

        Ok(OcrResult {
            text,
            blocks,
            detected_language: None,
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

fn parse_retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let val = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = val.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)))
}

/// Formats a `serde_json::Error` using only its error category and source position so untrusted
/// server-provided string values from type-mismatch diagnostics can never leak into logs/errors.
fn format_serde_error(ctx: &str, err: &serde_json::Error) -> String {
    format!(
        "{ctx}（{:?}, line {}, col {}）",
        err.classify(),
        err.line(),
        err.column()
    )
}

async fn parse_json_off_runtime<T: serde::de::DeserializeOwned + Send + 'static>(
    bytes: Vec<u8>,
    cancel: &CancellationToken,
    err_ctx: &'static str,
) -> CoreResult<T> {
    let cancel_parse = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || -> CoreResult<T> {
        if cancel_parse.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| CoreError::Serialization(format_serde_error(err_ctx, &e)))
    });
    tokio::select! {
        () = cancel.cancelled() => Err(CoreError::Cancelled),
        res = handle => res.map_err(|e| CoreError::Ocr(format!("{err_ctx}: {e}")))?,
    }
}

/// Strictly typed API status code accepting integer or numeric string, rejecting booleans/objects.
#[derive(Debug, Clone)]
struct ApiCode(i64);

impl<'de> Deserialize<'de> for ApiCode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ApiCodeVisitor;

        impl Visitor<'_> for ApiCodeVisitor {
            type Value = ApiCode;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an integer or numeric string status code")
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(ApiCode(v))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                i64::try_from(v)
                    .map(ApiCode)
                    .map_err(|_| de::Error::custom("status code out of range"))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.trim()
                    .parse::<i64>()
                    .map(ApiCode)
                    .map_err(|_| de::Error::custom("invalid numeric status code string"))
            }
        }

        deserializer.deserialize_any(ApiCodeVisitor)
    }
}

#[derive(Deserialize)]
struct AsyncSubmitEnvelope {
    #[serde(rename = "errorCode")]
    error_code: Option<ApiCode>,
    #[serde(rename = "errorMsg")]
    error_msg: Option<String>,
    code: Option<ApiCode>,
    msg: Option<String>,
    data: Option<AsyncSubmitData>,
}

#[derive(Deserialize)]
struct AsyncSubmitData {
    #[serde(rename = "jobId")]
    job_id: Option<String>,
}

#[derive(Deserialize)]
struct AsyncPollEnvelope {
    #[serde(rename = "errorCode")]
    error_code: Option<ApiCode>,
    #[serde(rename = "errorMsg")]
    error_msg: Option<String>,
    code: Option<ApiCode>,
    msg: Option<String>,
    data: Option<AsyncPollData>,
}

#[derive(Deserialize)]
struct AsyncPollData {
    state: Option<String>,
    #[serde(rename = "resultUrl")]
    result_url: Option<AsyncResultUrl>,
    #[serde(rename = "errorMsg")]
    error_msg: Option<String>,
}

#[derive(Deserialize)]
struct AsyncResultUrl {
    #[serde(rename = "jsonUrl")]
    json_url: Option<String>,
}

#[derive(Deserialize)]
struct PaddleApiEnvelope {
    #[serde(rename = "errorCode")]
    error_code: Option<ApiCode>,
    #[serde(rename = "errorMsg")]
    error_msg: Option<String>,
    code: Option<ApiCode>,
    msg: Option<String>,
    result: Option<PaddleApiResult>,
}

#[derive(Deserialize)]
struct PaddleApiResult {
    #[serde(rename = "ocrResults")]
    ocr_results: Option<Vec<OcrResultPage>>,
    #[serde(rename = "layoutParsingResults")]
    layout_parsing_results: Option<Vec<LayoutParsingPage>>,
}

#[derive(Deserialize)]
struct OcrResultPage {
    #[serde(rename = "prunedResult")]
    pruned_result: Option<PrunedResult>,
}

#[derive(Deserialize)]
struct PrunedResult {
    rec_texts: Option<Vec<String>>,
    rec_boxes: Option<Vec<Option<Vec<f64>>>>,
    rec_polys: Option<Vec<Option<Vec<Vec<f64>>>>>,
    dt_polys: Option<Vec<Option<Vec<Vec<f64>>>>>,
}

#[derive(Deserialize)]
struct LayoutParsingPage {
    markdown: Option<MarkdownPayload>,
}

#[derive(Deserialize)]
struct MarkdownPayload {
    text: Option<String>,
}

fn check_envelope_codes(
    error_code: Option<&ApiCode>,
    error_msg: Option<&str>,
    code: Option<&ApiCode>,
    msg: Option<&str>,
    secret_token: &str,
) -> CoreResult<()> {
    for (opt_code, primary_msg) in [(error_code, error_msg), (code, msg)] {
        if let Some(ApiCode(c)) = opt_code
            && *c != 0
        {
            let raw_msg = primary_msg
                .or(error_msg)
                .or(msg)
                .unwrap_or("unknown PaddleOCR API error");
            let safe_msg = sanitize_error_message(raw_msg, secret_token);
            return Err(CoreError::Ocr(format!(
                "PaddleOCR API 错误 ({c}): {safe_msg}"
            )));
        }
    }
    Ok(())
}

async fn read_body_bounded(
    response: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> CoreResult<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(CoreError::Ocr(format!(
            "PaddleOCR API 响应体积超过上限 ({len} bytes > {max_bytes} bytes)"
        )));
    }
    let mut buf = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let next_chunk = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            chunk = stream.next() => chunk,
        };
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|e| CoreError::Network(e.without_url().to_string()))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CoreError::Ocr(format!(
                "PaddleOCR API 响应体积超过上限 ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Parses a JSONL result payload downloaded from `data.resultUrl.jsonUrl`.
pub fn parse_paddle_jsonl_response(jsonl: &str) -> CoreResult<(String, Vec<OcrBlock>)> {
    parse_paddle_jsonl_response_cancellable(jsonl, "", &CancellationToken::new())
}

fn parse_paddle_jsonl_response_cancellable(
    jsonl: &str,
    secret_token: &str,
    cancel: &CancellationToken,
) -> CoreResult<(String, Vec<OcrBlock>)> {
    let mut full_text = String::new();
    let mut all_blocks = Vec::new();
    let mut record_count = 0usize;
    let mut total_nested_pages = 0usize;

    for (line_idx, raw_line) in jsonl.lines().enumerate() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        record_count += 1;
        if record_count > MAX_OCR_PAGES {
            return Err(CoreError::Ocr(format!(
                "异步 OCR 结果记录数超过上限 ({MAX_OCR_PAGES})"
            )));
        }
        let envelope: PaddleApiEnvelope = serde_json::from_str(line).map_err(|e| {
            CoreError::Serialization(format_serde_error(
                &format!("解析异步 OCR 结果第 {} 行 JSON 失败", line_idx + 1),
                &e,
            ))
        })?;
        let (page_text, page_blocks, nested_pages) =
            extract_envelope(envelope, secret_token, cancel)?;

        total_nested_pages = total_nested_pages.saturating_add(nested_pages);
        if total_nested_pages > MAX_OCR_PAGES {
            return Err(CoreError::Ocr(format!(
                "异步 OCR 结果总页数超过上限 ({MAX_OCR_PAGES})"
            )));
        }
        if all_blocks.len().saturating_add(page_blocks.len()) > MAX_OCR_BLOCKS {
            return Err(CoreError::Ocr("OCR 识别结果文本块数量超过安全上限".into()));
        }
        if !page_text.is_empty() {
            let sep_len = if full_text.is_empty() { 0 } else { 2 };
            if full_text
                .len()
                .saturating_add(sep_len)
                .saturating_add(page_text.len())
                > MAX_OCR_TEXT_BYTES
            {
                return Err(CoreError::Ocr("OCR 识别结果文本长度超过安全上限".into()));
            }
            if !full_text.is_empty() {
                full_text.push_str("\n\n");
            }
            full_text.push_str(&page_text);
        }
        all_blocks.extend(page_blocks);
    }

    if record_count == 0 {
        return Err(CoreError::Ocr(
            "异步 OCR 结果文件为空，未包含任何页面记录".into(),
        ));
    }
    Ok((full_text, all_blocks))
}

/// Parses a `PaddleOCR` / `PaddleX` serving API JSON response into `(full_text, blocks)`.
pub fn parse_paddle_api_response(val: &Value) -> CoreResult<(String, Vec<OcrBlock>)> {
    let envelope: PaddleApiEnvelope = serde_json::from_value(val.clone())
        .map_err(|e| CoreError::Ocr(format_serde_error("PaddleOCR API 响应格式非法", &e)))?;
    let (text, blocks, _) = extract_envelope(envelope, "", &CancellationToken::new())?;
    Ok((text, blocks))
}

fn parse_paddle_api_bytes_cancellable(
    bytes: &[u8],
    secret_token: &str,
    cancel: &CancellationToken,
) -> CoreResult<(String, Vec<OcrBlock>)> {
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let envelope: PaddleApiEnvelope = serde_json::from_slice(bytes)
        .map_err(|e| CoreError::Serialization(format_serde_error("PaddleOCR API JSON 解析失败", &e)))?;
    let (text, blocks, _) = extract_envelope(envelope, secret_token, cancel)?;
    Ok((text, blocks))
}

fn extract_envelope(
    envelope: PaddleApiEnvelope,
    secret_token: &str,
    cancel: &CancellationToken,
) -> CoreResult<(String, Vec<OcrBlock>, usize)> {
    check_envelope_codes(
        envelope.error_code.as_ref(),
        envelope.error_msg.as_deref(),
        envelope.code.as_ref(),
        envelope.msg.as_deref(),
        secret_token,
    )?;

    let result = envelope
        .result
        .ok_or_else(|| CoreError::Ocr("PaddleOCR API 响应缺少有效的 result 对象".into()))?;

    // 1. Standard PP-OCR serving response: result.ocrResults[].prunedResult
    if let Some(ocr_results) = result.ocr_results {
        if ocr_results.len() > MAX_OCR_PAGES {
            return Err(CoreError::Ocr(format!(
                "PaddleOCR API 响应页数超过上限 ({MAX_OCR_PAGES})"
            )));
        }
        let page_count = ocr_results.len();
        let mut blocks = Vec::new();
        let mut full_text = String::new();

        for (page_idx, page) in ocr_results.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let pruned = page.pruned_result.ok_or_else(|| {
                CoreError::Ocr(format!(
                    "PaddleOCR API 响应第 {page_idx} 页缺少 prunedResult 对象"
                ))
            })?;
            let rec_texts = pruned.rec_texts.ok_or_else(|| {
                CoreError::Ocr(format!(
                    "PaddleOCR API 响应第 {page_idx} 页缺少 rec_texts 数组"
                ))
            })?;

            let rec_boxes = pruned.rec_boxes.as_deref();
            let rec_polys = pruned.rec_polys.as_deref();
            let dt_polys = pruned
                .dt_polys
                .as_deref()
                .filter(|polys| polys.len() == rec_texts.len());

            for (idx, line) in rec_texts.into_iter().enumerate() {
                if idx % 256 == 0 && cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if line.is_empty() {
                    continue;
                }
                if blocks.len() >= MAX_OCR_BLOCKS {
                    return Err(CoreError::Ocr("OCR 识别结果文本块数量超过安全上限".into()));
                }
                let sep_len = usize::from(!full_text.is_empty());
                if full_text
                    .len()
                    .saturating_add(sep_len)
                    .saturating_add(line.len())
                    > MAX_OCR_TEXT_BYTES
                {
                    return Err(CoreError::Ocr("OCR 识别结果文本长度超过安全上限".into()));
                }
                let bounds = rec_boxes
                    .and_then(|boxes| boxes.get(idx))
                    .and_then(Option::as_deref)
                    .and_then(parse_box_rect_slice)
                    .or_else(|| {
                        rec_polys
                            .and_then(|polys| polys.get(idx))
                            .and_then(Option::as_deref)
                            .and_then(parse_poly_rect_slice)
                    })
                    .or_else(|| {
                        dt_polys
                            .and_then(|polys| polys.get(idx))
                            .and_then(Option::as_deref)
                            .and_then(parse_poly_rect_slice)
                    });
                if !full_text.is_empty() {
                    full_text.push('\n');
                }
                full_text.push_str(&line);
                blocks.push(OcrBlock { text: line, bounds });
            }
        }

        return Ok((full_text, blocks, page_count));
    }

    // 2. PaddleOCR-VL / PP-StructureV3 / V4 response:
    //    result.layoutParsingResults[].markdown.text
    if let Some(layout_results) = result.layout_parsing_results {
        if layout_results.len() > MAX_OCR_PAGES {
            return Err(CoreError::Ocr(format!(
                "PaddleOCR API 响应页数超过上限 ({MAX_OCR_PAGES})"
            )));
        }
        let page_count = layout_results.len();
        let mut full_text = String::new();
        for (page_idx, page) in layout_results.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let md = page
                .markdown
                .and_then(|m| m.text)
                .ok_or_else(|| {
                    CoreError::Ocr(format!(
                        "PaddleOCR API 响应第 {page_idx} 页缺少 markdown.text 字符串"
                    ))
                })?;
            let trimmed = md.trim();
            if !trimmed.is_empty() {
                let sep_len = if full_text.is_empty() { 0 } else { 2 };
                if full_text
                    .len()
                    .saturating_add(sep_len)
                    .saturating_add(trimmed.len())
                    > MAX_OCR_TEXT_BYTES
                {
                    return Err(CoreError::Ocr("OCR 识别结果文本长度超过安全上限".into()));
                }
                if !full_text.is_empty() {
                    full_text.push_str("\n\n");
                }
                full_text.push_str(trimmed);
            }
        }
        let blocks = if full_text.is_empty() {
            Vec::new()
        } else {
            vec![OcrBlock {
                text: full_text.clone(),
                bounds: None,
            }]
        };
        return Ok((full_text, blocks, page_count));
    }

    Err(CoreError::Ocr(
        "PaddleOCR API 响应中未找到 ocrResults 或 layoutParsingResults 字段".into(),
    ))
}

fn f64_to_u32_clamped(v: f64) -> Option<u32> {
    if !v.is_finite() {
        return None;
    }
    let clamped = v.max(0.0).min(f64::from(u32::MAX)).round();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(clamped as u32)
}

fn parse_box_rect_slice(coords: &[f64]) -> Option<Rect> {
    if coords.len() != 4 {
        return None;
    }
    let x1 = f64_to_u32_clamped(coords[0])?;
    let y1 = f64_to_u32_clamped(coords[1])?;
    let x2 = f64_to_u32_clamped(coords[2])?;
    let y2 = f64_to_u32_clamped(coords[3])?;
    if x2 <= x1 || y2 <= y1 {
        return None;
    }
    Some(Rect {
        x: x1,
        y: y1,
        width: x2 - x1,
        height: y2 - y1,
    })
}

fn parse_poly_rect_slice(pts: &[Vec<f64>]) -> Option<Rect> {
    if pts.is_empty() {
        return None;
    }
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for pt in pts {
        if pt.len() < 2 {
            return None;
        }
        let x = f64_to_u32_clamped(pt[0])?;
        let y = f64_to_u32_clamped(pt[1])?;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    Some(Rect {
        x: min_x,
        y: min_y,
        width: max_x - min_x,
        height: max_y - min_y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProxyMode;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn direct_network() -> NetworkConfig {
        NetworkConfig {
            proxy_mode: ProxyMode::Direct,
            ..Default::default()
        }
    }

    fn make_test_engine(api_url: String, token: &str, model: &str) -> PaddleOcrApiEngine {
        let net = direct_network();
        let http = crate::http::build_http_client_no_redirect(&net).unwrap();
        let mut engine = PaddleOcrApiEngine::new(
            "paddle_test".into(),
            "PaddleOCR Test".into(),
            api_url,
            token.into(),
            model.into(),
            false,
            false,
            false,
            http,
            net,
        );
        engine.poll_initial_interval = Duration::from_millis(10);
        engine
    }

    async fn read_full_http_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
        let mut req_buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF while reading HTTP headers");
            req_buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_str = String::from_utf8_lossy(&req_buf[..header_end]).to_string();
        let content_len: usize = header_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())?
            })
            .unwrap_or(0);
        while req_buf.len() < header_end + content_len {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF while reading HTTP body");
            req_buf.extend_from_slice(&chunk[..n]);
        }
        (
            header_str,
            req_buf[header_end..header_end + content_len].to_vec(),
        )
    }

    async fn write_http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
    }

    #[test]
    fn detects_only_versioned_async_jobs_endpoints_and_requires_model() {
        assert!(is_async_jobs_endpoint(
            "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs"
        ));
        assert!(is_async_jobs_endpoint(
            "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs/?tenant=a"
        ));
        assert!(!is_async_jobs_endpoint("https://custom.example.com/ocr/jobs"));
        assert!(!is_async_jobs_endpoint("https://example.aistudio.baidu.com/ocr"));

        assert!(
            validate_paddle_api_config(
                "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs",
                true,
                ""
            )
            .is_err()
        );
        assert!(
            validate_paddle_api_config(
                "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs",
                true,
                "PP-OCRv5"
            )
            .is_ok()
        );
    }

    #[test]
    fn validates_job_id_and_builds_structured_poll_url_preserving_query() {
        assert_eq!(
            validate_job_id("129423094814027776").unwrap(),
            "129423094814027776"
        );
        assert_eq!(validate_job_id("job_42-abc").unwrap(), "job_42-abc");
        assert!(validate_job_id("").is_err());
        assert!(validate_job_id("../admin").is_err());
        assert!(validate_job_id("job/extra").is_err());
        assert!(validate_job_id("job?foo=bar").is_err());
        assert!(validate_job_id("job#frag").is_err());

        let poll = build_poll_url(
            "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs?tenant=abc#old",
            "job-42",
        )
        .unwrap();
        assert_eq!(
            poll,
            "https://paddleocr.aistudio-app.com/api/v2/ocr/jobs/job-42?tenant=abc"
        );
    }

    #[test]
    fn classifies_special_purpose_ipv4_and_ipv6_ranges_strictly() {
        // IPv4 special-purpose ranges rejected
        for ip in [
            "0.0.0.1",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(!is_global_public_ip(parsed), "expected {ip} to be rejected");
        }
        assert!(is_global_public_ip("8.8.8.8".parse().unwrap()));
        assert!(is_global_public_ip("1.1.1.1".parse().unwrap()));

        // IPv6 transition, translation, documentation, ULA, link-local, loopback rejected
        for ip in [
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::8.8.8.8",
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:2::1",
            "2001:db8::1",
            "2002:0a00:0001::1",
            "3fff::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(!is_global_public_ip(parsed), "expected {ip} to be rejected");
        }
        // Global unicast IPv6 (`2000::/3`) accepted
        assert!(is_global_public_ip(
            "2606:4700:4700::1111".parse().unwrap()
        ));
    }

    #[tokio::test]
    async fn result_download_url_blocks_ssrf_cross_port_and_non_same_origin_http() {
        let cancel = CancellationToken::new();
        let remote_api = Url::parse("https://paddleocr.aistudio-app.com/api/v2/ocr/jobs").unwrap();
        // Plaintext HTTP blocked for remote API
        assert!(
            validate_result_download_url("http://8.8.8.8/result.jsonl", &remote_api, &cancel)
                .await
                .is_err()
        );
        // Loopback & private IPv4/IPv6 blocked
        for bad in [
            "https://127.0.0.1/result.jsonl",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/result.jsonl",
            "https://[::1]/result.jsonl",
            "https://[64:ff9b::8.8.8.8]/result.jsonl",
            "https://[2002:0a00:0001::1]/result.jsonl",
            "https://localhost/result.jsonl",
        ] {
            assert!(
                validate_result_download_url(bad, &remote_api, &cancel)
                    .await
                    .is_err(),
                "expected {bad} to be rejected"
            );
        }
        // Public HTTPS IP literal allowed
        assert!(
            validate_result_download_url("https://8.8.8.8/result.jsonl", &remote_api, &cancel)
                .await
                .is_ok()
        );

        // Loopback API must NOT allow plaintext HTTP to public hosts or different loopback ports
        let loopback_api = Url::parse("http://127.0.0.1:8080/api/v2/ocr/jobs").unwrap();
        assert!(
            validate_result_download_url("http://8.8.8.8/result.jsonl", &loopback_api, &cancel)
                .await
                .is_err()
        );
        assert!(
            validate_result_download_url(
                "http://127.0.0.1:9999/other.jsonl",
                &loopback_api,
                &cancel
            )
            .await
            .is_err()
        );
        assert!(
            validate_result_download_url(
                "http://127.0.0.1:8080/results/ok.jsonl",
                &loopback_api,
                &cancel
            )
            .await
            .is_ok()
        );

        // Pre-cancelled token aborts validation immediately
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let err = validate_result_download_url("https://8.8.8.8/result.jsonl", &remote_api, &cancelled)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, CoreError::Cancelled));
    }

    #[test]
    fn sanitizes_tokens_auth_headers_and_signed_url_queries_in_errors() {
        let raw = "Upstream failed: Authorization: Bearer   live_secret_abc at https://bos.baidu.com/job/1.jsonl?authorization=bce-auth-v1/ak/sig&token=xyz and https://[2606:4700:4700::1111]/res.jsonl?sig=v6secret and /rel/job.jsonl?access_token=relsecret\nmore\ttext";
        let sanitized = sanitize_error_message(raw, "my-secret-token-999");
        assert!(!sanitized.contains("live_secret_abc"));
        assert!(!sanitized.contains("bce-auth-v1"));
        assert!(!sanitized.contains("token=xyz"));
        assert!(!sanitized.contains("v6secret"));
        assert!(!sanitized.contains("relsecret"));
        assert!(sanitized.contains("https://bos.baidu.com/job/1.jsonl?<redacted>"));
        assert!(sanitized.contains("https://[2606:4700:4700::1111]/res.jsonl?<redacted>"));
        assert!(sanitized.contains("/rel/job.jsonl?<redacted>"));
        assert!(sanitized.contains("Bearer <redacted>"));
        assert!(!sanitized.contains('\n'));

        // Serde type-mismatch diagnostics must NOT echo untrusted payload strings
        let bad_payload = br#"{"errorCode": "SUPER_SECRET_LEAK_TOKEN_VALUE", "result": {}}"#;
        let err = parse_paddle_api_bytes_cancellable(bad_payload, "", &CancellationToken::new())
            .unwrap_err();
        assert!(!err.to_string().contains("SUPER_SECRET_LEAK_TOKEN_VALUE"));

        let with_tok = sanitize_error_message("echo my-secret-token-999 here", "my-secret-token-999");
        assert!(!with_tok.contains("my-secret-token-999"));
        assert!(with_tok.contains("<redacted>"));

        // Combined configured token + trailing signed query parameter must redact the entire query
        let combined = sanitize_error_message(
            "failed at https://example.com/result?token=my-secret-token-999&signature=PRIVATE_SIG",
            "my-secret-token-999",
        );
        assert!(!combined.contains("my-secret-token-999"));
        assert!(!combined.contains("PRIVATE_SIG"));
        assert!(combined.contains("https://example.com/result?<redacted>"));

        // Valid RFC 3986 sub-delims `)` and `,` inside query strings must not truncate redaction
        let punct = sanitize_error_message(
            "a: https://example.com/result?name=a(b)&signature=SECRET1 b: /result?name=a,b&signature=SECRET2",
            "",
        );
        assert!(!punct.contains("SECRET1"));
        assert!(!punct.contains("SECRET2"));
        assert!(punct.contains("https://example.com/result?<redacted>"));
        assert!(punct.contains("/result?<redacted>"));

        // Pathological consecutive '?' input stays linear-time and bounded
        let many_q = "?".repeat(50_000);
        let bounded_q = sanitize_error_message(&many_q, "");
        assert!(bounded_q.len() <= MAX_SANITIZED_ERROR_CHARS + 3);
        assert!(bounded_q.ends_with("..."));

        let huge = "x".repeat(1000);
        let bounded = sanitize_error_message(&huge, "");
        assert!(bounded.len() <= MAX_SANITIZED_ERROR_CHARS + 3);
        assert!(bounded.ends_with("..."));
    }

    #[test]
    fn rejects_empty_jsonl_and_checks_both_code_and_error_code() {
        assert!(parse_paddle_jsonl_response("").is_err());
        assert!(parse_paddle_jsonl_response("   \n\n  ").is_err());

        let bad_jsonl = format!(
            "{}\n",
            json!({
                "code": 10010,
                "msg": "failed",
                "result": { "ocrResults": [{ "prunedResult": { "rec_texts": ["x"] } }] }
            })
        );
        assert!(parse_paddle_jsonl_response(&bad_jsonl).is_err());
    }

    #[test]
    fn parses_standard_ocr_results_with_rec_boxes() {
        let payload = json!({
            "logId": "test-uuid",
            "errorCode": 0,
            "errorMsg": "Success",
            "result": {
                "ocrResults": [
                    {
                        "prunedResult": {
                            "rec_texts": ["PaddleOCR", "文字识别"],
                            "rec_scores": [0.99, 0.98],
                            "rec_boxes": [
                                [10, 20, 110, 45],
                                [10, 60, 150, 90]
                            ]
                        }
                    }
                ]
            }
        });
        let (text, blocks) = parse_paddle_api_response(&payload).unwrap();
        assert_eq!(text, "PaddleOCR\n文字识别");
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0].bounds,
            Some(Rect {
                x: 10,
                y: 20,
                width: 100,
                height: 25
            })
        );
    }

    #[test]
    fn falls_back_to_dt_polys_when_rec_polys_is_null() {
        let payload = json!({
            "errorCode": 0,
            "errorMsg": "Success",
            "result": {
                "ocrResults": [
                    {
                        "prunedResult": {
                            "rec_texts": ["Hello"],
                            "rec_polys": null,
                            "dt_polys": [
                                [[32, 20], [145, 20], [145, 45], [32, 45]]
                            ]
                        }
                    }
                ]
            }
        });
        let (text, blocks) = parse_paddle_api_response(&payload).unwrap();
        assert_eq!(text, "Hello");
        assert_eq!(
            blocks[0].bounds,
            Some(Rect {
                x: 32,
                y: 20,
                width: 113,
                height: 25
            })
        );
    }

    #[test]
    fn rejects_malformed_pruned_result_and_string_or_invalid_error_codes() {
        let malformed = json!({
            "errorCode": 0,
            "result": { "ocrResults": [{ "prunedResult": {} }] }
        });
        assert!(parse_paddle_api_response(&malformed).is_err());

        let empty_ok = json!({
            "errorCode": 0,
            "result": { "ocrResults": [{ "prunedResult": { "rec_texts": [] } }] }
        });
        let (text, blocks) = parse_paddle_api_response(&empty_ok).unwrap();
        assert!(text.is_empty() && blocks.is_empty());

        let str_err = json!({
            "errorCode": "1001",
            "errorMsg": "quota exceeded",
            "result": { "ocrResults": [] }
        });
        assert!(parse_paddle_api_response(&str_err).is_err());

        let bool_err = json!({
            "errorCode": true,
            "result": { "ocrResults": [] }
        });
        assert!(parse_paddle_api_response(&bool_err).is_err());
    }

    #[test]
    fn enforces_https_for_remote_urls_with_token() {
        assert!(validate_paddle_api_url("https://aistudio.baidu.com/ocr", true).is_ok());
        assert!(validate_paddle_api_url("http://127.0.0.1:8080/ocr", true).is_ok());
        assert!(validate_paddle_api_url("http://localhost:8080/ocr", true).is_ok());
        assert!(validate_paddle_api_url("http://example.com/ocr", false).is_ok());
        assert!(validate_paddle_api_url("http://example.com/ocr", true).is_err());
    }

    #[test]
    fn parses_layout_parsing_results_fallback() {
        let payload = json!({
            "errorCode": 0,
            "errorMsg": "Success",
            "result": {
                "layoutParsingResults": [
                    {
                        "markdown": {
                            "text": "# Heading\n\nBody text"
                        }
                    }
                ]
            }
        });
        let (text, blocks) = parse_paddle_api_response(&payload).unwrap();
        assert_eq!(text, "# Heading\n\nBody text");
        assert_eq!(blocks.len(), 1);
    }

    #[tokio::test]
    async fn pinned_download_client_enforces_connection_time_address_binding() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, _) = read_full_http_request(&mut stream).await;
            assert!(
                headers
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("host: pinned.test.invalid"))
            );
            write_http_response(&mut stream, "200 OK", "text/plain", "pinned-ok").await;
        });

        // `pinned.test.invalid` does not exist in DNS; connecting succeeds strictly because
        // `resolve_to_addrs` binds the hostname to our pre-validated `SocketAddr`.
        let client = build_pinned_download_client(
            &direct_network(),
            Some(("pinned.test.invalid", &[addr])),
        )
        .unwrap();
        let resp = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .get(format!("http://pinned.test.invalid:{}/result.jsonl", addr.port()))
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resp.text().await.unwrap(), "pinned-ok");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sync_api_omits_undocumented_model_field_even_when_preset_model_is_set() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (header_str, body_bytes) = read_full_http_request(&mut stream).await;
            let body_json: Value = serde_json::from_slice(&body_bytes).unwrap();

            assert!(header_str.starts_with("POST /ocr HTTP/1.1"));
            assert!(
                header_str
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("authorization: token secret-tok-123"))
            );
            assert_eq!(body_json["fileType"], 1);
            assert_eq!(body_json["useDocOrientationClassify"], true);
            assert_eq!(body_json["useDocUnwarping"], false);
            assert_eq!(body_json["useTextlineOrientation"], true);
            assert_eq!(body_json["visualize"], false);
            assert!(
                body_json.get("model").is_none(),
                "official sync Serving API must not receive undocumented `model` property"
            );
            let b64 = body_json["file"].as_str().unwrap();
            let decoded_png = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            assert!(ImageData::from_png_bytes(&decoded_png).is_ok());

            let resp_body = json!({
                "logId": "mock-id",
                "errorCode": 0,
                "errorMsg": "Success",
                "result": {
                    "ocrResults": [{
                        "prunedResult": {
                            "rec_texts": ["测试文本"],
                            "rec_boxes": [[1, 2, 10, 12]]
                        }
                    }]
                }
            })
            .to_string();
            write_http_response(&mut stream, "200 OK", "application/json", &resp_body).await;
        });

        let mut engine = make_test_engine(
            format!("http://{addr}/ocr"),
            "secret-tok-123",
            "PP-OCRv5",
        );
        engine.use_doc_orientation_classify = true;
        engine.use_textline_orientation = true;
        let img = ImageData::new_rgba(4, 4, vec![255; 4 * 4 * 4]).unwrap();
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            engine.recognize(&img, None, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(res.text, "测试文本");
        assert_eq!(res.blocks.len(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn async_jobs_v2_pending_running_429_recovery_and_redirect_download() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1. POST /api/v2/ocr/jobs
            let (mut s1, _) = listener.accept().await.unwrap();
            let (h1, b1) = read_full_http_request(&mut s1).await;
            assert!(h1.starts_with("POST /api/v2/ocr/jobs HTTP/1.1"));
            assert!(
                h1.lines()
                    .any(|l| l.eq_ignore_ascii_case("authorization: bearer async-tok"))
            );
            assert!(h1.to_ascii_lowercase().contains("multipart/form-data"));
            let body1 = String::from_utf8_lossy(&b1);
            assert!(body1.contains("name=\"model\""));
            assert!(body1.contains("PaddleOCR-VL-1.5"));
            assert!(body1.contains("name=\"optionalPayload\""));
            let r1 = json!({ "code": 0, "msg": "ok", "data": { "jobId": "job-42" } }).to_string();
            write_http_response(&mut s1, "200 OK", "application/json", &r1).await;

            // 2. Poll 1: pending
            let (mut s2, _) = listener.accept().await.unwrap();
            let (h2, _) = read_full_http_request(&mut s2).await;
            assert!(h2.starts_with("GET /api/v2/ocr/jobs/job-42 HTTP/1.1"));
            let r2 = json!({ "code": 0, "data": { "state": "pending" } }).to_string();
            write_http_response(&mut s2, "200 OK", "application/json", &r2).await;

            // 3. Poll 2: transient HTTP 429 with Retry-After: 0
            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut s3).await;
            s3.write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            // 4. Poll 3: running
            let (mut s4, _) = listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut s4).await;
            let r4 = json!({ "code": 0, "data": { "state": "running" } }).to_string();
            write_http_response(&mut s4, "200 OK", "application/json", &r4).await;

            // 5. Poll 4: done with same-origin redirect URL
            let (mut s5, _) = listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut s5).await;
            let r5 = json!({
                "code": 0,
                "data": {
                    "state": "done",
                    "resultUrl": { "jsonUrl": format!("http://{addr}/results/redirect") }
                }
            })
            .to_string();
            write_http_response(&mut s5, "200 OK", "application/json", &r5).await;

            // 6. Download hop 1: 302 redirect to same-origin /results/job-42.jsonl
            let (mut s6, _) = listener.accept().await.unwrap();
            let (h6, _) = read_full_http_request(&mut s6).await;
            assert!(h6.starts_with("GET /results/redirect HTTP/1.1"));
            let redir = "HTTP/1.1 302 Found\r\nLocation: /results/job-42.jsonl\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            s6.write_all(redir.as_bytes()).await.unwrap();

            // 7. Download hop 2: 200 JSONL
            let (mut s7, _) = listener.accept().await.unwrap();
            let (h7, _) = read_full_http_request(&mut s7).await;
            assert!(h7.starts_with("GET /results/job-42.jsonl HTTP/1.1"));
            let jsonl = format!(
                "{}\n",
                json!({
                    "result": {
                        "layoutParsingResults": [{
                            "markdown": { "text": "# 标题\n\n异步识别成功" }
                        }]
                    }
                })
            );
            write_http_response(&mut s7, "200 OK", "text/plain", &jsonl).await;
        });

        let engine = make_test_engine(
            format!("http://{addr}/api/v2/ocr/jobs"),
            "async-tok",
            "PaddleOCR-VL-1.5",
        );
        let img = ImageData::new_rgba(4, 4, vec![255; 4 * 4 * 4]).unwrap();
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            engine.recognize(&img, None, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(res.text, "# 标题\n\n异步识别成功");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_redirect_to_disallowed_destination_is_blocked_and_errors_hide_signed_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Case A: redirect to plaintext public IP (must be blocked by hop validation)
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut s1).await;
            s1.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://8.8.8.8/evil.jsonl\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            // Case B: 403 error body containing a signed URL must NOT leak into CoreError
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut s2).await;
            write_http_response(
                &mut s2,
                "403 Forbidden",
                "text/plain",
                "SignatureDoesNotMatch for https://bos.baidu.com/job.jsonl?signature=TOP_SECRET_SIG",
            )
            .await;
        });

        let engine = make_test_engine(
            format!("http://{addr}/api/v2/ocr/jobs"),
            "async-tok",
            "PP-OCRv5",
        );
        let api_url = Url::parse(&engine.api_url).unwrap();
        let cancel = CancellationToken::new();

        let err_redir = engine
            .download_validated_result(&format!("http://{addr}/redir"), &api_url, &cancel)
            .await
            .unwrap_err();
        assert!(err_redir.to_string().contains("安全策略拒绝"));

        let err_status = engine
            .download_validated_result(&format!("http://{addr}/forbidden"), &api_url, &cancel)
            .await
            .unwrap_err();
        let msg = err_status.to_string();
        assert!(msg.contains("403"));
        assert!(!msg.contains("TOP_SECRET_SIG"));
        assert!(!msg.contains("SignatureDoesNotMatch"));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_supports_multi_hop_redirect_chain_and_enforces_hop_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Chain A: 2 consecutive redirects -> 200 OK
            let (mut s1, _) = listener.accept().await.unwrap();
            let (h1, _) = read_full_http_request(&mut s1).await;
            assert!(h1.starts_with("GET /hop1 HTTP/1.1"));
            s1.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /hop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let (mut s2, _) = listener.accept().await.unwrap();
            let (h2, _) = read_full_http_request(&mut s2).await;
            assert!(h2.starts_with("GET /hop2 HTTP/1.1"));
            s2.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let (mut s3, _) = listener.accept().await.unwrap();
            let (h3, _) = read_full_http_request(&mut s3).await;
            assert!(h3.starts_with("GET /final HTTP/1.1"));
            write_http_response(&mut s3, "200 OK", "text/plain", "multi-hop-ok").await;

            // Chain B: MAX_DOWNLOAD_REDIRECTS + 1 redirects -> must fail with hop limit error
            for hop in 0..=MAX_DOWNLOAD_REDIRECTS {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = read_full_http_request(&mut s).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: /loop/{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    hop + 1
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let engine = make_test_engine(
            format!("http://{addr}/api/v2/ocr/jobs"),
            "async-tok",
            "PP-OCRv5",
        );
        let api_url = Url::parse(&engine.api_url).unwrap();
        let cancel = CancellationToken::new();

        let bytes = engine
            .download_validated_result(&format!("http://{addr}/hop1"), &api_url, &cancel)
            .await
            .unwrap();
        assert_eq!(bytes, b"multi-hop-ok");

        let err = engine
            .download_validated_result(&format!("http://{addr}/loop/0"), &api_url, &cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("重定向次数过多"));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn async_job_total_timeout_aborts_slow_polling() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut s1).await;
            let r1 = json!({ "code": 0, "data": { "jobId": "slow-job" } }).to_string();
            write_http_response(&mut s1, "200 OK", "application/json", &r1).await;

            // Keep accepting polls and returning `running` until client times out.
            while let Ok(Ok((mut s, _))) =
                tokio::time::timeout(Duration::from_millis(500), listener.accept()).await
            {
                let _ = read_full_http_request(&mut s).await;
                let r = json!({ "code": 0, "data": { "state": "running" } }).to_string();
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{r}",
                            r.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });

        let mut engine = make_test_engine(
            format!("http://{addr}/api/v2/ocr/jobs"),
            "async-tok",
            "PP-OCRv5",
        );
        engine.async_timeout = Duration::from_millis(120);
        engine.poll_initial_interval = Duration::from_millis(40);

        let img = ImageData::new_rgba(4, 4, vec![255; 4 * 4 * 4]).unwrap();
        let err = engine
            .recognize(&img, None, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("总超时"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_http_redirect_when_built_with_no_redirect_client() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_full_http_request(&mut stream).await;
            let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://evil.example/ocr\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let engine = make_test_engine(format!("http://{addr}/ocr"), "secret-tok", "");
        let img = ImageData::new_rgba(4, 4, vec![255; 4 * 4 * 4]).unwrap();
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            engine.recognize(&img, None, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(err, CoreError::HttpStatus { status: 307, .. }));
        server.await.unwrap();
    }
}
