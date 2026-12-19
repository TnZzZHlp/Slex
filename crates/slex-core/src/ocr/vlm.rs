use std::time::Instant;

use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};
use crate::http::read_error_body_bounded;
use crate::ocr::OcrEngine;
use crate::types::{ImageData, OcrBlock, OcrResult};

/// OpenAI-compatible Vision LLM OCR backend plugged into the same `OcrEngine` trait.
pub struct VlmOcrEngine {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub prompt: String,
    pub http: Client,
}

impl VlmOcrEngine {
    fn endpoint_url(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }
}

#[async_trait]
impl OcrEngine for VlmOcrEngine {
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
        let start = Instant::now();

        // Offload CPU-heavy PNG + Base64 encoding to blocking pool so Tokio workers stay responsive.
        let img_owned = image.clone();
        let encode_handle = tokio::task::spawn_blocking(move || img_owned.to_png_base64_data_url());
        let data_url = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = encode_handle => {
                res.map_err(|e| CoreError::Ocr(format!("image encoding task failed: {e}")))??
            }
        };

        let body = json!({
            "model": self.model,
            "temperature": 0.0,
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": self.prompt },
                        { "type": "image_url", "image_url": { "url": data_url } }
                    ]
                }
            ]
        });

        let mut request = self.http.post(self.endpoint_url()).json(&body);
        if !self.api_key.trim().is_empty() {
            request = request.bearer_auth(self.api_key.trim());
        }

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

        if let Some(err_obj) = val.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str).map_or_else(|| err_obj.to_string(), ToString::to_string);
            return Err(CoreError::Ocr(msg));
        }

        let raw_text = val
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CoreError::Ocr("missing choices[0].message.content in VLM response".into())
            })?;
        let text = strip_outer_markdown_fence(raw_text).to_string();

        Ok(OcrResult {
            blocks: vec![OcrBlock {
                text: text.clone(),
                bounds: None,
            }],
            text,
            detected_language: None,
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

/// Unwraps an outer ```` ```markdown ... ``` ```` or ```` ```md ... ``` ```` fence when a VLM
/// encloses its entire response in a single top-level markdown code block.
pub(crate) fn strip_outer_markdown_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let Some(first_nl) = rest.find('\n') else {
        return trimmed;
    };
    let lang = rest[..first_nl].trim();
    if !lang.eq_ignore_ascii_case("markdown") && !lang.eq_ignore_ascii_case("md") {
        return trimmed;
    }
    let after_open = &rest[first_nl + 1..];
    let Some(inner) = after_open.strip_suffix("```") else {
        return trimmed;
    };
    if !inner.is_empty() && !inner.ends_with('\n') {
        return trimmed;
    }

    let mut nested_open = false;
    for line in inner.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            if nested_open {
                if t.trim_end() == "```" {
                    nested_open = false;
                }
            } else if t.trim_end() == "```" {
                return trimmed;
            } else {
                nested_open = true;
            }
        }
    }
    if nested_open {
        return trimmed;
    }
    inner.trim()
}

#[cfg(test)]
mod tests {
    use super::strip_outer_markdown_fence;

    #[test]
    fn strips_single_outer_markdown_fence_preserving_nested_code() {
        let input = "```markdown\n# Title\n\n$e^{i\\pi} + 1 = 0$\n\n```rust\nfn main() {}\n```\n```";
        assert_eq!(
            strip_outer_markdown_fence(input),
            "# Title\n\n$e^{i\\pi} + 1 = 0$\n\n```rust\nfn main() {}\n```"
        );
    }

    #[test]
    fn keeps_non_markdown_fences_and_multiple_blocks_intact() {
        let code = "```rust\nfn main() {}\n```";
        assert_eq!(strip_outer_markdown_fence(code), code);

        let multi = "```md\nfirst\n```\n\nbetween\n\n```rust\nsecond\n```";
        assert_eq!(strip_outer_markdown_fence(multi), multi);
    }
}
