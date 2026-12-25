use std::net::SocketAddr;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{Client, Response};
use tokio_util::sync::CancellationToken;

use crate::config::{NetworkConfig, ProxyMode};
use crate::error::{CoreError, CoreResult};

/// Maximum error response body bytes read for diagnostics (prevents OOM from misbehaving proxies).
pub const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// Builds a shared `reqwest::Client` honoring connect timeout, idle read timeout, and proxy settings.
///
/// Uses `read_timeout` instead of a hard total timeout so long streaming LLM responses are not aborted
/// while actively producing tokens.
pub fn build_http_client(cfg: &NetworkConfig) -> CoreResult<Client> {
    build_http_client_inner(cfg, true)
}

/// Builds a `reqwest::Client` with automatic HTTP redirects disabled so sensitive POST payloads
/// (e.g. screenshots & API tokens) can never be downgraded to plaintext HTTP via `307`/`308`.
pub fn build_http_client_no_redirect(cfg: &NetworkConfig) -> CoreResult<Client> {
    build_http_client_inner(cfg, false)
}

/// Builds a dedicated, redirect-disabled, direct-only (`no_proxy`) `reqwest::Client` for
/// downloading a single validated result hop with connection-time DNS pinning (`resolve_to_addrs`).
///
/// Disabling proxies guarantees that outbound connections cannot bypass local SSRF / DNS
/// validation via proxy-side DNS resolution, while `resolve_to_addrs` binds TCP connections
/// strictly to the pre-validated `SocketAddr` list and preserves the original hostname for TLS
/// SNI and certificate verification.
pub fn build_pinned_download_client(
    cfg: &NetworkConfig,
    pinned_dns: Option<(&str, &[SocketAddr])>,
) -> CoreResult<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs.max(1)))
        .read_timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
        .user_agent("Slex/0.1")
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();

    if let Some((host, addrs)) = pinned_dns
        && !addrs.is_empty()
    {
        builder = builder.resolve_to_addrs(host, addrs);
    }

    builder
        .build()
        .map_err(|e| CoreError::Network(format!("failed to build download client: {e}")))
}

fn build_http_client_inner(cfg: &NetworkConfig, follow_redirects: bool) -> CoreResult<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs.max(1)))
        .read_timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
        .tcp_nodelay(true)
        .pool_idle_timeout(Duration::from_secs(90))
        .user_agent("Slex/0.1");

    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }

    match cfg.effective_proxy_mode() {
        ProxyMode::Direct => {
            builder = builder.no_proxy();
        }
        ProxyMode::Custom => {
            if let Some(proxy_url) = cfg
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let proxy = reqwest::Proxy::all(proxy_url).map_err(|e| {
                    // Avoid leaking proxy credentials in error messages.
                    let sanitized = sanitize_url_for_log(proxy_url);
                    CoreError::Config(format!("invalid proxy url '{sanitized}': {e}"))
                })?;
                builder = builder.proxy(proxy);
            }
        }
        ProxyMode::System => {}
    }

    builder
        .build()
        .map_err(|e| CoreError::Network(format!("failed to build http client: {e}")))
}

/// Reads an HTTP error body with cancellation support and a strict byte cap.
pub async fn read_error_body_bounded(response: Response, cancel: &CancellationToken) -> String {
    let mut buf = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let maybe_chunk = tokio::select! {
            () = cancel.cancelled() => break,
            chunk = stream.next() => chunk,
        };
        let Some(Ok(chunk)) = maybe_chunk else {
            break;
        };
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn sanitize_url_for_log(raw: &str) -> String {
    raw.find("://").map_or_else(
        || raw.to_string(),
        |scheme_end| {
            let after_scheme = &raw[scheme_end + 3..];
            after_scheme.find('@').map_or_else(
                || raw.to_string(),
                |at_pos| {
                    format!(
                        "{}***@{}",
                        &raw[..scheme_end + 3],
                        &after_scheme[at_pos + 1..]
                    )
                },
            )
        },
    )
}
