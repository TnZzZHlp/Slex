use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};
use crate::http::read_error_body_bounded;
use crate::translator::{StreamSink, TranslateRequest, Translator};
use crate::types::Language;

/// `DeepL` official API (Free / Pro) and `DeepLX` compatible translator.
pub struct DeepLTranslator {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub api_key: String,
    pub is_deeplx: bool,
    pub http: Client,
}

#[async_trait]
impl Translator for DeepLTranslator {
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
        let request = if self.is_deeplx {
            let mut body = json!({
                "text": req.text,
                "target_lang": req.target_lang.deepl_code(),
            });
            if req.source_lang != Language::Auto {
                body["source_lang"] = json!(req.source_lang.deepl_code());
            }
            let mut r = self.http.post(&self.endpoint).json(&body);
            if !self.api_key.trim().is_empty() {
                r = r.bearer_auth(self.api_key.trim());
            }
            r
        } else {
            let mut body = json!({
                "text": [req.text],
                "target_lang": req.target_lang.deepl_code(),
            });
            if req.source_lang != Language::Auto {
                body["source_lang"] = json!(req.source_lang.deepl_code());
            }
            self.http
                .post(&self.endpoint)
                .header(
                    "Authorization",
                    format!("DeepL-Auth-Key {}", self.api_key.trim()),
                )
                .json(&body)
        };

        let response = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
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
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = response.json() => res.map_err(|e| CoreError::Serialization(e.to_string()))?,
        };

        let translated = if self.is_deeplx {
            val.get("data").and_then(Value::as_str)
        } else {
            val.pointer("/translations/0/text").and_then(Value::as_str)
        };

        translated
            .map(ToString::to_string)
            .ok_or_else(|| CoreError::Provider {
                provider: self.id.clone(),
                message: "unexpected DeepL/DeepLX response format".into(),
            })
    }
}
