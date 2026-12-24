use serde::{Deserialize, Serialize};

use crate::cache::CacheStats;
use crate::config::{
    AppConfig, ModelDownloadSource, NetworkConfig, PaddleOcrModelVariant, WebDavConfig,
};
use crate::ocr::PaddleOcrModelsSnapshot;
use crate::text::TextCleanOptions;
use crate::types::{AttemptId, DetectedCode, ImageData, Language, OcrMode, Rect, RequestId};

/// Which independent execution slot an operation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationSlot {
    Translation,
    Ocr,
}

/// Which cache management operation triggered a response or error event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheOpKind {
    QueryStats,
    Clear,
}

/// Which `WebDAV` synchronization operation triggered a response or error event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebDavOpKind {
    TestConnection,
    Upload,
    Download,
}

/// Origin of a translation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSource {
    ManualInput,
    SelectionCapture,
    OcrCapture,
    ClipboardImage,
}

/// Commands sent from the UI / App main thread to the background backend runtime.
#[derive(Debug, Clone)]
pub enum BackendCommand {
    /// Start a new concurrent translation across all enabled engines.
    /// Automatically cancels any prior in-flight manual/selection translation without
    /// interrupting an independent OCR window session.
    Translate {
        text: String,
        source: Language,
        target: Language,
        trigger: TriggerSource,
        clean_options: Option<TextCleanOptions>,
        client_seq: u64,
    },
    /// Retry a single provider card for an active operation without cancelling other cards.
    /// Cancels any previous attempt of the same provider and increments its `AttemptId`.
    RetryProvider {
        request_id: RequestId,
        provider_id: String,
        bypass_cache: bool,
        retry_seq: u64,
    },
    /// Cancel any currently active translation AND OCR operations.
    CancelCurrent,
    /// Cancel only the active translation slot (leaving OCR untouched).
    CancelTranslation,
    /// Cancel only the active OCR slot (leaving manual translation untouched).
    CancelOcr,
    /// Run OCR on a captured bitmap (optionally cropped to `crop`), then either
    /// transition the same operation into translation or emit silent-copy completion.
    /// Runs in an independent slot so it does not cancel an active Translator window request.
    RunOcr {
        image: ImageData,
        crop: Option<Rect>,
        mode: OcrMode,
        language_hint: Option<String>,
        engine_id: Option<String>,
        client_seq: u64,
        bypass_cache: bool,
    },
    /// Clear all persisted translation and OCR cache entries.
    ClearCache,
    /// Query current cache entry counts and database storage size.
    QueryCacheStats,
    /// Transactionally validate and hot-reload backend configuration (`tx_id = 0`).
    /// On failure, the existing configuration remains active and `ConfigUpdateFailed` is emitted.
    UpdateConfig(Box<AppConfig>),
    /// Transactionally validate and hot-reload backend configuration with a caller-assigned `tx_id`.
    UpdateConfigWithTx { tx_id: u64, config: Box<AppConfig> },
    /// Test connectivity and credentials against the configured `WebDAV` server.
    WebDavTestConnection {
        request_id: u64,
        webdav: Box<WebDavConfig>,
        network: NetworkConfig,
    },
    /// Upload the sanitized syncable configuration TOML to the configured `WebDAV` path.
    WebDavUpload {
        request_id: u64,
        config: Box<AppConfig>,
        is_auto: bool,
    },
    /// Download and validate the remote configuration TOML from the configured `WebDAV` path.
    WebDavDownload {
        request_id: u64,
        webdav: Box<WebDavConfig>,
        network: NetworkConfig,
        is_startup: bool,
    },
    /// Cancel any in-flight or queued `WebDAV` synchronization operations.
    CancelWebDav,
    /// Cancel only queued (not yet started) automatic `WebDAV` uploads.
    CancelPendingWebDavAutoUpload,
    /// Query current on-disk readiness of local PP-OCRv6 models and ONNX Runtime.
    QueryPaddleOcrModelStatus,
    /// Download ONNX Runtime (if missing) and PP-OCRv6 ONNX model files for `variant`.
    DownloadPaddleOcrModel {
        op_id: u64,
        variant: PaddleOcrModelVariant,
        source: ModelDownloadSource,
    },
    /// Cancel any in-flight PP-OCRv6 model download.
    CancelPaddleOcrDownload,
    /// Delete local PP-OCRv6 ONNX model files for `variant`.
    DeletePaddleOcrModel {
        op_id: u64,
        variant: PaddleOcrModelVariant,
    },
    /// Gracefully stop the background worker thread.
    Shutdown,
}

