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

pub use config::{
    AppConfig, ConfigStore, LogLevel, OcrOutputView, ProxyMode, SavedWindowPlacement,
    ThemePreference, UiConfig,
};
pub use error::{CoreError, CoreResult};
pub use mock::{AppSnapshot, MockScenario, ProviderCardSnapshot, ProviderCardStatus};
pub use ocr::OcrEngine;
pub use protocol::{
    BackendCommand, BackendEvent, OperationSlot, ProviderDescriptor, TriggerSource,
};
pub use runtime::BackendHandle;
pub use text::{TextCleanOptions, clean_text};
pub use translator::{TranslateRequest, Translator};
pub use types::{AttemptId, ImageData, Language, OcrBlock, OcrMode, OcrResult, Rect, RequestId};
