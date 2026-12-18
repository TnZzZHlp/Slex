use async_trait::async_trait;
use reqwest::Client;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};
use crate::http::read_error_body_bounded;
use crate::translator::{StreamSink, TranslateRequest, Translator};

/// Lightweight Google Translate web endpoint (no API key required).
pub struct GoogleTranslator {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub http: Client,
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
        let request = self.http.get(&self.endpoint).query(&[
            ("client", "gtx"),
            ("sl", req.source_lang.code()),
            ("tl", req.target_lang.code()),
            ("dt", "t"),
            ("q", req.text.as_str()),
        ]);

        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = request.send() => res.map_err(|e| CoreError::Network(e.to_string()))?,
        };

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body_bounded(response, &cancel).await;
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }

        let val: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = response.json() => res.map_err(|e| CoreError::Serialization(e.to_string()))?,
        };

        parse_google_response(&val).ok_or_else(|| CoreError::Provider {
            provider: self.id.clone(),
            message: "unexpected google translate response format".into(),
        })
    }
}

pub(crate) fn parse_google_response(val: &Value) -> Option<String> {
    let sentences = val.get(0)?.as_array()?;
    let mut out = String::new();
    for seg in sentences {
        if let Some(piece) = seg.get(0).and_then(Value::as_str) {
            out.push_str(piece);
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
}
