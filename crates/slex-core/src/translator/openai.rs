use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde::de::{self, SeqAccess, Visitor};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};
use crate::http::read_error_body_bounded;
use crate::translator::{StreamSink, TranslateRequest, Translator};

/// Upper bound for an unterminated SSE line or multi-line event payload (2 MiB).
const MAX_SSE_BUFFER_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound for total accumulated translation output from a single stream (4 MiB).
const MAX_TRANSLATION_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// OpenAI-compatible Chat Completions translator supporting true byte-safe SSE streaming.
/// Compatible with `OpenAI`, `DeepSeek`, `OpenRouter`, Ollama (`/v1/chat/completions`), etc.
pub struct OpenAiTranslator {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub system_prompt: String,
    pub user_prompt_template: String,
    pub temperature: f32,
    pub stream: bool,
    pub http: Client,
}

impl OpenAiTranslator {
    fn endpoint_url(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    fn render_user_prompt(&self, req: &TranslateRequest) -> String {
        let rendered = self
            .user_prompt_template
            .replace("{source}", req.source_lang.prompt_name())
            .replace("{target}", req.target_lang.prompt_name());
        if rendered.contains("{text}") {
            rendered.replace("{text}", &req.text)
        } else if rendered.trim().is_empty() {
            req.text.clone()
        } else {
            format!("{rendered}\n\n{}", req.text)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SseEvent {
    Chunk {
        delta: Option<String>,
        finish_reason: Option<String>,
    },
    Done,
}

#[derive(Deserialize)]
struct SseChoice {
    delta: Option<SseDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct SseDelta {
    content: Option<String>,
}

fn deserialize_first_choice<'de, D>(deserializer: D) -> Result<Option<SseChoice>, D::Error>
where
    D: de::Deserializer<'de>,
{
    struct FirstChoiceVisitor;

    impl<'de> Visitor<'de> for FirstChoiceVisitor {
        type Value = Option<SseChoice>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a sequence of choices")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let first = seq.next_element::<SseChoice>()?;
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(first)
        }
    }

    deserializer.deserialize_seq(FirstChoiceVisitor)
}

#[derive(Deserialize)]
struct SsePayloadWrapper {
    error: Option<Value>,
    #[serde(default, rename = "choices", deserialize_with = "deserialize_first_choice")]
    first_choice: Option<SseChoice>,
}

/// Byte-buffered SSE frame decoder that preserves multi-byte UTF-8 sequences split across TCP chunks
/// and supports multi-line `data:` SSE events per the WHATWG `EventSource` specification.
#[derive(Debug, Default)]
pub(crate) struct SseDecoder {
    provider_id: String,
    buf: Vec<u8>,
    event_data_lines: Vec<String>,
    event_data_bytes: usize,
}

impl SseDecoder {
    pub fn new(provider_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            buf: Vec::new(),
            event_data_lines: Vec::new(),
            event_data_bytes: 0,
        }
    }

    pub fn push_chunk(&mut self, chunk: &[u8]) -> CoreResult<Vec<SseEvent>> {
        if self.buf.len().saturating_add(chunk.len()) > MAX_SSE_BUFFER_BYTES {
            return Err(CoreError::Provider {
                provider: self.provider_id.clone(),
                message: "SSE line buffer exceeded 2 MiB limit".into(),
            });
        }
        self.buf.extend_from_slice(chunk);

        let mut events = Vec::new();
        let mut cursor = 0usize;

        while let Some(rel_nl) = self.buf[cursor..].iter().position(|&b| b == b'\n') {
            let line_end = cursor + rel_nl;
            let mut line_bytes = &self.buf[cursor..line_end];
            if line_bytes.ends_with(b"\r") {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            let line = std::str::from_utf8(line_bytes)
                .map_err(|e| CoreError::Serialization(format!("invalid UTF-8 in SSE stream: {e}")))?;

            process_sse_line(
                &self.provider_id,
                &mut self.event_data_lines,
                &mut self.event_data_bytes,
                line,
                &mut events,
            )?;
            cursor = line_end + 1;
        }

        if cursor > 0 {
            self.buf.drain(..cursor);
        }

        Ok(events)
    }

    /// Flushes any trailing unterminated line/event when the byte stream reaches EOF.
    pub fn finish(&mut self) -> CoreResult<Vec<SseEvent>> {
        let mut events = Vec::new();
        if !self.buf.is_empty() {
            let mut trailing = self.buf.as_slice();
            if trailing.ends_with(b"\r") {
                trailing = &trailing[..trailing.len() - 1];
            }
            let line = std::str::from_utf8(trailing)
                .map_err(|e| CoreError::Serialization(format!("invalid UTF-8 at SSE EOF: {e}")))?;
            process_sse_line(
                &self.provider_id,
                &mut self.event_data_lines,
                &mut self.event_data_bytes,
                line,
                &mut events,
            )?;
            self.buf.clear();
        }
        flush_sse_event(
            &self.provider_id,
            &mut self.event_data_lines,
            &mut self.event_data_bytes,
            &mut events,
        )?;
        Ok(events)
    }
}

fn process_sse_line(
    provider_id: &str,
    event_data_lines: &mut Vec<String>,
    event_data_bytes: &mut usize,
    line: &str,
    events: &mut Vec<SseEvent>,
) -> CoreResult<()> {
    if line.is_empty() {
        return flush_sse_event(provider_id, event_data_lines, event_data_bytes, events);
    }
    // SSE comment / keep-alive line
    if line.starts_with(':') {
        return Ok(());
    }
    if let Some(rest) = line.strip_prefix("data:") {
        let value = rest.strip_prefix(' ').unwrap_or(rest);
        // Some OpenAI-compatible servers emit consecutive `data: {...}` lines without blank lines.
        // If we already have a complete standalone JSON object or `[DONE]` buffered, flush it first
        // only if the buffered lines already parse; otherwise accumulate for multi-line SSE data.
        if !event_data_lines.is_empty() {
            let is_complete = if event_data_lines.len() == 1 {
                let single = event_data_lines[0].trim();
                single == "[DONE]" || serde_json::from_str::<de::IgnoredAny>(single).is_ok()
            } else {
                let candidate = event_data_lines.join("\n");
                let trimmed = candidate.trim();
                trimmed == "[DONE]" || serde_json::from_str::<de::IgnoredAny>(trimmed).is_ok()
            };
            if is_complete {
                flush_sse_event(provider_id, event_data_lines, event_data_bytes, events)?;
            }
        }
        if event_data_bytes.saturating_add(value.len()) > MAX_SSE_BUFFER_BYTES {
            return Err(CoreError::Provider {
                provider: provider_id.to_string(),
                message: "SSE multi-line event payload exceeded 2 MiB limit".into(),
            });
        }
        *event_data_bytes += value.len();
        event_data_lines.push(value.to_string());
    }
    // Ignore other standard SSE fields (`event:`, `id:`, `retry:`)
    Ok(())
}

fn flush_sse_event(
    provider_id: &str,
    event_data_lines: &mut Vec<String>,
    event_data_bytes: &mut usize,
    events: &mut Vec<SseEvent>,
) -> CoreResult<()> {
    if event_data_lines.is_empty() {
        return Ok(());
    }
    let joined;
    let payload: &str = if event_data_lines.len() == 1 {
        event_data_lines[0].as_str()
    } else {
        joined = event_data_lines.join("\n");
        joined.as_str()
    };

    let trimmed = payload.trim();
    let res = if trimmed.is_empty() {
        Ok(())
    } else if trimmed == "[DONE]" {
        events.push(SseEvent::Done);
        Ok(())
    } else {
        parse_sse_json_payload(provider_id, trimmed, events)
    };

    event_data_lines.clear();
    *event_data_bytes = 0;
    res
}

fn parse_sse_json_payload(
    provider_id: &str,
    trimmed: &str,
    events: &mut Vec<SseEvent>,
) -> CoreResult<()> {
    let parsed: SsePayloadWrapper = serde_json::from_str(trimmed).map_err(|e| {
        CoreError::Serialization(format!("failed to parse SSE JSON payload: {e}"))
    })?;

    if let Some(err_obj) = parsed.error {
        let msg = err_obj
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| err_obj.to_string(), ToString::to_string);
        return Err(CoreError::Provider {
            provider: provider_id.to_string(),
            message: msg,
        });
    }

    if let Some(choice) = parsed.first_choice {
        let delta = choice
            .delta
            .and_then(|d| d.content)
            .filter(|s| !s.is_empty());
        let finish_reason = choice.finish_reason.filter(|s| !s.is_empty());
        if delta.is_some() || finish_reason.is_some() {
            events.push(SseEvent::Chunk {
                delta,
                finish_reason,
            });
        }
    }
    Ok(())
}

#[async_trait]
impl Translator for OpenAiTranslator {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn supports_streaming(&self) -> bool {
        self.stream
    }

    async fn translate(
        &self,
        req: &TranslateRequest,
        on_delta: StreamSink,
        cancel: CancellationToken,
    ) -> CoreResult<String> {
        if self.base_url.trim().is_empty() || self.model.trim().is_empty() {
            return Err(CoreError::Provider {
                provider: self.id.clone(),
                message: "OpenAI translator requires non-empty base_url and model".into(),
            });
        }
        let url = self.endpoint_url();
        let body = json!({
            "model": self.model,
            "temperature": self.temperature,
            "stream": self.stream,
            "messages": [
                { "role": "system", "content": self.system_prompt },
                { "role": "user", "content": self.render_user_prompt(req) }
            ]
        });

        let mut request = self.http.post(&url).json(&body);
        if !self.api_key.trim().is_empty() {
            request = request.bearer_auth(self.api_key.trim());
        }

        let response = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = request.send() => res.map_err(|e| CoreError::Network(e.to_string()))?,
        };

        let status = response.status();
        if !status.is_success() {
            let text = read_error_body_bounded(response, &cancel).await;
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                body: text,
            });
        }

        if !self.stream {
            let val: Value = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                res = response.json() => res.map_err(|e| CoreError::Serialization(e.to_string()))?,
            };
            if let Some(err_obj) = val.get("error") {
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str).map_or_else(|| err_obj.to_string(), ToString::to_string);
                return Err(CoreError::Provider {
                    provider: self.id.clone(),
                    message: msg,
                });
            }
            let content = val
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .ok_or_else(|| CoreError::Provider {
                    provider: self.id.clone(),
                    message: "missing choices[0].message.content in response".into(),
                })?;
            return Ok(content.trim().to_string());
        }

        let mut full_text = String::new();
        let mut decoder = SseDecoder::new(self.id.clone());
        let mut saw_done = false;
        let mut saw_finish_reason: Option<String> = None;
        let mut byte_stream = response.bytes_stream();

        loop {
            let maybe_chunk = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                chunk = byte_stream.next() => chunk,
            };

            let Some(chunk_res) = maybe_chunk else {
                break;
            };
            let chunk = chunk_res.map_err(|e| CoreError::Network(e.to_string()))?;

            for ev in decoder.push_chunk(&chunk)? {
                match ev {
                    SseEvent::Chunk {
                        delta,
                        finish_reason,
                    } => {
                        if let Some(d) = delta {
                            if full_text.len().saturating_add(d.len())
                                > MAX_TRANSLATION_OUTPUT_BYTES
                            {
                                return Err(CoreError::Provider {
                                    provider: self.id.clone(),
                                    message: "streamed translation output exceeded 4 MiB limit"
                                        .into(),
                                });
                            }
                            full_text.push_str(&d);
                            on_delta(d);
                        }
                        if let Some(reason) = finish_reason {
                            if matches!(reason.as_str(), "content_filter" | "error") {
                                return Err(CoreError::Provider {
                                    provider: self.id.clone(),
                                    message: format!("stream terminated abnormally: {reason}"),
                                });
                            }
                            saw_finish_reason = Some(reason);
                        }
                    }
                    SseEvent::Done => {
                        saw_done = true;
                        break;
                    }
                }
            }

            if saw_done {
                break;
            }
        }

        if !saw_done {
            for ev in decoder.finish()? {
                match ev {
                    SseEvent::Chunk {
                        delta,
                        finish_reason,
                    } => {
                        if let Some(d) = delta {
                            if full_text.len().saturating_add(d.len())
                                > MAX_TRANSLATION_OUTPUT_BYTES
                            {
                                return Err(CoreError::Provider {
                                    provider: self.id.clone(),
                                    message: "streamed translation output exceeded 4 MiB limit"
                                        .into(),
                                });
                            }
                            full_text.push_str(&d);
                            on_delta(d);
                        }
                        if let Some(reason) = finish_reason {
                            if matches!(reason.as_str(), "content_filter" | "error") {
                                return Err(CoreError::Provider {
                                    provider: self.id.clone(),
                                    message: format!("stream terminated abnormally: {reason}"),
                                });
                            }
                            saw_finish_reason = Some(reason);
                        }
                    }
                    SseEvent::Done => {
                        saw_done = true;
                    }
                }
            }
        }

        if !saw_done && saw_finish_reason.is_none() {
            return Err(CoreError::Network(
                "SSE stream ended prematurely without [DONE] or finish_reason".into(),
            ));
        }

        Ok(full_text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_multibyte_utf8_split_across_tcp_chunks() {
        let payload =
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好世界\"}}]}\n\ndata: [DONE]\n\n";
        let bytes = payload.as_bytes();
        // Split right inside the 3-byte UTF-8 sequence of '你' (0xE4 0xBD 0xA0)
        let split_at = payload.find("你").unwrap() + 1;

        let mut decoder = SseDecoder::new("openai");
        let ev1 = decoder.push_chunk(&bytes[..split_at]).unwrap();
        assert_eq!(ev1, Vec::<SseEvent>::new());

        let ev2 = decoder.push_chunk(&bytes[split_at..]).unwrap();
        assert_eq!(
            ev2,
            vec![
                SseEvent::Chunk {
                    delta: Some("你好世界".into()),
                    finish_reason: None,
                },
                SseEvent::Done,
            ]
        );
    }

    #[test]
    fn supports_multiline_sse_data_event() {
        let raw = concat!(
            "data: {\"choices\":[{\n",
            "data: \"delta\":{\"content\":\"hi\"},\n",
            "data: \"finish_reason\":\"stop\"\n",
            "data: }]}\n\n"
        );
        let mut decoder = SseDecoder::new("openai");
        let events = decoder.push_chunk(raw.as_bytes()).unwrap();
        assert_eq!(
            events,
            vec![SseEvent::Chunk {
                delta: Some("hi".into()),
                finish_reason: Some("stop".into()),
            }]
        );
    }

    #[test]
    fn surfaces_sse_error_objects_and_invalid_json() {
        let mut decoder = SseDecoder::new("openai");
        let err = decoder
            .push_chunk(b"data: {\"error\":{\"message\":\"quota exceeded\"}}\n\n")
            .unwrap_err();
        assert!(err.to_string().contains("quota exceeded"));

        let mut decoder2 = SseDecoder::new("openai");
        let err2 = decoder2.push_chunk(b"data: {not json\n\n").unwrap_err();
        assert!(matches!(err2, CoreError::Serialization(_)));
    }

    #[test]
    fn rejects_multiline_sse_event_exceeding_limit() {
        let mut decoder = SseDecoder::new("openai");
        let line = format!("data: {}\n", "a".repeat(512 * 1024));
        // 5 lines x 512 KiB = 2.5 MiB > 2 MiB limit
        let mut saw_err = false;
        for _ in 0..5 {
            if let Err(err) = decoder.push_chunk(line.as_bytes()) {
                assert!(err.to_string().contains("2 MiB limit"));
                saw_err = true;
                break;
            }
        }
        assert!(saw_err);
    }

    #[tokio::test]
    async fn translate_rejects_empty_or_whitespace_base_url_or_model() {
        let http = Client::new();
        for (url, model) in [
            ("", "gpt-4o-mini"),
            ("https://api.openai.com/v1", ""),
            ("   ", "   "),
        ] {
            let tr = OpenAiTranslator {
                id: "openai_custom".into(),
                name: "OpenAI 兼容".into(),
                base_url: url.into(),
                api_key: String::new(),
                model: model.into(),
                system_prompt: "sys".into(),
                user_prompt_template: "{text}".into(),
                temperature: 0.2,
                stream: false,
                http: http.clone(),
            };
            let req = TranslateRequest {
                text: "hello".into(),
                source_lang: crate::types::Language::En,
                target_lang: crate::types::Language::ZhCn,
            };
            let err = tr
                .translate(&req, std::sync::Arc::new(|_| {}), CancellationToken::new())
                .await
                .unwrap_err();
            assert!(
                matches!(err, CoreError::Provider { .. }),
                "expected Provider error for url={url:?}, model={model:?}, got {err:?}"
            );
            assert!(err.to_string().contains("non-empty base_url and model"));
        }
    }
}
