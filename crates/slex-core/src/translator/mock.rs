use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};
use crate::translator::{StreamSink, TranslateRequest, Translator};

/// Deterministic streaming mock translator for tests and UI verification.
pub struct MockTranslator {
    pub id: String,
    pub name: String,
    pub latency_ms: u64,
    pub chunk_delay_ms: u64,
    pub simulate_error: Option<String>,
}

#[async_trait]
impl Translator for MockTranslator {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn supports_streaming(&self) -> bool {
        self.chunk_delay_ms > 0
    }

    async fn translate(
        &self,
        req: &TranslateRequest,
        on_delta: StreamSink,
        cancel: CancellationToken,
    ) -> CoreResult<String> {
        if self.latency_ms > 0 {
            tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                () = tokio::time::sleep(Duration::from_millis(self.latency_ms)) => {}
            }
        }

        if let Some(err_msg) = &self.simulate_error {
            return Err(CoreError::Provider {
                provider: self.id.clone(),
                message: err_msg.clone(),
            });
        }

        let target_label = req.target_lang.code();
        let rendered = format!("[{}:{}] {}", self.id, target_label, req.text);

        if self.chunk_delay_ms == 0 {
            return Ok(rendered);
        }

        let mut acc = String::new();
        for ch in rendered.chars() {
            tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                () = tokio::time::sleep(Duration::from_millis(self.chunk_delay_ms)) => {}
            }
            let piece = ch.to_string();
            acc.push_str(&piece);
            on_delta(piece);
        }

        Ok(acc)
    }
}
