pub mod deepl;
pub mod google;
pub mod mock;
pub mod openai;

use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Client;
use tokio_util::sync::CancellationToken;

use crate::config::{PromptConfig, TranslatorConfig, TranslatorKind};
use crate::error::CoreResult;
use crate::protocol::ProviderDescriptor;
use crate::types::Language;

/// Input to a translation provider.
#[derive(Debug, Clone)]
pub struct TranslateRequest {
    pub text: String,
    pub source_lang: Language,
    pub target_lang: Language,
}

/// Callback sink for streaming delta fragments from a translator.
pub type StreamSink = Arc<dyn Fn(String) + Send + Sync>;

/// Unified abstraction implemented by every translation engine.
#[async_trait]
pub trait Translator: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn supports_streaming(&self) -> bool;

    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: self.id().to_string(),
            name: self.name().to_string(),
            supports_streaming: self.supports_streaming(),
        }
    }

    /// Executes translation. Streaming engines should emit incremental chunks via `on_delta`
    /// AND return the complete translated string at the end.
    async fn translate(
        &self,
        req: &TranslateRequest,
        on_delta: StreamSink,
        cancel: CancellationToken,
    ) -> CoreResult<String>;
}

/// Instantiates a concrete `Translator` from its configuration entry.
pub fn build_translator(
    cfg: &TranslatorConfig,
    prompts: &PromptConfig,
    http: Client,
) -> Arc<dyn Translator> {
    match &cfg.kind {
        TranslatorKind::OpenAi {
            base_url,
            api_key,
            model,
            system_prompt,
            user_prompt_template,
            active_prompt_id,
            temperature,
            stream,
        } => {
            let (effective_system, effective_user) = prompts.resolve_translation_prompt(
                active_prompt_id.as_deref(),
                system_prompt,
                user_prompt_template,
            );
            Arc::new(openai::OpenAiTranslator {
                id: cfg.id.clone(),
                name: cfg.name.clone(),
                base_url: base_url.clone(),
                api_key: api_key.clone(),
                model: model.clone(),
                system_prompt: effective_system.to_string(),
                user_prompt_template: effective_user.to_string(),
                temperature: *temperature,
                stream: *stream,
                http,
            })
        }
        TranslatorKind::Google { endpoint } => Arc::new(google::GoogleTranslator {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            endpoint: endpoint.clone(),
            http,
        }),
        TranslatorKind::DeepL {
            endpoint,
            api_key,
            is_deeplx,
        } => Arc::new(deepl::DeepLTranslator {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            endpoint: endpoint.clone(),
            api_key: api_key.clone(),
            is_deeplx: *is_deeplx,
            http,
        }),
        TranslatorKind::Mock {
            latency_ms,
            chunk_delay_ms,
            simulate_error,
        } => Arc::new(mock::MockTranslator {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            latency_ms: *latency_ms,
            chunk_delay_ms: *chunk_delay_ms,
            simulate_error: simulate_error.clone(),
        }),
    }
}