/// Lightweight metadata describing an active translation provider card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: String,
    pub name: String,
    pub supports_streaming: bool,
}

/// Events pushed from the background backend runtime back to the UI / App main thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BackendEvent {
    TranslationStarted {
        request_id: RequestId,
        #[serde(default)]
        client_seq: u64,
        slot: OperationSlot,
        raw_text: String,
        cleaned_text: String,
        source_lang: Language,
        target_lang: Language,
        trigger: TriggerSource,
        providers: Vec<ProviderDescriptor>,
    },
    ProviderStarted {
        request_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
    },
    ProviderDelta {
        request_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        delta: String,
    },
    ProviderCompleted {
        request_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        full_text: String,
        latency_ms: u64,
        #[serde(default)]
        from_cache: bool,
    },
    ProviderFailed {
        request_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_seq: Option<u64>,
    },
    TranslationFinished {
        request_id: RequestId,
    },
    OcrStarted {
        request_id: RequestId,
        #[serde(default)]
        client_seq: u64,
        #[serde(default)]
        engine_id: String,
        mode: OcrMode,
    },
    /// Emitted immediately as soon as local QR/barcode decoding finishes, without waiting for
    /// slower OCR engines (such as remote VLMs) to complete.
    OcrCodesDetected {
        request_id: RequestId,
        #[serde(default)]
        client_seq: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        codes: Vec<DetectedCode>,
    },
    OcrCompleted {
        request_id: RequestId,
        #[serde(default)]
        client_seq: u64,
        #[serde(default)]
        engine_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        codes: Vec<DetectedCode>,
        latency_ms: u64,
        mode: OcrMode,
        #[serde(default)]
        from_cache: bool,
    },
    OcrFailed {
        request_id: RequestId,
        #[serde(default)]
        client_seq: u64,
        #[serde(default)]
        engine_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        codes: Vec<DetectedCode>,
        #[serde(default)]
        mode: OcrMode,
        error: String,
    },
    ConfigUpdated {
        #[serde(default)]
        tx_id: u64,
    },
    ConfigUpdateFailed {
        #[serde(default)]
        tx_id: u64,
        error: String,
    },
    CacheStatsUpdated {
        stats: CacheStats,
        #[serde(default)]
        seq: u64,
    },
    CacheCleared {
        stats: CacheStats,
        #[serde(default)]
        seq: u64,
    },
    CacheError {
        op: CacheOpKind,
        #[serde(default)]
        seq: u64,
        error: String,
    },
    WebDavTestSucceeded {
        #[serde(default)]
        request_id: u64,
        message: String,
    },
    WebDavUploadSucceeded {
        #[serde(default)]
        request_id: u64,
        is_auto: bool,
        synced_hash: String,
        bytes: usize,
    },
    WebDavDownloadSucceeded {
        #[serde(default)]
        request_id: u64,
        is_startup: bool,
        remote_toml: String,
        synced_hash: String,
    },
    WebDavOpFailed {
        op: WebDavOpKind,
        #[serde(default)]
        request_id: u64,
        is_auto: bool,
        error: String,
    },
    PaddleOcrModelStatus {
        #[serde(default)]
        seq: u64,
        status: PaddleOcrModelsSnapshot,
    },
    PaddleOcrDownloadProgress {
        #[serde(default)]
        op_id: u64,
        variant: PaddleOcrModelVariant,
        stage: String,
        downloaded_bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
    },
    PaddleOcrDownloadCompleted {
        #[serde(default)]
        op_id: u64,
        variant: PaddleOcrModelVariant,
        #[serde(default)]
        seq: u64,
        status: PaddleOcrModelsSnapshot,
    },
    PaddleOcrDownloadCancelled {
        #[serde(default)]
        op_id: u64,
        variant: PaddleOcrModelVariant,
        #[serde(default)]
        seq: u64,
        status: PaddleOcrModelsSnapshot,
    },
    PaddleOcrDownloadFailed {
        #[serde(default)]
        op_id: u64,
        variant: PaddleOcrModelVariant,
        #[serde(default)]
        seq: u64,
        status: PaddleOcrModelsSnapshot,
        error: String,
    },
    PaddleOcrDeleteFailed {
        #[serde(default)]
        op_id: u64,
        variant: PaddleOcrModelVariant,
        #[serde(default)]
        seq: u64,
        status: PaddleOcrModelsSnapshot,
        error: String,
    },
}
