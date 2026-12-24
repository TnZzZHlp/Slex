pub mod barcode;
pub mod paddle_api;
pub mod paddle_local;
pub mod paddle_models;
pub mod vlm;

pub use barcode::{detect_codes, detect_codes_cancellable};
pub use paddle_local::PaddleOcrModelRegistry;
pub use paddle_models::{PaddleOcrModelsSnapshot, PaddleOcrVariantStatus};

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use reqwest::Client;
use tokio_util::sync::CancellationToken;

use crate::config::{NetworkConfig, OcrBackendConfig, OcrEngineConfig, PromptConfig};
use crate::error::{CoreError, CoreResult};
use crate::types::{ImageData, OcrBlock, OcrResult};

/// Unified OCR abstraction: takes an RGBA8 bitmap + optional language hint and produces text.
/// Both OS-native OCR (Windows `WinRT` / macOS Vision) and VLM vision models implement this trait.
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
    pub id: String,
    pub name: String,
    pub fixed_text: String,
}

#[async_trait]
impl OcrEngine for MockOcrEngine {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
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
            detected_language: language_hint
                .map(ToString::to_string)
                .or_else(|| Some("en".into())),
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

/// Instantiated OCR engine paired with its config ID, display name, and optional default language hint.
#[derive(Clone)]
pub struct BuiltOcrEngine {
    pub id: String,
    pub name: String,
    pub engine: Arc<dyn OcrEngine>,
    pub default_language_hint: Option<String>,
}

/// Resolves a single `OcrEngineConfig` into a runnable `BuiltOcrEngine`.
///
/// Returns `Ok(None)` only when `SystemNative` is configured on a platform without an injected
/// native OCR backend, so other enabled VLM / Mock engines can still be loaded.
#[allow(clippy::too_many_arguments)]
pub fn build_ocr_engine(
    cfg: &OcrEngineConfig,
    prompts: &PromptConfig,
    network: &NetworkConfig,
    http: Client,
    http_no_redirect: Client,
    system_native: Option<Arc<dyn OcrEngine>>,
    models_dir: Option<&Path>,
    paddle_registry: Arc<PaddleOcrModelRegistry>,
) -> CoreResult<Option<BuiltOcrEngine>> {
    match &cfg.kind {
        OcrBackendConfig::SystemNative { language_hint } => {
            let Some(engine) = system_native else {
                return Ok(None);
            };
            Ok(Some(BuiltOcrEngine {
                id: cfg.id.clone(),
                name: cfg.name.clone(),
                engine,
                default_language_hint: language_hint.clone(),
            }))
        }
        OcrBackendConfig::VlmOpenAi {
            base_url,
            api_key,
            model,
            prompt,
            active_prompt_id,
        } => {
            if base_url.trim().is_empty() || model.trim().is_empty() {
                return Err(CoreError::Config(format!(
                    "VLM OCR '{}' requires non-empty base_url and model",
                    cfg.name
                )));
            }
            let effective_prompt = prompts.resolve_ocr_prompt(active_prompt_id.as_deref(), prompt);
            Ok(Some(BuiltOcrEngine {
                id: cfg.id.clone(),
                name: cfg.name.clone(),
                engine: Arc::new(vlm::VlmOcrEngine {
                    id: cfg.id.clone(),
                    name: cfg.name.clone(),
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    model: model.clone(),
                    prompt: effective_prompt.to_string(),
                    http,
                }),
                default_language_hint: None,
            }))
        }
        OcrBackendConfig::PaddleOcrLocal { variant, .. } => Ok(Some(BuiltOcrEngine {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            engine: Arc::new(paddle_local::PaddleOcrLocalEngine::new(
                cfg.id.clone(),
                cfg.name.clone(),
                *variant,
                models_dir.map(Path::to_path_buf),
                paddle_registry,
            )),
            default_language_hint: None,
        })),
        OcrBackendConfig::PaddleOcrApi {
            api_url,
            token,
            model,
            use_doc_orientation_classify,
            use_doc_unwarping,
            use_textline_orientation,
        } => {
            paddle_api::validate_paddle_api_config(api_url, !token.trim().is_empty(), model)?;
            Ok(Some(BuiltOcrEngine {
                id: cfg.id.clone(),
                name: cfg.name.clone(),
                engine: Arc::new(paddle_api::PaddleOcrApiEngine::new(
                    cfg.id.clone(),
                    cfg.name.clone(),
                    api_url.clone(),
                    token.clone(),
                    model.clone(),
                    *use_doc_orientation_classify,
                    *use_doc_unwarping,
                    *use_textline_orientation,
                    http_no_redirect,
                    network.clone(),
                )),
                default_language_hint: None,
            }))
        }
        OcrBackendConfig::Mock { fixed_text } => Ok(Some(BuiltOcrEngine {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            engine: Arc::new(MockOcrEngine {
                id: cfg.id.clone(),
                name: cfg.name.clone(),
                fixed_text: fixed_text.clone(),
            }),
            default_language_hint: None,
        })),
    }
}
