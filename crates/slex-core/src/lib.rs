pub mod cache;
pub mod config;
pub mod error;
pub mod http;
pub mod mock;
pub mod ocr;
pub mod protocol;
pub mod runtime;
pub mod scheduler;
pub mod text;
pub mod translator;
pub mod types;
pub mod webdav;

#[cfg(test)]
mod perf_bench;

pub use cache::{CacheStats, CacheStore, default_cache_path_for_config};
pub use config::{
    AppConfig, CacheConfig, ConfigStore, LogLevel, ModelDownloadSource, OcrOutputView,
    OcrPromptPreset, PaddleOcrModelVariant, PromptConfig, ProxyMode, SavedWindowPlacement,
    ThemePreference, TranslationPromptPreset, UiConfig, WebDavConfig,
    default_models_dir_for_config,
};
pub use error::{CoreError, CoreResult};
pub use mock::{AppSnapshot, MockScenario, ProviderCardSnapshot, ProviderCardStatus};
pub use ocr::{OcrEngine, PaddleOcrModelsSnapshot, PaddleOcrVariantStatus};
pub use ocr::barcode::{detect_codes, detect_codes_cancellable};
pub use protocol::{
    BackendCommand, BackendEvent, CacheOpKind, OperationSlot, ProviderDescriptor, TriggerSource,
    WebDavOpKind,
};
pub use runtime::BackendHandle;
pub use text::{TextCleanOptions, clean_text, remove_line_breaks, remove_redundant_spaces};
pub use translator::{TranslateRequest, Translator};
pub use types::{
    AttemptId, BarcodeFormat, DetectedCode, ImageData, Language, OcrBlock, OcrMode, OcrResult,
    Rect, RequestId, WifiPayload, validate_http_url,
};
