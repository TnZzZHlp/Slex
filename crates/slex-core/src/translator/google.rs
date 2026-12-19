use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{ACCEPT, USER_AGENT};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};
use crate::http::read_error_body_bounded;
use crate::translator::{StreamSink, TranslateRequest, Translator};

const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const DEFAULT_GOOGLE_ENDPOINT: &str = "https://translate.googleapis.com/translate_a/single";
const CLIENTS5_GOOGLE_ENDPOINT: &str = "https://clients5.google.com/translate_a/t";

/// Lightweight Google Translate web endpoint (no API key required).
pub struct GoogleTranslator {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub http: Client,
}

#[derive(Clone, Copy)]
struct GoogleAttempt<'a> {
    url: &'a str,
    client: &'a str,
    include_dt: bool,
}

impl GoogleTranslator {
    fn attempts(&self) -> Vec<GoogleAttempt<'_>> {
        let trimmed = self.endpoint.trim();
        let is_default = trimmed.eq_ignore_ascii_case(DEFAULT_GOOGLE_ENDPOINT);

        if is_default {
            vec![
                GoogleAttempt {
                    url: trimmed,
                    client: "gtx",
                    include_dt: true,
                },
                GoogleAttempt {
                    url: trimmed,
                    client: "dict-chrome-ex",
                    include_dt: true,
                },
                GoogleAttempt {
                    url: CLIENTS5_GOOGLE_ENDPOINT,
                    client: "dict-chrome-ex",
                    include_dt: false,
                },
            ]
        } else {
            vec![GoogleAttempt {
                url: trimmed,
                client: "gtx",
                include_dt: true,
            }]
        }
    }

    async fn send_attempt(
        &self,
        attempt: GoogleAttempt<'_>,
        req: &TranslateRequest,
        cancel: &CancellationToken,
    ) -> CoreResult<String> {
        let mut query = vec![
            ("client", attempt.client),
            ("sl", req.source_lang.code()),
            ("tl", req.target_lang.code()),
        ];
        if attempt.include_dt {
            query.push(("dt", "t"));
        }

        let request = self
            .http
            .post(attempt.url)
            .header(USER_AGENT, BROWSER_USER_AGENT)
            .header(ACCEPT, "application/json, text/plain, */*")
            .query(&query)
            .form(&[("q", req.text.as_str())]);

        let response = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = request.send() => res.map_err(|e| CoreError::Network(e.to_string()))?,
        };

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body_bounded(response, cancel).await;
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }

        let val: Value = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = response.json() => res.map_err(|e| CoreError::Serialization(e.to_string()))?,
        };

        parse_google_response(&val).ok_or_else(|| CoreError::Provider {
            provider: self.id.clone(),
            message: "unexpected google translate response format".into(),
        })
    }
}

#[async_trait]
impl Translator for GoogleTranslator {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    async fn translate(
        &self,
        req: &TranslateRequest,
        _on_delta: StreamSink,
        cancel: CancellationToken,
    ) -> CoreResult<String> {
        let attempts = self.attempts();
        let mut last_err: Option<CoreError> = None;

        for (idx, attempt) in attempts.iter().enumerate() {
            match self.send_attempt(*attempt, req, &cancel).await {
                Ok(text) => return Ok(text),
                Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                Err(CoreError::HttpStatus { status, body })
                    if (status == 429 || status == 503) && idx + 1 < attempts.len() =>
                {
                    tracing::warn!(
                        provider = %self.id,
                        status,
                        url = %sanitize_url_for_log(attempt.url),
                        client = attempt.client,
                        "google translate rate-limited, falling back to next client pool"
                    );
                    last_err = Some(CoreError::HttpStatus { status, body });
                }
                Err(CoreError::HttpStatus { status: 429, .. }) => {
                    return Err(CoreError::Provider {
                        provider: self.id.clone(),
                        message: "Google 翻译当前 IP 请求过于频繁 (HTTP 429)，请稍后重试、切换代理节点，或在设置中改用 DeepL / OpenAI 等翻译源".into(),
                    });
                }
                Err(e) => return Err(e),
            }
        }

        match last_err {
            Some(CoreError::HttpStatus { status: 429, .. }) => Err(CoreError::Provider {
                provider: self.id.clone(),
                message: "Google 翻译当前 IP 请求过于频繁 (HTTP 429)，请稍后重试、切换代理节点，或在设置中改用 DeepL / OpenAI 等翻译源".into(),
            }),
            Some(e) => Err(e),
            None => Err(CoreError::Provider {
                provider: self.id.clone(),
                message: "google translate failed with no attempts".into(),
            }),
        }
    }
}

fn sanitize_url_for_log(raw: &str) -> String {
    let without_query = raw.split('?').next().unwrap_or(raw);
    if let Some(scheme_end) = without_query.find("://") {
        let after_scheme = &without_query[scheme_end + 3..];
        if let Some(at_pos) = after_scheme.find('@') {
            return format!(
                "{}***@{}",
                &without_query[..scheme_end + 3],
                &after_scheme[at_pos + 1..]
            );
        }
    }
    without_query.to_string()
}

pub(crate) fn parse_google_response(val: &Value) -> Option<String> {
    // Format 1: dj=1 / dict object `{ "sentences": [ { "trans": "..." }, ... ] }`
    if let Some(sentences) = val.get("sentences").and_then(Value::as_array) {
        let mut out = String::new();
        for seg in sentences {
            if let Some(piece) = seg.get("trans").and_then(Value::as_str) {
                out.push_str(piece);
            }
        }
        return if out.is_empty() { None } else { Some(out) };
    }

    let arr = val.as_array()?;
    let first = arr.first()?;

    // Format 2: clients5 `["translated text"]`
    if first.is_string() {
        let mut out = String::new();
        for item in arr {
            if let Some(piece) = item.as_str() {
                out.push_str(piece);
            }
        }
        return if out.is_empty() { None } else { Some(out) };
    }

    let first_arr = first.as_array()?;
    let mut out = String::new();
    if first_arr.first().is_some_and(Value::is_array) {
        // Format 3: translate_a/single `[[["seg1", "src1"], ["seg2", "src2"]], null, "en"]`
        for seg in first_arr {
            if let Some(piece) = seg.get(0).and_then(Value::as_str) {
                out.push_str(piece);
            }
        }
    } else if first_arr.first().is_some_and(Value::is_string) {
        // Format 4: clients5 `[["translated text", "en"]]`
        for seg in arr {
            if let Some(piece) = seg.get(0).and_then(Value::as_str) {
                out.push_str(piece);
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_multi_segment_google_payload() {
        let payload = json!([
            [
                ["你好，", "Hello, ", null, null, 1],
                ["世界！", "world!", null, null, 1]
            ],
            null,
            "en"
        ]);
        assert_eq!(
            parse_google_response(&payload),
            Some("你好，世界！".to_string())
        );
    }

    #[test]
    fn parses_clients5_and_object_google_payloads() {
        assert_eq!(
            parse_google_response(&json!([["你好世界", "en"]])),
            Some("你好世界".to_string())
        );
        assert_eq!(
            parse_google_response(&json!(["你好世界"])),
            Some("你好世界".to_string())
        );
        assert_eq!(
            parse_google_response(&json!({
                "sentences": [
                    { "trans": "你好，", "orig": "Hello, " },
                    { "trans": "世界！", "orig": "world!" }
                ]
            })),
            Some("你好，世界！".to_string())
        );
    }
}
