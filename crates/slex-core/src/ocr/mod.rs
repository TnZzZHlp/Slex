pub mod vlm;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use reqwest::Client;
use tokio_util::sync::CancellationToken;

use crate::config::OcrBackendConfig;
use crate::error::{CoreError, CoreResult};
use crate::types::{ImageData, OcrBlock, OcrResult};

/// Unified OCR abstraction: takes an RGBA8 bitmap + optional language hint and produces text.
/// Both OS-native OCR (Windows WinRT / macOS Vision) and VLM vision models implement this trait.
#[async_trait]
pub trait OcrEngine: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;

    async fn recognize(
        &self,
        image: &ImageData,
        language_hint: Option<&str>,
        cancel: CancellationToken,
    ) -> CoreResult<OcrResult>;
}

/// Deterministic mock OCR engine for tests and headless UI verification.
pub struct MockOcrEngine {
    pub fixed_text: String,
}

#[async_trait]
impl OcrEngine for MockOcrEngine {
    fn id(&self) -> &str {
        "mock_ocr"
    }

    fn name(&self) -> &str {
        "Mock OCR"
    }

    async fn recognize(
        &self,
        _image: &ImageData,
        language_hint: Option<&str>,
        cancel: CancellationToken,
    ) -> CoreResult<OcrResult> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let start = Instant::now();
        Ok(OcrResult {
            text: self.fixed_text.clone(),
            blocks: vec![OcrBlock {
                text: self.fixed_text.clone(),
                bounds: None,
            }],
            detected_language: language_hint.map(ToString::to_string).or(Some("en".into())),
            latency_ms: start.elapsed().as_millis() as u64,
        })
    }
}

/// Resolves the active `(OcrEngine, language_hint)` from config, injecting platform-native OCR
/// when `OcrBackendConfig::SystemNative` is selected.
pub fn build_ocr_engine(
    cfg: &OcrBackendConfig,
    http: Client,
    system_native: Option<Arc<dyn OcrEngine>>,
) -> CoreResult<(Arc<dyn OcrEngine>, Option<String>)> {
    match cfg {
        OcrBackendConfig::SystemNative { language_hint } => {
            let engine = system_native.ok_or_else(|| {
                CoreError::Ocr(
                    "system native OCR backend is not registered on this platform".into(),
                )
            })?;
            Ok((engine, language_hint.clone()))
        }
        OcrBackendConfig::VlmOpenAi {
            base_url,
            api_key,
            model,
            prompt,
        } => {
            if base_url.trim().is_empty() || model.trim().is_empty() {
                return Err(CoreError::Config(
                    "VLM OCR requires non-empty base_url and model".into(),
                ));
            }
            Ok((
                Arc::new(vlm::VlmOcrEngine {
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    model: model.clone(),
                    prompt: prompt.clone(),
                    http,
                }),
                None,
            ))
        }
        OcrBackendConfig::Mock { fixed_text } => Ok((
            Arc::new(MockOcrEngine {
                fixed_text: fixed_text.clone(),
            }),
            None,
        )),
    }
}
