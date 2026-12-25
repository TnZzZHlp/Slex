use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::cache::{
    CacheStats, CacheStore, CachedOcrEntry, ocr_cache_key, ocr_config_fingerprint,
    translation_cache_key, translator_config_fingerprint,
};
use crate::config::{
    AppConfig, ModelDownloadSource, NetworkConfig, PaddleOcrModelVariant, WebDavConfig,
};
use crate::error::CoreResult;
use crate::http::{build_http_client, build_http_client_no_redirect};
use crate::ocr::paddle_models::{
    PaddleOcrModelsSnapshot, delete_variant_models, download_variant_and_runtime,
    inspect_models_snapshot,
};
use crate::ocr::{
    BuiltOcrEngine, OcrEngine, PaddleOcrModelRegistry, build_ocr_engine, detect_codes_cancellable,
};
use crate::protocol::{BackendEvent, CacheOpKind, OperationSlot, TriggerSource, WebDavOpKind};
use crate::text::{TextCleanOptions, clean_text};
use crate::translator::{StreamSink, TranslateRequest, Translator, build_translator};
use crate::types::{AttemptId, DetectedCode, ImageData, Language, OcrMode, Rect, RequestId};
use crate::webdav;

/// Maximum queued streaming `ProviderDelta` events before shedding load.
///
/// Lifecycle and terminal events (`TranslationStarted`, `ProviderCompleted`, `ProviderFailed`,
/// `TranslationFinished`, `OcrCompleted`, `OcrFailed`, `ConfigUpdated`, `ConfigUpdateFailed`)
/// are NEVER dropped.
pub const MAX_QUEUED_DELTAS: usize = 1024;

/// Optional UI wakeup hook invoked whenever a `BackendEvent` is committed to the event queue.
/// Implementations MUST be non-blocking and thread-safe (e.g. posting a wake event to Rune's loop).
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

struct EventQueueInner {
    queue: VecDeque<BackendEvent>,
    queued_deltas: usize,
    closed: bool,
}

/// Strictly FIFO event queue that caps streaming `ProviderDelta` memory while guaranteeing
/// lifecycle and terminal events are never silently dropped.
pub(crate) struct EventQueue {
    inner: Mutex<EventQueueInner>,
    notify: Notify,
}

impl EventQueue {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(EventQueueInner {
                queue: VecDeque::new(),
                queued_deltas: 0,
                closed: false,
            }),
            notify: Notify::new(),
        })
    }

    /// Pushes an event; returns `true` if enqueued, `false` if shed (only possible for `ProviderDelta`).
    pub fn push(&self, event: BackendEvent) -> bool {
        let is_delta = matches!(event, BackendEvent::ProviderDelta { .. });
        let mut guard = self.inner.lock().expect("event queue mutex poisoned");
        if guard.closed {
            return false;
        }
        if is_delta {
            if guard.queued_deltas >= MAX_QUEUED_DELTAS {
                return false;
            }
            guard.queued_deltas += 1;
        }
        guard.queue.push_back(event);
        drop(guard);
        self.notify.notify_one();
        true
    }

    pub fn close(&self) {
        let mut guard = self.inner.lock().expect("event queue mutex poisoned");
        guard.closed = true;
        drop(guard);
        self.notify.notify_waiters();
    }

    pub fn try_pop(&self) -> Option<BackendEvent> {
        let mut guard = self.inner.lock().expect("event queue mutex poisoned");
        let ev = guard.queue.pop_front()?;
        if matches!(ev, BackendEvent::ProviderDelta { .. }) {
            guard.queued_deltas = guard.queued_deltas.saturating_sub(1);
        }
        drop(guard);
        Some(ev)
    }

    pub fn drain(&self) -> Vec<BackendEvent> {
        let mut guard = self.inner.lock().expect("event queue mutex poisoned");
        let items: Vec<_> = guard.queue.drain(..).collect();
        guard.queued_deltas = 0;
        items
    }

    pub async fn pop_async(&self) -> Option<BackendEvent> {
        loop {
            let notified = self.notify.notified();
            {
                let mut guard = self.inner.lock().expect("event queue mutex poisoned");
                if let Some(ev) = guard.queue.pop_front() {
                    if matches!(ev, BackendEvent::ProviderDelta { .. }) {
                        guard.queued_deltas = guard.queued_deltas.saturating_sub(1);
                    }
                    return Some(ev);
                }
                if guard.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

/// Persistent cache lifecycle state inside `Scheduler`.
pub enum CacheBackend {
    /// No persistent cache path was configured (e.g. demo mode, tests, or corrupt config fallback).
    Unconfigured,
    /// Persistent SQLite cache is open and operational.
    Ready(Arc<CacheStore>),
    /// A persistent cache path was configured, but opening/validating it failed.
    InitFailed(String),
}

#[derive(Debug)]
pub(crate) struct PendingOcrCacheWrite {
    key: String,
    engine_id: String,
    detected_language: Option<String>,
}

#[derive(Debug)]
pub(crate) struct PendingTranslationCacheWrite {
    key: String,
    source_lang: String,
    target_lang: String,
}

/// Bounded wait for ordered cache read lookup before gracefully bypassing cache.
const CACHE_READ_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Debug)]
enum CacheWorkerOp {
    GetTranslation {
        key: String,
        ttl_hours: u64,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    PutTranslation {
        key: String,
        provider_id: String,
        source_lang: String,
        target_lang: String,
        translated_text: String,
        ttl_hours: u64,
        max_entries: u32,
    },
    TouchTranslation {
        key: String,
    },
    GetOcr {
        key: String,
        ttl_hours: u64,
        reply: oneshot::Sender<CoreResult<Option<CachedOcrEntry>>>,
    },
    PutOcr {
        key: String,
        engine_id: String,
        recognized_text: String,
        detected_language: Option<String>,
        ttl_hours: u64,
        max_entries: u32,
    },
    TouchOcr {
        key: String,
    },
    QueryStats {
        seq: u64,
        ttl_hours: u64,
    },
    Clear {
        seq: u64,
    },
}

/// Internal events emitted by background worker tasks and validated serially by the Scheduler Actor.
/// Background tasks NEVER emit `BackendEvent` or mutate persistent cache directly, eliminating
/// check-then-commit races.
#[derive(Debug)]
pub(crate) enum InternalEvent {
    OcrCodesDetected {
        operation_id: RequestId,
        codes: Vec<DetectedCode>,
    },
    OcrCompleted {
        operation_id: RequestId,
        text: String,
        codes: Vec<DetectedCode>,
        latency_ms: u64,
        from_cache: bool,
        cache_generation: u64,
        cache_touch_key: Option<String>,
        pending_cache_write: Option<PendingOcrCacheWrite>,
    },
    OcrFailed {
        operation_id: RequestId,
        codes: Vec<DetectedCode>,
        error: String,
    },
    ProviderStarted {
        operation_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
    },
    ProviderDelta {
        operation_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        delta: String,
    },
    ProviderCompleted {
        operation_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        full_text: String,
        latency_ms: u64,
        from_cache: bool,
        cache_generation: u64,
        cache_touch_key: Option<String>,
        pending_cache_write: Option<PendingTranslationCacheWrite>,
    },
    ProviderFailed {
        operation_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        error: String,
    },
    CacheStatsUpdated {
        seq: u64,
        stats: CacheStats,
    },
    CacheCleared {
        seq: u64,
        stats: CacheStats,
    },
    CacheError {
        op: CacheOpKind,
        seq: u64,
        error: String,
    },
    WebDavTestSucceeded {
        request_id: u64,
        message: String,
    },
    WebDavUploadSucceeded {
        request_id: u64,
        is_auto: bool,
        synced_hash: String,
        bytes: usize,
    },
    WebDavDownloadSucceeded {
        request_id: u64,
        is_startup: bool,
        remote_toml: String,
        synced_hash: String,
    },
    WebDavOpFailed {
        op: WebDavOpKind,
        request_id: u64,
        is_auto: bool,
        error: String,
    },
    WebDavOpCancelled {
        request_id: u64,
    },
    PaddleOcrModelStatus {
        status: PaddleOcrModelsSnapshot,
    },
    PaddleOcrDownloadProgress {
        op_id: u64,
        variant: PaddleOcrModelVariant,
        stage: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    PaddleOcrDownloadCompleted {
        op_id: u64,
        variant: PaddleOcrModelVariant,
        status: PaddleOcrModelsSnapshot,
    },
    PaddleOcrDownloadCancelled {
        op_id: u64,
        variant: PaddleOcrModelVariant,
        status: PaddleOcrModelsSnapshot,
    },
    PaddleOcrDownloadFailed {
        op_id: u64,
        variant: PaddleOcrModelVariant,
        status: PaddleOcrModelsSnapshot,
        error: String,
    },
    PaddleOcrDeleteFailed {
        op_id: u64,
        variant: PaddleOcrModelVariant,
        status: PaddleOcrModelsSnapshot,
        error: String,
    },
}

struct ActiveWebDavOp {
    request_id: u64,
    is_mutating: bool,
    suppressed: bool,
    cancel: CancellationToken,
    retry_cancel: CancellationToken,
}

enum PendingWebDavOp {
    Test {
        request_id: u64,
        webdav: WebDavConfig,
        network: NetworkConfig,
    },
    Upload {
        request_id: u64,
        config: Box<AppConfig>,
        is_auto: bool,
    },
    Download {
        request_id: u64,
        webdav: WebDavConfig,
        network: NetworkConfig,
        is_startup: bool,
    },
}

#[derive(Clone)]
struct BuiltTranslator {
    translator: Arc<dyn Translator>,
    fingerprint: Option<String>,
}

#[derive(Clone)]
struct ScheduledOcrEngine {
    built: BuiltOcrEngine,
    fingerprint: String,
}

#[derive(Clone)]
struct TranslationCacheContext {
    worker_tx: mpsc::UnboundedSender<CacheWorkerOp>,
    fingerprint: String,
    ttl_hours: u64,
    generation: u64,
    bypass_cache: bool,
}

struct ProviderRun {
    translator: Arc<dyn Translator>,
    attempt_id: AttemptId,
    cancel: CancellationToken,
    finished: bool,
}

struct ActiveTranslation {
    request: TranslateRequest,
    providers: HashMap<String, ProviderRun>,
}

enum OperationPhase {
    Recognizing {
        mode: OcrMode,
        engine_id: String,
        engine_fingerprint: String,
        effective_lang_hint: Option<String>,
        had_lang_override: bool,
        cache_generation: u64,
    },
    Translating(ActiveTranslation),
    Failed,
}

struct ActiveOperation {
    id: RequestId,
    client_seq: u64,
    cancel: CancellationToken,
    phase: OperationPhase,
}

type LastBarcodeScanCache = Arc<Mutex<Option<([u8; 32], Vec<DetectedCode>)>>>;

/// Single-commit-point Scheduler Actor managing operation lifecycles, provider attempts,
/// OCR-to-translation chaining, and transactional configuration hot-reload.
pub struct Scheduler {
    config: AppConfig,
    translators: Vec<BuiltTranslator>,
    system_ocr: Option<Arc<dyn OcrEngine>>,
    ocr_engines: Vec<ScheduledOcrEngine>,
    cache: CacheBackend,
    cache_writer_tx: Option<mpsc::UnboundedSender<CacheWorkerOp>>,
    cache_generation: u64,
    cache_op_seq: u64,
    webdav_in_flight: Option<ActiveWebDavOp>,
    pending_webdav_manual: Option<PendingWebDavOp>,
    pending_webdav_auto_upload: Option<(u64, Box<AppConfig>)>,

    models_dir: Option<PathBuf>,
    paddle_registry: Arc<PaddleOcrModelRegistry>,
    paddle_fs_lock: Arc<tokio::sync::Mutex<()>>,
    paddle_status_seq: u64,
    active_paddle_download: Option<(u64, CancellationToken)>,

    next_id: u64,
    active_translation: Option<ActiveOperation>,
    active_ocr_op: Option<ActiveOperation>,
    barcode_semaphore: Arc<Semaphore>,
    last_barcode_scan: LastBarcodeScanCache,

    internal_tx: mpsc::Sender<InternalEvent>,
    event_queue: Arc<EventQueue>,
    wake: Option<WakeCallback>,
}

impl Scheduler {
    pub(crate) fn new(
        config: AppConfig,
        system_ocr: Option<Arc<dyn OcrEngine>>,
        cache: CacheBackend,
        models_dir: Option<PathBuf>,
        internal_tx: mpsc::Sender<InternalEvent>,
        event_queue: Arc<EventQueue>,
        wake: Option<WakeCallback>,
    ) -> CoreResult<Self> {
        let paddle_registry = Arc::new(PaddleOcrModelRegistry::new());
        let (translators, ocr_engines) = build_runtime_engines(
            &config,
            system_ocr.as_ref(),
            models_dir.as_deref(),
            &paddle_registry,
        )?;
        let cache_writer_tx = match &cache {
            CacheBackend::Ready(store) => Some(spawn_cache_write_worker(
                Arc::clone(store),
                internal_tx.clone(),
            )),
            CacheBackend::Unconfigured | CacheBackend::InitFailed(_) => None,
        };
        Ok(Self {
            config,
            translators,
            system_ocr,
            ocr_engines,
            cache,
            cache_writer_tx,
            cache_generation: 1,
            cache_op_seq: 0,
            webdav_in_flight: None,
            pending_webdav_manual: None,
            pending_webdav_auto_upload: None,
            models_dir,
            paddle_registry,
            paddle_fs_lock: Arc::new(tokio::sync::Mutex::new(())),
            paddle_status_seq: 0,
            active_paddle_download: None,
            next_id: 1,
            active_translation: None,
            active_ocr_op: None,
            barcode_semaphore: Arc::new(Semaphore::new(2)),
            last_barcode_scan: Arc::new(Mutex::new(None)),
            internal_tx,
            event_queue,
            wake,
        })
    }

    const fn next_cache_op_seq(&mut self) -> u64 {
        self.cache_op_seq = self.cache_op_seq.saturating_add(1);
        self.cache_op_seq
    }

    /// Cancels queued `WebDAV` operations, read-only in-flight ops, and any follow-up
    /// `MKCOL` / retry `PUT` on mutating ops (called on target change or disable).
    ///
    /// An already-dispatched `PUT` is allowed to finish its single HTTP round-trip before the slot
    /// is released so a subsequent `PUT` can never overlap on the wire.
    pub fn cancel_webdav(&mut self) {
        self.pending_webdav_manual = None;
        self.pending_webdav_auto_upload = None;
        if let Some(active) = self.webdav_in_flight.as_mut() {
            active.suppressed = true;
            active.retry_cancel.cancel();
            if !active.is_mutating {
                active.cancel.cancel();
            }
        }
    }

    /// Clears any queued (not yet started) automatic `WebDAV` upload without disturbing manual ops.
    pub fn cancel_pending_webdav_auto_upload(&mut self) {
        self.pending_webdav_auto_upload = None;
    }

    /// Cancels all `WebDAV` operations immediately, including mutating `PUT`s (called on shutdown).
    pub fn cancel_webdav_for_shutdown(&mut self) {
        self.pending_webdav_manual = None;
        self.pending_webdav_auto_upload = None;
        if let Some(active) = self.webdav_in_flight.take() {
            active.retry_cancel.cancel();
            active.cancel.cancel();
        }
    }

    /// Tests connectivity against the configured `WebDAV` server in a background task.
    pub fn start_webdav_test(
        &mut self,
        request_id: u64,
        webdav_cfg: WebDavConfig,
        network: NetworkConfig,
    ) {
        self.enqueue_webdav_op(PendingWebDavOp::Test {
            request_id,
            webdav: webdav_cfg,
            network,
        });
    }

    /// Uploads the syncable `AppConfig` TOML to the configured `WebDAV` server.
    pub fn start_webdav_upload(&mut self, request_id: u64, app_cfg: AppConfig, is_auto: bool) {
        if is_auto {
            if self.webdav_in_flight.is_some() || self.pending_webdav_manual.is_some() {
                // Coalesce to the latest auto-upload without preempting manual ops or startup pull.
                self.pending_webdav_auto_upload = Some((request_id, Box::new(app_cfg)));
                return;
            }
            self.spawn_webdav_op(PendingWebDavOp::Upload {
                request_id,
                config: Box::new(app_cfg),
                is_auto: true,
            });
            return;
        }
        self.enqueue_webdav_op(PendingWebDavOp::Upload {
            request_id,
            config: Box::new(app_cfg),
            is_auto: false,
        });
    }

    /// Downloads and validates the remote `AppConfig` TOML from the configured `WebDAV` server.
    pub fn start_webdav_download(
        &mut self,
        request_id: u64,
        webdav_cfg: WebDavConfig,
        network: NetworkConfig,
        is_startup: bool,
    ) {
        self.enqueue_webdav_op(PendingWebDavOp::Download {
            request_id,
            webdav: webdav_cfg,
            network,
            is_startup,
        });
    }

    fn enqueue_webdav_op(&mut self, op: PendingWebDavOp) {
        if matches!(op, PendingWebDavOp::Upload { is_auto: false, .. }) {
            // A newer manual upload supersedes any older queued auto-upload (P2-7).
            self.pending_webdav_auto_upload = None;
        }
        if let Some(active) = &self.webdav_in_flight {
            if !active.is_mutating {
                // Safe to cancel read-only ops (test/download) when superseded by a newer request.
                active.cancel.cancel();
            }
            // Never overlap a new op with an in-flight PUT; run strictly after it finishes.
            self.pending_webdav_manual = Some(op);
            return;
        }
        self.spawn_webdav_op(op);
    }

    fn drain_next_webdav_op(&mut self) {
        if self.webdav_in_flight.is_some() {
            return;
        }
        if let Some(manual) = self.pending_webdav_manual.take() {
            self.spawn_webdav_op(manual);
        } else if let Some((request_id, config)) = self.pending_webdav_auto_upload.take() {
            self.spawn_webdav_op(PendingWebDavOp::Upload {
                request_id,
                config,
                is_auto: true,
            });
        }
    }

    fn spawn_webdav_op(&mut self, op: PendingWebDavOp) {
        let cancel = CancellationToken::new();
        let retry_cancel = CancellationToken::new();
        let internal_tx = self.internal_tx.clone();
        match op {
            PendingWebDavOp::Test {
                request_id,
                webdav,
                network,
            } => {
                self.webdav_in_flight = Some(ActiveWebDavOp {
                    request_id,
                    is_mutating: false,
                    suppressed: false,
                    cancel: cancel.clone(),
                    retry_cancel,
                });
                tokio::spawn(async move {
                    let ev = match webdav::test_connection(&webdav, &network, &cancel).await {
                        Ok(message) => InternalEvent::WebDavTestSucceeded {
                            request_id,
                            message,
                        },
                        Err(err) if err.is_cancelled() => {
                            InternalEvent::WebDavOpCancelled { request_id }
                        }
                        Err(err) => InternalEvent::WebDavOpFailed {
                            op: WebDavOpKind::TestConnection,
                            request_id,
                            is_auto: false,
                            error: err.to_string(),
                        },
                    };
                    let _ = internal_tx.send(ev).await;
                });
            }
            PendingWebDavOp::Upload {
                request_id,
                config,
                is_auto,
            } => {
                self.webdav_in_flight = Some(ActiveWebDavOp {
                    request_id,
                    is_mutating: true,
                    suppressed: false,
                    cancel: cancel.clone(),
                    retry_cancel: retry_cancel.clone(),
                });
                tokio::spawn(async move {
                    let ev = match webdav::upload_config_with_retry_cancel(
                        &config,
                        &cancel,
                        &retry_cancel,
                    )
                    .await
                    {
                        Ok(res) => InternalEvent::WebDavUploadSucceeded {
                            request_id,
                            is_auto,
                            synced_hash: res.synced_hash,
                            bytes: res.bytes,
                        },
                        Err(err) if err.is_cancelled() => {
                            InternalEvent::WebDavOpCancelled { request_id }
                        }
                        Err(err) => InternalEvent::WebDavOpFailed {
                            op: WebDavOpKind::Upload,
                            request_id,
                            is_auto,
                            error: err.to_string(),
                        },
                    };
                    let _ = internal_tx.send(ev).await;
                });
            }
            PendingWebDavOp::Download {
                request_id,
                webdav,
                network,
                is_startup,
            } => {
                self.webdav_in_flight = Some(ActiveWebDavOp {
                    request_id,
                    is_mutating: false,
                    suppressed: false,
                    cancel: cancel.clone(),
                    retry_cancel,
                });
                tokio::spawn(async move {
                    let ev = match webdav::download_config(&webdav, &network, &cancel).await {
                        Ok(res) => InternalEvent::WebDavDownloadSucceeded {
                            request_id,
                            is_startup,
                            remote_toml: res.remote_toml,
                            synced_hash: res.synced_hash,
                        },
                        Err(err) if err.is_cancelled() => {
                            InternalEvent::WebDavOpCancelled { request_id }
                        }
                        Err(err) => InternalEvent::WebDavOpFailed {
                            op: WebDavOpKind::Download,
                            request_id,
                            is_auto: is_startup,
                            error: err.to_string(),
                        },
                    };
                    let _ = internal_tx.send(ev).await;
                });
            }
        }
    }

    const fn bump_cache_generation(&mut self) {
        self.cache_generation = self.cache_generation.saturating_add(1);
    }

    /// Queries current persistent cache entry counts and disk usage via the ordered cache worker.
    pub fn query_cache_stats(&mut self) {
        let seq = self.next_cache_op_seq();
        match &self.cache {
            CacheBackend::Unconfigured => {
                self.commit(BackendEvent::CacheStatsUpdated {
                    stats: CacheStats::default(),
                    seq,
                });
            }
            CacheBackend::InitFailed(err) => {
                self.commit(BackendEvent::CacheError {
                    op: CacheOpKind::QueryStats,
                    seq,
                    error: format!("缓存数据库不可用：{err}"),
                });
            }
            CacheBackend::Ready(_) => {
                if let Some(tx) = &self.cache_writer_tx
                    && tx
                        .send(CacheWorkerOp::QueryStats {
                            seq,
                            ttl_hours: self.config.cache.ttl_hours,
                        })
                        .is_ok()
                {
                    return;
                }
                self.commit(BackendEvent::CacheError {
                    op: CacheOpKind::QueryStats,
                    seq,
                    error: "缓存后台写入通道已关闭".into(),
                });
            }
        }
    }

    /// Clears all persisted translation and OCR cache entries via the ordered cache worker
    /// and advances `cache_generation` so no in-flight operation from before this barrier can
    /// re-populate cleared data.
    pub fn clear_cache(&mut self) {
        self.bump_cache_generation();
        let seq = self.next_cache_op_seq();
        match &self.cache {
            CacheBackend::Unconfigured => {
                self.commit(BackendEvent::CacheCleared {
                    stats: CacheStats::default(),
                    seq,
                });
            }
            CacheBackend::InitFailed(err) => {
                self.commit(BackendEvent::CacheError {
                    op: CacheOpKind::Clear,
                    seq,
                    error: format!("缓存数据库不可用，无法确认已清空：{err}"),
                });
            }
            CacheBackend::Ready(_) => {
                if let Some(tx) = &self.cache_writer_tx
                    && tx.send(CacheWorkerOp::Clear { seq }).is_ok()
                {
                    return;
                }
                self.commit(BackendEvent::CacheError {
                    op: CacheOpKind::Clear,
                    seq,
                    error: "缓存后台写入通道已关闭".into(),
                });
            }
        }
    }

    /// Transactionally validates and builds new engines before replacing active configuration.
    /// On error, existing config and engines remain untouched and `ConfigUpdateFailed` is emitted.
    pub fn update_config(&mut self, tx_id: u64, new_config: AppConfig) {
        match build_runtime_engines(
            &new_config,
            self.system_ocr.as_ref(),
            self.models_dir.as_deref(),
            &self.paddle_registry,
        ) {
            Ok((translators, ocr_engines)) => {
                if self.config.cache.enabled != new_config.cache.enabled {
                    // Advance generation on ANY enable/disable transition so operations started
                    // under the old privacy setting can never cross the boundary.
                    self.bump_cache_generation();
                }
                let invalidated_ocr = self.active_ocr_op.as_ref().and_then(|op| {
                    let OperationPhase::Recognizing {
                        mode,
                        engine_id,
                        engine_fingerprint,
                        effective_lang_hint,
                        had_lang_override,
                        ..
                    } = &op.phase
                    else {
                        return None;
                    };
                    let invalidated = ocr_engines
                        .iter()
                        .find(|e| e.built.id == *engine_id)
                        .is_none_or(|updated| {
                            updated.fingerprint != *engine_fingerprint
                                || (!*had_lang_override
                                    && updated.built.default_language_hint != *effective_lang_hint)
                        });
                    invalidated.then(|| (op.id, op.client_seq, engine_id.clone(), *mode))
                });
                self.config = new_config;
                self.translators = translators;
                self.ocr_engines = ocr_engines;
                if let Some((request_id, client_seq, engine_id, mode)) = invalidated_ocr {
                    self.cancel_ocr();
                    self.commit(BackendEvent::OcrFailed {
                        request_id,
                        client_seq,
                        engine_id,
                        codes: Vec::new(),
                        mode,
                        error: "OCR 引擎配置已变更，当前识别已取消".into(),
                    });
                }
                self.commit(BackendEvent::ConfigUpdated { tx_id });
            }
            Err(err) => {
                warn!(error = %err, "transactional config update rejected");
                self.commit(BackendEvent::ConfigUpdateFailed {
                    tx_id,
                    error: err.to_string(),
                });
            }
        }
    }

    const fn alloc_request_id(&mut self) -> RequestId {
        let id = RequestId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn commit(&self, event: BackendEvent) {
        if self.event_queue.push(event)
            && let Some(wake) = &self.wake
        {
            wake();
        }
    }

    const fn alloc_paddle_status_seq(&mut self) -> u64 {
        self.paddle_status_seq = self.paddle_status_seq.saturating_add(1);
        self.paddle_status_seq
    }

    pub fn query_paddle_ocr_model_status(&mut self) {
        let Some(models_dir) = self.models_dir.clone() else {
            let seq = self.alloc_paddle_status_seq();
            self.commit(BackendEvent::PaddleOcrModelStatus {
                seq,
                status: PaddleOcrModelsSnapshot::default(),
            });
            return;
        };
        let fs_lock = Arc::clone(&self.paddle_fs_lock);
        let internal_tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let _guard = fs_lock.lock().await;
            let status = tokio::task::spawn_blocking(move || inspect_models_snapshot(&models_dir))
                .await
                .unwrap_or_default();
            let _ = internal_tx
                .send(InternalEvent::PaddleOcrModelStatus { status })
                .await;
        });
    }

    pub fn start_paddle_ocr_download(
        &mut self,
        op_id: u64,
        variant: PaddleOcrModelVariant,
        source: ModelDownloadSource,
    ) {
        if let Some((_, prev_cancel)) = self.active_paddle_download.take() {
            prev_cancel.cancel();
        }
        let Some(models_dir) = self.models_dir.clone() else {
            let seq = self.alloc_paddle_status_seq();
            self.commit(BackendEvent::PaddleOcrDownloadFailed {
                op_id,
                variant,
                seq,
                status: PaddleOcrModelsSnapshot::default(),
                error: "未配置安全的本地模型目录（可能配置文件加载失败），已禁止下载模型".into(),
            });
            return;
        };

        let http = match build_http_client(&self.config.network) {
            Ok(client) => client,
            Err(err) => {
                let seq = self.alloc_paddle_status_seq();
                self.commit(BackendEvent::PaddleOcrDownloadFailed {
                    op_id,
                    variant,
                    seq,
                    status: PaddleOcrModelsSnapshot::default(),
                    error: format!("初始化网络客户端失败: {err}"),
                });
                return;
            }
        };

        let cancel = CancellationToken::new();
        self.active_paddle_download = Some((op_id, cancel.clone()));

        let fs_lock = Arc::clone(&self.paddle_fs_lock);
        let registry = Arc::clone(&self.paddle_registry);
        let internal_tx = self.internal_tx.clone();
        tokio::spawn(async move {
            // Serialize all filesystem mutations (download / delete) so cancelled tasks finish
            // cleanup before the next task touches disk.
            let _fs_guard = fs_lock.lock().await;
            let progress_tx = internal_tx.clone();
            let res = download_variant_and_runtime(
                &http,
                &models_dir,
                variant,
                source,
                &cancel,
                move |upd| {
                    let _ = progress_tx.try_send(InternalEvent::PaddleOcrDownloadProgress {
                        op_id,
                        variant,
                        stage: upd.stage,
                        downloaded_bytes: upd.downloaded_bytes,
                        total_bytes: upd.total_bytes,
                    });
                },
            )
            .await;

            match res {
                Ok(status) => {
                    registry.invalidate(variant).await;
                    let _ = internal_tx
                        .send(InternalEvent::PaddleOcrDownloadCompleted {
                            op_id,
                            variant,
                            status,
                        })
                        .await;
                }
                Err(err) if err.is_cancelled() => {
                    let status =
                        tokio::task::spawn_blocking(move || inspect_models_snapshot(&models_dir))
                            .await
                            .unwrap_or_default();
                    let _ = internal_tx
                        .send(InternalEvent::PaddleOcrDownloadCancelled {
                            op_id,
                            variant,
                            status,
                        })
                        .await;
                }
                Err(err) => {
                    let status =
                        tokio::task::spawn_blocking(move || inspect_models_snapshot(&models_dir))
                            .await
                            .unwrap_or_default();
                    let _ = internal_tx
                        .send(InternalEvent::PaddleOcrDownloadFailed {
                            op_id,
                            variant,
                            status,
                            error: err.to_string(),
                        })
                        .await;
                }
            }
        });
    }

    pub fn cancel_paddle_ocr_download(&mut self) {
        if let Some((_, cancel)) = &self.active_paddle_download {
            cancel.cancel();
        }
    }

    pub fn delete_paddle_ocr_model(&mut self, op_id: u64, variant: PaddleOcrModelVariant) {
        self.cancel_paddle_ocr_download();
        let Some(models_dir) = self.models_dir.clone() else {
            let seq = self.alloc_paddle_status_seq();
            self.commit(BackendEvent::PaddleOcrDeleteFailed {
                op_id,
                variant,
                seq,
                status: PaddleOcrModelsSnapshot::default(),
                error: "未配置安全的本地模型目录，已禁止删除模型".into(),
            });
            return;
        };
        let fs_lock = Arc::clone(&self.paddle_fs_lock);
        let registry = Arc::clone(&self.paddle_registry);
        let internal_tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let _fs_guard = fs_lock.lock().await;
            let (del_res, status) = registry
                .with_variant_exclusive(variant, || async move {
                    tokio::task::spawn_blocking(move || {
                        let res = delete_variant_models(&models_dir, variant);
                        let snap = inspect_models_snapshot(&models_dir);
                        (res, snap)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (
                            Err(crate::error::CoreError::Ocr(format!(
                                "删除模型任务异常: {e}"
                            ))),
                            PaddleOcrModelsSnapshot::default(),
                        )
                    })
                })
                .await;

            match del_res {
                Ok(()) => {
                    let _ = internal_tx
                        .send(InternalEvent::PaddleOcrModelStatus { status })
                        .await;
                }
                Err(err) => {
                    warn!(error = %err, "failed to delete PP-OCRv6 model files");
                    let _ = internal_tx
                        .send(InternalEvent::PaddleOcrDeleteFailed {
                            op_id,
                            variant,
                            status,
                            error: err.to_string(),
                        })
                        .await;
                }
            }
        });
    }

    /// Cancels any active operation (both OCR and translation) and invalidates its generation.
    pub fn cancel_current(&mut self) {
        self.cancel_translation();
        self.cancel_ocr();
    }

    /// Cancels only the active translation slot (leaving OCR running independently).
    pub fn cancel_translation(&mut self) {
        if let Some(op) = self.active_translation.take() {
            op.cancel.cancel();
        }
    }

    /// Cancels only the active OCR slot (leaving manual translation running independently).
    pub fn cancel_ocr(&mut self) {
        if let Some(op) = self.active_ocr_op.take() {
            op.cancel.cancel();
        }
    }

    fn operation_by_id(&self, id: RequestId) -> Option<&ActiveOperation> {
        if let Some(op) = self.active_translation.as_ref()
            && op.id == id
        {
            return Some(op);
        }
        if let Some(op) = self.active_ocr_op.as_ref()
            && op.id == id
        {
            return Some(op);
        }
        None
    }

    fn operation_by_id_mut(&mut self, id: RequestId) -> Option<&mut ActiveOperation> {
        if let Some(op) = self.active_translation.as_mut()
            && op.id == id
        {
            return Some(op);
        }
        if let Some(op) = self.active_ocr_op.as_mut()
            && op.id == id
        {
            return Some(op);
        }
        None
    }

    /// Starts a new foreground translation operation, cancelling only a prior translation.
    pub fn start_translation(
        &mut self,
        raw_text: String,
        requested_source: &Language,
        requested_target: &Language,
        trigger: TriggerSource,
        clean_override: Option<&TextCleanOptions>,
        client_seq: u64,
    ) -> RequestId {
        self.cancel_translation();
        let op_id = self.alloc_request_id();
        let cancel = CancellationToken::new();
        let op_cache_generation = if self.config.cache.enabled {
            self.cache_generation
        } else {
            0
        };
        self.begin_translation_for_operation(
            op_id,
            client_seq,
            cancel,
            raw_text,
            requested_source,
            requested_target,
            trigger,
            clean_override,
            OperationSlot::Translation,
            op_cache_generation,
        );
        op_id
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_translation_for_operation(
        &mut self,
        op_id: RequestId,
        client_seq: u64,
        op_cancel: CancellationToken,
        raw_text: String,
        requested_source: &Language,
        requested_target: &Language,
        trigger: TriggerSource,
        clean_override: Option<&TextCleanOptions>,
        slot: OperationSlot,
        op_cache_generation: u64,
    ) {
        let clean_opts = clean_override.unwrap_or(&self.config.text_clean);
        let cleaned_text = clean_text(&raw_text, clean_opts);

        let (source_lang, target_lang) = Language::resolve_pair(
            requested_source,
            requested_target,
            &self.config.language.primary_target,
            &self.config.language.secondary_target,
            &cleaned_text,
        );

        let providers_snapshot = self.translators.clone();
        let descriptors: Vec<_> = providers_snapshot
            .iter()
            .map(|t| t.translator.descriptor())
            .collect();

        self.commit(BackendEvent::TranslationStarted {
            request_id: op_id,
            client_seq,
            slot,
            raw_text,
            cleaned_text: cleaned_text.clone(),
            source_lang: source_lang.clone(),
            target_lang: target_lang.clone(),
            trigger,
            providers: descriptors,
        });

        let translate_req = TranslateRequest {
            text: cleaned_text.clone(),
            source_lang,
            target_lang,
        };

        if cleaned_text.is_empty() || providers_snapshot.is_empty() {
            let target_slot = match slot {
                OperationSlot::Ocr => &mut self.active_ocr_op,
                OperationSlot::Translation => &mut self.active_translation,
            };
            *target_slot = Some(ActiveOperation {
                id: op_id,
                client_seq,
                cancel: op_cancel,
                phase: OperationPhase::Translating(ActiveTranslation {
                    request: translate_req,
                    providers: HashMap::new(),
                }),
            });
            self.commit(BackendEvent::TranslationFinished { request_id: op_id });
            return;
        }

        let mut provider_runs = HashMap::with_capacity(providers_snapshot.len());
        for built in providers_snapshot {
            let attempt_id = AttemptId(1);
            let child_cancel = op_cancel.child_token();
            let provider_id = built.translator.id().to_string();
            let cache_ctx =
                self.translation_cache_context(built.fingerprint, op_cache_generation, false);

            spawn_provider_attempt(
                op_id,
                attempt_id,
                Arc::clone(&built.translator),
                translate_req.clone(),
                cache_ctx,
                child_cancel.clone(),
                self.internal_tx.clone(),
            );

            provider_runs.insert(
                provider_id,
                ProviderRun {
                    translator: built.translator,
                    attempt_id,
                    cancel: child_cancel,
                    finished: false,
                },
            );
        }

        let target_slot = match slot {
            OperationSlot::Ocr => &mut self.active_ocr_op,
            OperationSlot::Translation => &mut self.active_translation,
        };
        *target_slot = Some(ActiveOperation {
            id: op_id,
            client_seq,
            cancel: op_cancel,
            phase: OperationPhase::Translating(ActiveTranslation {
                request: translate_req,
                providers: provider_runs,
            }),
        });
    }

    /// Retries a single provider card within an active operation (translation or OCR).
    /// Cancels that provider's previous attempt, increments its `AttemptId`, and resolves
    /// the latest configured translator for `provider_id` so credential/endpoint hot-reloads
    /// take effect immediately on retry without touching other cards.
    /// `TranslationFinished` is emitted once all providers in the operation reach a terminal state.
    pub fn retry_provider(
        &mut self,
        request_id: RequestId,
        provider_id: &str,
        bypass_cache: bool,
        retry_seq: u64,
    ) -> bool {
        let internal_tx = self.internal_tx.clone();
        let reject = |scheduler: &mut Self, reason: &str| {
            scheduler.commit(BackendEvent::ProviderFailed {
                request_id,
                provider_id: provider_id.to_string(),
                attempt_id: AttemptId(0),
                error: reason.to_string(),
                retry_seq: Some(retry_seq),
            });
            false
        };

        let Some(latest_built) = self
            .translators
            .iter()
            .find(|t| t.translator.id() == provider_id)
            .cloned()
        else {
            return reject(self, "该翻译源已在最新设置中移除或禁用");
        };
        let cache_ctx = self.translation_cache_context(
            latest_built.fingerprint,
            self.cache_generation,
            bypass_cache,
        );
        let latest_translator = latest_built.translator;

        let Some(active) = self.operation_by_id_mut(request_id) else {
            return reject(self, "当前翻译会话已结束，请重新发起翻译");
        };
        if active.cancel.is_cancelled() {
            return reject(self, "当前翻译已取消，无法单独重试");
        }
        let OperationPhase::Translating(trans) = &mut active.phase else {
            return reject(self, "当前任务尚未进入翻译阶段，无法重试");
        };
        let Some(run) = trans.providers.get_mut(provider_id) else {
            return reject(self, "当前翻译会话中未找到该翻译源");
        };

        run.cancel.cancel();
        let next_attempt = AttemptId(run.attempt_id.0.saturating_add(1));
        let next_cancel = active.cancel.child_token();
        run.attempt_id = next_attempt;
        run.cancel = next_cancel.clone();
        run.translator = Arc::clone(&latest_translator);
        run.finished = false;

        spawn_provider_attempt(
            request_id,
            next_attempt,
            latest_translator,
            trans.request.clone(),
            cache_ctx,
            next_cancel,
            internal_tx,
        );
        true
    }

    fn translation_cache_context(
        &self,
        fingerprint: Option<String>,
        generation: u64,
        bypass_cache: bool,
    ) -> Option<TranslationCacheContext> {
        if !self.config.cache.enabled || generation == 0 || generation != self.cache_generation {
            return None;
        }
        let worker_tx = self.cache_writer_tx.clone()?;
        let fingerprint = fingerprint?;
        Some(TranslationCacheContext {
            worker_tx,
            fingerprint,
            ttl_hours: self.config.cache.ttl_hours,
            generation,
            bypass_cache,
        })
    }

    /// Starts an OCR operation in its independent slot (cancelling only a prior OCR operation).
    /// When `mode == OcrMode::TranslateAndShow`, successful OCR transitions the SAME `RequestId`
    /// into the translation phase so stale OCR can never overwrite a newer user operation.
    #[allow(clippy::too_many_arguments)]
    pub fn start_ocr(
        &mut self,
        image: ImageData,
        crop: Option<Rect>,
        mode: OcrMode,
        language_hint_override: Option<String>,
        requested_engine_id: Option<String>,
        client_seq: u64,
        bypass_cache: bool,
    ) -> RequestId {
        self.cancel_ocr();
        let op_id = self.alloc_request_id();

        let resolved = if let Some(req_id) = requested_engine_id.as_deref() {
            self.ocr_engines
                .iter()
                .find(|e| e.built.id == req_id)
                .cloned()
        } else {
            let preferred_id = self.config.ocr.resolve_default_engine_id();
            preferred_id
                .and_then(|id| self.ocr_engines.iter().find(|e| e.built.id == id))
                .or_else(|| self.ocr_engines.first())
                .cloned()
        };

        let Some(scheduled) = resolved else {
            let fallback_id = requested_engine_id.clone().unwrap_or_default();
            self.commit(BackendEvent::OcrStarted {
                request_id: op_id,
                client_seq,
                engine_id: fallback_id.clone(),
                mode,
            });
            let error = requested_engine_id.map_or_else(
                || "no OCR engine configured or available on this platform".into(),
                |id| format!("OCR engine '{id}' is not enabled or not available on this platform"),
            );
            self.commit(BackendEvent::OcrFailed {
                request_id: op_id,
                client_seq,
                engine_id: fallback_id,
                codes: Vec::new(),
                mode,
                error,
            });
            return op_id;
        };

        let engine_id = scheduled.built.id.clone();
        let engine = scheduled.built.engine;
        let had_lang_override = language_hint_override.is_some();
        let lang_hint = language_hint_override.or(scheduled.built.default_language_hint);
        let engine_fingerprint = scheduled.fingerprint;
        let cache_worker_tx = self
            .config
            .cache
            .enabled
            .then(|| self.cache_writer_tx.clone())
            .flatten();
        let cache_ttl_hours = self.config.cache.ttl_hours;
        // Operations started while cache is disabled receive generation 0 (non-cacheable)
        // so re-enabling cache mid-flight can never persist their OCR or chained translation.
        let cache_generation = if self.config.cache.enabled {
            self.cache_generation
        } else {
            0
        };

        self.commit(BackendEvent::OcrStarted {
            request_id: op_id,
            client_seq,
            engine_id: engine_id.clone(),
            mode,
        });

        let cancel = CancellationToken::new();
        self.active_ocr_op = Some(ActiveOperation {
            id: op_id,
            client_seq,
            cancel: cancel.clone(),
            phase: OperationPhase::Recognizing {
                mode,
                engine_id: engine_id.clone(),
                engine_fingerprint: engine_fingerprint.clone(),
                effective_lang_hint: lang_hint.clone(),
                had_lang_override,
                cache_generation,
            },
        });

        let internal_tx = self.internal_tx.clone();
        let barcode_semaphore = Arc::clone(&self.barcode_semaphore);
        let last_barcode_scan = Arc::clone(&self.last_barcode_scan);
        tokio::spawn(async move {
            let mut guard = OcrPanicGuard::new(op_id, internal_tx.clone(), cancel.clone());
            let start = Instant::now();

            let target_image = match crop {
                Some(rect) => {
                    let crop_res = tokio::task::spawn_blocking(move || image.crop(rect)).await;
                    match crop_res {
                        Ok(Ok(cropped)) => cropped,
                        Ok(Err(e)) => {
                            guard.disarm();
                            let _ = internal_tx
                                .send(InternalEvent::OcrFailed {
                                    operation_id: op_id,
                                    codes: Vec::new(),
                                    error: e.to_string(),
                                })
                                .await;
                            return;
                        }
                        Err(e) => {
                            guard.disarm();
                            let _ = internal_tx
                                .send(InternalEvent::OcrFailed {
                                    operation_id: op_id,
                                    codes: Vec::new(),
                                    error: format!("image crop task failed: {e}"),
                                })
                                .await;
                            return;
                        }
                    }
                }
                None => image,
            };

            if cancel.is_cancelled() {
                guard.disarm();
                return;
            }

            // Spawn bounded, cancellable local QR/barcode scanning in parallel with cache lookup and OCR.
            // As soon as local decoding finds codes, it emits `InternalEvent::OcrCodesDetected`
            // immediately so the UI shows QR/barcodes without waiting for slow AI/VLM OCR.
            let barcode_task = spawn_bounded_barcode_scan(
                op_id,
                target_image.clone(),
                cancel.clone(),
                barcode_semaphore,
                last_barcode_scan,
                Some(internal_tx.clone()),
            );

            let mut computed_cache_key: Option<String> = None;
            if let Some(worker_tx) = cache_worker_tx.as_ref() {
                let img_for_hash = target_image.clone();
                let fp = engine_fingerprint;
                let hint = lang_hint.clone();
                let key_res = tokio::task::spawn_blocking(move || {
                    ocr_cache_key(&fp, hint.as_deref(), &img_for_hash)
                })
                .await;

                if cancel.is_cancelled() {
                    guard.disarm();
                    return;
                }

                if let Ok(key) = key_res {
                    if !bypass_cache {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if worker_tx
                            .send(CacheWorkerOp::GetOcr {
                                key: key.clone(),
                                ttl_hours: cache_ttl_hours,
                                reply: reply_tx,
                            })
                            .is_ok()
                        {
                            let lookup = tokio::select! {
                                () = cancel.cancelled() => {
                                    guard.disarm();
                                    return;
                                }
                                res = tokio::time::timeout(CACHE_READ_TIMEOUT, reply_rx) => res,
                            };
                            match lookup {
                                Ok(Ok(Ok(Some(cached)))) => {
                                    let Some(codes) =
                                        await_barcode_scan(barcode_task, &cancel).await
                                    else {
                                        guard.disarm();
                                        return;
                                    };
                                    guard.disarm();
                                    let _ = internal_tx
                                        .send(InternalEvent::OcrCompleted {
                                            operation_id: op_id,
                                            text: cached.text,
                                            codes,
                                            latency_ms: u64::try_from(start.elapsed().as_millis())
                                                .unwrap_or(u64::MAX),
                                            from_cache: true,
                                            cache_generation,
                                            cache_touch_key: Some(key),
                                            pending_cache_write: None,
                                        })
                                        .await;
                                    return;
                                }
                                Ok(Ok(Ok(None))) => {}
                                Ok(Ok(Err(err))) => {
                                    warn!(error = %err, "ocr cache lookup failed; bypassing");
                                }
                                Ok(Err(_)) | Err(_) => {
                                    warn!(
                                        "ocr cache lookup timed out or channel closed; bypassing"
                                    );
                                }
                            }
                        }
                    }
                    computed_cache_key = Some(key);
                } else if let Err(err) = key_res {
                    warn!(error = %err, "ocr cache key hashing task failed; bypassing");
                }
            }

            match engine
                .recognize(&target_image, lang_hint.as_deref(), cancel.clone())
                .await
            {
                Ok(result) => {
                    let Some(codes) = await_barcode_scan(barcode_task, &cancel).await else {
                        guard.disarm();
                        return;
                    };
                    let pending_cache_write = if !cancel.is_cancelled()
                        && !result.text.trim().is_empty()
                        && let Some(key) = computed_cache_key
                    {
                        Some(PendingOcrCacheWrite {
                            key,
                            engine_id,
                            detected_language: result.detected_language,
                        })
                    } else {
                        None
                    };

                    guard.disarm();
                    let _ = internal_tx
                        .send(InternalEvent::OcrCompleted {
                            operation_id: op_id,
                            text: result.text,
                            codes,
                            latency_ms: u64::try_from(start.elapsed().as_millis())
                                .unwrap_or(u64::MAX),
                            from_cache: false,
                            cache_generation,
                            cache_touch_key: None,
                            pending_cache_write,
                        })
                        .await;
                }
                Err(err) if err.is_cancelled() => {
                    guard.disarm();
                    debug!(%op_id, "OCR request cancelled");
                }
                Err(err) => {
                    let Some(codes) = await_barcode_scan(barcode_task, &cancel).await else {
                        guard.disarm();
                        return;
                    };
                    guard.disarm();
                    let _ = internal_tx
                        .send(InternalEvent::OcrFailed {
                            operation_id: op_id,
                            codes,
                            error: err.to_string(),
                        })
                        .await;
                }
            }
        });

        op_id
    }

    /// Sole commit point for all background task events.
    /// Rejects any event whose `operation_id` or `attempt_id` is stale, cancelled, or already finished.
    pub(crate) fn handle_internal_event(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::OcrCodesDetected {
                operation_id,
                codes,
            } => {
                if codes.is_empty() {
                    return;
                }
                let Some(active) = self.active_ocr_op.as_ref() else {
                    return;
                };
                if active.id != operation_id || active.cancel.is_cancelled() {
                    return;
                }
                if !matches!(active.phase, OperationPhase::Recognizing { .. }) {
                    return;
                }
                let client_seq = active.client_seq;
                self.commit(BackendEvent::OcrCodesDetected {
                    request_id: operation_id,
                    client_seq,
                    codes,
                });
            }
            InternalEvent::OcrCompleted {
                operation_id,
                text,
                codes,
                latency_ms,
                from_cache,
                cache_generation,
                cache_touch_key,
                pending_cache_write,
            } => {
                let Some(active) = self.active_ocr_op.as_ref() else {
                    return;
                };
                if active.id != operation_id || active.cancel.is_cancelled() {
                    return;
                }
                let OperationPhase::Recognizing {
                    mode,
                    ref engine_id,
                    cache_generation: op_cache_generation,
                    ..
                } = active.phase
                else {
                    return;
                };
                let engine_id = engine_id.clone();

                // Only enqueue persistent cache mutations AFTER Actor validation AND generation barrier check.
                if self.config.cache.enabled
                    && cache_generation != 0
                    && cache_generation == self.cache_generation
                    && op_cache_generation == self.cache_generation
                    && let Some(tx) = &self.cache_writer_tx
                {
                    if let Some(key) = cache_touch_key {
                        let _ = tx.send(CacheWorkerOp::TouchOcr { key });
                    } else if let Some(pending) = pending_cache_write {
                        let _ = tx.send(CacheWorkerOp::PutOcr {
                            key: pending.key,
                            engine_id: pending.engine_id,
                            recognized_text: text.clone(),
                            detected_language: pending.detected_language,
                            ttl_hours: self.config.cache.ttl_hours,
                            max_entries: self.config.cache.max_entries,
                        });
                    }
                }

                let client_seq = active.client_seq;
                self.commit(BackendEvent::OcrCompleted {
                    request_id: operation_id,
                    client_seq,
                    engine_id,
                    text: text.clone(),
                    codes,
                    latency_ms,
                    mode,
                    from_cache,
                });

                if mode == OcrMode::TranslateAndShow && !text.trim().is_empty() {
                    let cancel = active.cancel.clone();
                    let default_src = self.config.language.default_source.clone();
                    let default_dst = self.config.language.default_target.clone();
                    self.begin_translation_for_operation(
                        operation_id,
                        client_seq,
                        cancel,
                        text,
                        &default_src,
                        &default_dst,
                        TriggerSource::OcrCapture,
                        None,
                        OperationSlot::Ocr,
                        op_cache_generation,
                    );
                } else {
                    self.active_ocr_op = None;
                }
            }
            InternalEvent::OcrFailed {
                operation_id,
                codes,
                error,
            } => {
                let Some(active) = self.active_ocr_op.as_mut() else {
                    return;
                };
                if active.id != operation_id || active.cancel.is_cancelled() {
                    return;
                }
                let OperationPhase::Recognizing {
                    ref engine_id,
                    mode,
                    ..
                } = active.phase
                else {
                    return;
                };
                let engine_id = engine_id.clone();
                let client_seq = active.client_seq;
                active.phase = OperationPhase::Failed;
                self.commit(BackendEvent::OcrFailed {
                    request_id: operation_id,
                    client_seq,
                    engine_id,
                    codes,
                    mode,
                    error,
                });
            }
            InternalEvent::ProviderStarted {
                operation_id,
                provider_id,
                attempt_id,
            } => {
                if !self.is_valid_running_attempt(operation_id, &provider_id, attempt_id) {
                    return;
                }
                self.commit(BackendEvent::ProviderStarted {
                    request_id: operation_id,
                    provider_id,
                    attempt_id,
                });
            }
            InternalEvent::ProviderDelta {
                operation_id,
                provider_id,
                attempt_id,
                delta,
            } => {
                if !self.is_valid_running_attempt(operation_id, &provider_id, attempt_id) {
                    return;
                }
                self.commit(BackendEvent::ProviderDelta {
                    request_id: operation_id,
                    provider_id,
                    attempt_id,
                    delta,
                });
            }
            InternalEvent::ProviderCompleted {
                operation_id,
                provider_id,
                attempt_id,
                full_text,
                latency_ms,
                from_cache,
                cache_generation,
                cache_touch_key,
                pending_cache_write,
            } => {
                if !self.mark_attempt_finished(operation_id, &provider_id, attempt_id) {
                    return;
                }

                // Only enqueue persistent cache mutations AFTER Actor validation AND generation barrier check.
                if self.config.cache.enabled
                    && cache_generation != 0
                    && cache_generation == self.cache_generation
                    && let Some(tx) = &self.cache_writer_tx
                {
                    if let Some(key) = cache_touch_key {
                        let _ = tx.send(CacheWorkerOp::TouchTranslation { key });
                    } else if let Some(pending) = pending_cache_write {
                        let _ = tx.send(CacheWorkerOp::PutTranslation {
                            key: pending.key,
                            provider_id: provider_id.clone(),
                            source_lang: pending.source_lang,
                            target_lang: pending.target_lang,
                            translated_text: full_text.clone(),
                            ttl_hours: self.config.cache.ttl_hours,
                            max_entries: self.config.cache.max_entries,
                        });
                    }
                }

                self.commit(BackendEvent::ProviderCompleted {
                    request_id: operation_id,
                    provider_id,
                    attempt_id,
                    full_text,
                    latency_ms,
                    from_cache,
                });
                if self.all_providers_finished(operation_id) {
                    self.commit(BackendEvent::TranslationFinished {
                        request_id: operation_id,
                    });
                }
            }
            InternalEvent::ProviderFailed {
                operation_id,
                provider_id,
                attempt_id,
                error,
            } => {
                if !self.mark_attempt_finished(operation_id, &provider_id, attempt_id) {
                    return;
                }
                self.commit(BackendEvent::ProviderFailed {
                    request_id: operation_id,
                    provider_id,
                    attempt_id,
                    error,
                    retry_seq: None,
                });
                if self.all_providers_finished(operation_id) {
                    self.commit(BackendEvent::TranslationFinished {
                        request_id: operation_id,
                    });
                }
            }
            InternalEvent::CacheStatsUpdated { seq, stats } => {
                self.commit(BackendEvent::CacheStatsUpdated { stats, seq });
            }
            InternalEvent::CacheCleared { seq, stats } => {
                self.commit(BackendEvent::CacheCleared { stats, seq });
            }
            InternalEvent::CacheError { op, seq, error } => {
                self.commit(BackendEvent::CacheError { op, seq, error });
            }
            InternalEvent::WebDavTestSucceeded {
                request_id,
                message,
            } => {
                if let Some(active) = self.webdav_in_flight.take() {
                    if active.request_id == request_id {
                        if !active.suppressed {
                            self.commit(BackendEvent::WebDavTestSucceeded {
                                request_id,
                                message,
                            });
                        }
                        self.drain_next_webdav_op();
                    } else {
                        self.webdav_in_flight = Some(active);
                    }
                }
            }
            InternalEvent::WebDavUploadSucceeded {
                request_id,
                is_auto,
                synced_hash,
                bytes,
            } => {
                if let Some(active) = self.webdav_in_flight.take() {
                    if active.request_id == request_id {
                        if !active.suppressed {
                            self.commit(BackendEvent::WebDavUploadSucceeded {
                                request_id,
                                is_auto,
                                synced_hash,
                                bytes,
                            });
                        }
                        self.drain_next_webdav_op();
                    } else {
                        self.webdav_in_flight = Some(active);
                    }
                }
            }
            InternalEvent::WebDavDownloadSucceeded {
                request_id,
                is_startup,
                remote_toml,
                synced_hash,
            } => {
                if let Some(active) = self.webdav_in_flight.take() {
                    if active.request_id == request_id {
                        if !active.suppressed {
                            self.commit(BackendEvent::WebDavDownloadSucceeded {
                                request_id,
                                is_startup,
                                remote_toml,
                                synced_hash,
                            });
                        }
                        self.drain_next_webdav_op();
                    } else {
                        self.webdav_in_flight = Some(active);
                    }
                }
            }
            InternalEvent::WebDavOpFailed {
                op,
                request_id,
                is_auto,
                error,
            } => {
                if let Some(active) = self.webdav_in_flight.take() {
                    if active.request_id == request_id {
                        if !active.suppressed {
                            self.commit(BackendEvent::WebDavOpFailed {
                                op,
                                request_id,
                                is_auto,
                                error,
                            });
                        }
                        self.drain_next_webdav_op();
                    } else {
                        self.webdav_in_flight = Some(active);
                    }
                }
            }
            InternalEvent::WebDavOpCancelled { request_id } => {
                if self
                    .webdav_in_flight
                    .as_ref()
                    .is_some_and(|active| active.request_id == request_id)
                {
                    self.webdav_in_flight = None;
                    self.drain_next_webdav_op();
                }
            }
            InternalEvent::PaddleOcrModelStatus { status } => {
                let seq = self.alloc_paddle_status_seq();
                self.commit(BackendEvent::PaddleOcrModelStatus { seq, status });
            }
            InternalEvent::PaddleOcrDownloadProgress {
                op_id,
                variant,
                stage,
                downloaded_bytes,
                total_bytes,
            } => {
                if self
                    .active_paddle_download
                    .as_ref()
                    .is_some_and(|(active_op, _)| *active_op == op_id)
                {
                    self.commit(BackendEvent::PaddleOcrDownloadProgress {
                        op_id,
                        variant,
                        stage,
                        downloaded_bytes,
                        total_bytes,
                    });
                }
            }
            InternalEvent::PaddleOcrDownloadCompleted {
                op_id,
                variant,
                status,
            } => {
                if self
                    .active_paddle_download
                    .as_ref()
                    .is_some_and(|(active_op, _)| *active_op == op_id)
                {
                    self.active_paddle_download = None;
                }
                let seq = self.alloc_paddle_status_seq();
                self.commit(BackendEvent::PaddleOcrDownloadCompleted {
                    op_id,
                    variant,
                    seq,
                    status,
                });
            }
            InternalEvent::PaddleOcrDownloadCancelled {
                op_id,
                variant,
                status,
            } => {
                if self
                    .active_paddle_download
                    .as_ref()
                    .is_some_and(|(active_op, _)| *active_op == op_id)
                {
                    self.active_paddle_download = None;
                }
                let seq = self.alloc_paddle_status_seq();
                self.commit(BackendEvent::PaddleOcrDownloadCancelled {
                    op_id,
                    variant,
                    seq,
                    status,
                });
            }
            InternalEvent::PaddleOcrDownloadFailed {
                op_id,
                variant,
                status,
                error,
            } => {
                if self
                    .active_paddle_download
                    .as_ref()
                    .is_some_and(|(active_op, _)| *active_op == op_id)
                {
                    self.active_paddle_download = None;
                }
                let seq = self.alloc_paddle_status_seq();
                self.commit(BackendEvent::PaddleOcrDownloadFailed {
                    op_id,
                    variant,
                    seq,
                    status,
                    error,
                });
            }
            InternalEvent::PaddleOcrDeleteFailed {
                op_id,
                variant,
                status,
                error,
            } => {
                let seq = self.alloc_paddle_status_seq();
                self.commit(BackendEvent::PaddleOcrDeleteFailed {
                    op_id,
                    variant,
                    seq,
                    status,
                    error,
                });
            }
        }
    }

    fn is_valid_running_attempt(
        &self,
        operation_id: RequestId,
        provider_id: &str,
        attempt_id: AttemptId,
    ) -> bool {
        let Some(active) = self.operation_by_id(operation_id) else {
            return false;
        };
        if active.cancel.is_cancelled() {
            return false;
        }
        let OperationPhase::Translating(trans) = &active.phase else {
            return false;
        };
        trans.providers.get(provider_id).is_some_and(|run| {
            run.attempt_id == attempt_id && !run.cancel.is_cancelled() && !run.finished
        })
    }

    fn mark_attempt_finished(
        &mut self,
        operation_id: RequestId,
        provider_id: &str,
        attempt_id: AttemptId,
    ) -> bool {
        let Some(active) = self.operation_by_id_mut(operation_id) else {
            return false;
        };
        if active.cancel.is_cancelled() {
            return false;
        }
        let OperationPhase::Translating(trans) = &mut active.phase else {
            return false;
        };
        let Some(run) = trans.providers.get_mut(provider_id) else {
            return false;
        };
        if run.attempt_id != attempt_id || run.cancel.is_cancelled() || run.finished {
            return false;
        }
        run.finished = true;
        true
    }

    fn all_providers_finished(&self, operation_id: RequestId) -> bool {
        let Some(active) = self.operation_by_id(operation_id) else {
            return false;
        };
        let OperationPhase::Translating(trans) = &active.phase else {
            return false;
        };
        trans.providers.values().all(|run| run.finished)
    }
}

type BuiltEngines = (Vec<BuiltTranslator>, Vec<ScheduledOcrEngine>);

fn build_runtime_engines(
    config: &AppConfig,
    system_ocr: Option<&Arc<dyn OcrEngine>>,
    models_dir: Option<&Path>,
    paddle_registry: &Arc<PaddleOcrModelRegistry>,
) -> CoreResult<BuiltEngines> {
    config.validate()?;
    let http = build_http_client(&config.network)?;
    let http_no_redirect = build_http_client_no_redirect(&config.network)?;
    let translators = config
        .translators
        .iter()
        .filter(|t| t.enabled)
        .map(|t| BuiltTranslator {
            translator: build_translator(t, &config.prompts, http.clone()),
            fingerprint: translator_config_fingerprint(t, &config.prompts),
        })
        .collect();

    // Only allow skipping `SystemNative` without an injected platform OCR backend;
    // explicit VLM / Mock / PaddleOCR configuration errors on enabled engines MUST surface and roll back updates.
    let native_backend = system_ocr.map(|e| (e.id(), e.name()));
    let mut ocr_engines = Vec::new();
    for entry in config.ocr.engines.iter().filter(|e| e.enabled) {
        if let Some(built) = build_ocr_engine(
            entry,
            &config.prompts,
            &config.network,
            http.clone(),
            http_no_redirect.clone(),
            system_ocr.cloned(),
            models_dir,
            Arc::clone(paddle_registry),
        )? {
            ocr_engines.push(ScheduledOcrEngine {
                built,
                fingerprint: ocr_config_fingerprint(entry, &config.prompts, native_backend),
            });
        }
    }

    Ok((translators, ocr_engines))
}

fn spawn_cache_write_worker(
    store: Arc<CacheStore>,
    internal_tx: mpsc::Sender<InternalEvent>,
) -> mpsc::UnboundedSender<CacheWorkerOp> {
    let (tx, mut rx) = mpsc::unbounded_channel::<CacheWorkerOp>();
    tokio::task::spawn_blocking(move || {
        while let Some(op) = rx.blocking_recv() {
            match op {
                CacheWorkerOp::GetTranslation {
                    key,
                    ttl_hours,
                    reply,
                } => {
                    let _ = reply.send(store.get_translation(&key, ttl_hours));
                }
                CacheWorkerOp::PutTranslation {
                    key,
                    provider_id,
                    source_lang,
                    target_lang,
                    translated_text,
                    ttl_hours,
                    max_entries,
                } => {
                    if let Err(err) = store.put_translation(
                        &key,
                        &provider_id,
                        &source_lang,
                        &target_lang,
                        &translated_text,
                        ttl_hours,
                        max_entries,
                    ) {
                        warn!(error = %err, %provider_id, "ordered translation cache write failed");
                    }
                }
                CacheWorkerOp::TouchTranslation { key } => {
                    if let Err(err) = store.touch_translation(&key) {
                        warn!(error = %err, "ordered translation cache LRU touch failed");
                    }
                }
                CacheWorkerOp::GetOcr {
                    key,
                    ttl_hours,
                    reply,
                } => {
                    let _ = reply.send(store.get_ocr(&key, ttl_hours));
                }
                CacheWorkerOp::PutOcr {
                    key,
                    engine_id,
                    recognized_text,
                    detected_language,
                    ttl_hours,
                    max_entries,
                } => {
                    if let Err(err) = store.put_ocr(
                        &key,
                        &engine_id,
                        &recognized_text,
                        detected_language.as_deref(),
                        ttl_hours,
                        max_entries,
                    ) {
                        warn!(error = %err, %engine_id, "ordered ocr cache write failed");
                    }
                }
                CacheWorkerOp::TouchOcr { key } => {
                    if let Err(err) = store.touch_ocr(&key) {
                        warn!(error = %err, "ordered ocr cache LRU touch failed");
                    }
                }
                CacheWorkerOp::QueryStats { seq, ttl_hours } => match store.stats(ttl_hours) {
                    Ok(stats) => {
                        let _ = internal_tx
                            .blocking_send(InternalEvent::CacheStatsUpdated { seq, stats });
                    }
                    Err(err) => {
                        let _ = internal_tx.blocking_send(InternalEvent::CacheError {
                            op: CacheOpKind::QueryStats,
                            seq,
                            error: err.to_string(),
                        });
                    }
                },
                CacheWorkerOp::Clear { seq } => match store.clear_all() {
                    Ok(stats) => {
                        let _ =
                            internal_tx.blocking_send(InternalEvent::CacheCleared { seq, stats });
                    }
                    Err(err) => {
                        let _ = internal_tx.blocking_send(InternalEvent::CacheError {
                            op: CacheOpKind::Clear,
                            seq,
                            error: err.to_string(),
                        });
                    }
                },
            }
        }
    });
    tx
}

fn spawn_provider_attempt(
    operation_id: RequestId,
    attempt_id: AttemptId,
    provider: Arc<dyn Translator>,
    req: TranslateRequest,
    cache_ctx: Option<TranslationCacheContext>,
    cancel: CancellationToken,
    internal_tx: mpsc::Sender<InternalEvent>,
) {
    tokio::spawn(async move {
        let provider_id = provider.id().to_string();
        if cancel.is_cancelled() {
            return;
        }

        let mut guard = ProviderPanicGuard::new(
            operation_id,
            provider_id.clone(),
            attempt_id,
            internal_tx.clone(),
            cancel.clone(),
        );

        let _ = internal_tx
            .send(InternalEvent::ProviderStarted {
                operation_id,
                provider_id: provider_id.clone(),
                attempt_id,
            })
            .await;

        let start = Instant::now();

        let cache_generation = cache_ctx.as_ref().map_or(0, |ctx| ctx.generation);
        let cache_key = cache_ctx.as_ref().map(|ctx| {
            translation_cache_key(
                &ctx.fingerprint,
                &req.source_lang,
                &req.target_lang,
                &req.text,
            )
        });

        if let (Some(ctx), Some(key)) = (cache_ctx.as_ref(), cache_key.as_ref())
            && !ctx.bypass_cache
        {
            let (reply_tx, reply_rx) = oneshot::channel();
            if ctx
                .worker_tx
                .send(CacheWorkerOp::GetTranslation {
                    key: key.clone(),
                    ttl_hours: ctx.ttl_hours,
                    reply: reply_tx,
                })
                .is_ok()
            {
                let lookup = tokio::select! {
                    () = cancel.cancelled() => {
                        guard.disarm();
                        return;
                    }
                    res = tokio::time::timeout(CACHE_READ_TIMEOUT, reply_rx) => res,
                };
                match lookup {
                    Ok(Ok(Ok(Some(cached_text)))) => {
                        guard.disarm();
                        let _ = internal_tx
                            .send(InternalEvent::ProviderCompleted {
                                operation_id,
                                provider_id,
                                attempt_id,
                                full_text: cached_text,
                                latency_ms: u64::try_from(start.elapsed().as_millis())
                                    .unwrap_or(u64::MAX),
                                from_cache: true,
                                cache_generation,
                                cache_touch_key: Some(key.clone()),
                                pending_cache_write: None,
                            })
                            .await;
                        return;
                    }
                    Ok(Ok(Ok(None))) => {}
                    Ok(Ok(Err(err))) => {
                        warn!(error = %err, %provider_id, "translation cache lookup failed; bypassing");
                    }
                    Ok(Err(_)) | Err(_) => {
                        warn!(%provider_id, "translation cache lookup timed out or channel closed; bypassing");
                    }
                }
            }
        }

        let sink: StreamSink = {
            let internal_tx = internal_tx.clone();
            let cancel = cancel.clone();
            let provider_id = provider_id.clone();
            Arc::new(move |delta: String| {
                if !cancel.is_cancelled() {
                    // Non-blocking delta shed under extreme internal backpressure;
                    // final `ProviderCompleted` always delivers full text reliably.
                    let _ = internal_tx.try_send(InternalEvent::ProviderDelta {
                        operation_id,
                        provider_id: provider_id.clone(),
                        attempt_id,
                        delta,
                    });
                }
            })
        };

        match provider.translate(&req, sink, cancel.clone()).await {
            Ok(full_text) => {
                let pending_cache_write = if !cancel.is_cancelled()
                    && !full_text.trim().is_empty()
                    && let Some(key) = cache_key
                {
                    Some(PendingTranslationCacheWrite {
                        key,
                        source_lang: req.source_lang.code().to_string(),
                        target_lang: req.target_lang.code().to_string(),
                    })
                } else {
                    None
                };

                guard.disarm();
                if !cancel.is_cancelled() {
                    let _ = internal_tx
                        .send(InternalEvent::ProviderCompleted {
                            operation_id,
                            provider_id,
                            attempt_id,
                            full_text,
                            latency_ms: u64::try_from(start.elapsed().as_millis())
                                .unwrap_or(u64::MAX),
                            from_cache: false,
                            cache_generation,
                            cache_touch_key: None,
                            pending_cache_write,
                        })
                        .await;
                }
            }
            Err(err) if err.is_cancelled() => {
                guard.disarm();
                debug!(%operation_id, %provider_id, %attempt_id, "provider attempt cancelled");
            }
            Err(err) => {
                guard.disarm();
                if !cancel.is_cancelled() {
                    let _ = internal_tx
                        .send(InternalEvent::ProviderFailed {
                            operation_id,
                            provider_id,
                            attempt_id,
                            error: err.to_string(),
                        })
                        .await;
                }
            }
        }
    });
}

/// Ensures a panicking provider task still reports `ProviderFailed` instead of hanging `TranslationFinished`.
struct ProviderPanicGuard {
    operation_id: RequestId,
    provider_id: String,
    attempt_id: AttemptId,
    internal_tx: mpsc::Sender<InternalEvent>,
    cancel: CancellationToken,
    armed: bool,
}

impl ProviderPanicGuard {
    const fn new(
        operation_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        internal_tx: mpsc::Sender<InternalEvent>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            operation_id,
            provider_id,
            attempt_id,
            internal_tx,
            cancel,
            armed: true,
        }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProviderPanicGuard {
    fn drop(&mut self) {
        if self.armed && !self.cancel.is_cancelled() {
            let ev = InternalEvent::ProviderFailed {
                operation_id: self.operation_id,
                provider_id: self.provider_id.clone(),
                attempt_id: self.attempt_id,
                error: "provider task panicked unexpectedly".into(),
            };
            if self.internal_tx.try_send(ev).is_err() {
                let tx = self.internal_tx.clone();
                let op_id = self.operation_id;
                let pid = self.provider_id.clone();
                let aid = self.attempt_id;
                tokio::spawn(async move {
                    let _ = tx
                        .send(InternalEvent::ProviderFailed {
                            operation_id: op_id,
                            provider_id: pid,
                            attempt_id: aid,
                            error: "provider task panicked unexpectedly".into(),
                        })
                        .await;
                });
            }
        }
    }
}

struct OcrPanicGuard {
    operation_id: RequestId,
    internal_tx: mpsc::Sender<InternalEvent>,
    cancel: CancellationToken,
    armed: bool,
}

impl OcrPanicGuard {
    const fn new(
        operation_id: RequestId,
        internal_tx: mpsc::Sender<InternalEvent>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            operation_id,
            internal_tx,
            cancel,
            armed: true,
        }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OcrPanicGuard {
    fn drop(&mut self) {
        if self.armed && !self.cancel.is_cancelled() {
            let ev = InternalEvent::OcrFailed {
                operation_id: self.operation_id,
                codes: Vec::new(),
                error: "OCR task panicked unexpectedly".into(),
            };
            if self.internal_tx.try_send(ev).is_err() {
                let tx = self.internal_tx.clone();
                let op_id = self.operation_id;
                tokio::spawn(async move {
                    let _ = tx
                        .send(InternalEvent::OcrFailed {
                            operation_id: op_id,
                            codes: Vec::new(),
                            error: "OCR task panicked unexpectedly".into(),
                        })
                        .await;
                });
            }
        }
    }
}

fn image_content_hash(image: &ImageData) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&image.width().to_le_bytes());
    hasher.update(&image.height().to_le_bytes());
    hasher.update(image.rgba_blake3_hash());
    *hasher.finalize().as_bytes()
}

fn spawn_bounded_barcode_scan(
    operation_id: RequestId,
    image: ImageData,
    cancel: CancellationToken,
    semaphore: Arc<Semaphore>,
    last_scan: LastBarcodeScanCache,
    notify_tx: Option<mpsc::Sender<InternalEvent>>,
) -> tokio::task::JoinHandle<Option<Vec<DetectedCode>>> {
    tokio::spawn(async move {
        if cancel.is_cancelled() {
            return None;
        }
        let permit = tokio::select! {
            () = cancel.cancelled() => return None,
            res = semaphore.acquire_owned() => match res {
                Ok(permit) => permit,
                Err(_) => return None,
            },
        };
        if cancel.is_cancelled() {
            return None;
        }
        let cancel_blocking = cancel.clone();
        let res = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if cancel_blocking.is_cancelled() {
                return None;
            }
            let hash = image_content_hash(&image);
            if let Ok(guard) = last_scan.lock()
                && let Some((cached_hash, cached_codes)) = guard.as_ref()
                && *cached_hash == hash
            {
                return Some(cached_codes.clone());
            }
            let codes = detect_codes_cancellable(&image, || cancel_blocking.is_cancelled());
            if cancel_blocking.is_cancelled() {
                return None;
            }
            if let Ok(mut guard) = last_scan.lock() {
                *guard = Some((hash, codes.clone()));
            }
            Some(codes)
        })
        .await;

        match res {
            Ok(Some(codes)) => {
                if !codes.is_empty()
                    && !cancel.is_cancelled()
                    && let Some(tx) = notify_tx
                {
                    let _ = tx
                        .send(InternalEvent::OcrCodesDetected {
                            operation_id,
                            codes: codes.clone(),
                        })
                        .await;
                }
                Some(codes)
            }
            Ok(None) => None,
            Err(err) => {
                warn!(error = %err, "local barcode detection task panicked");
                Some(Vec::new())
            }
        }
    })
}

async fn await_barcode_scan(
    task: tokio::task::JoinHandle<Option<Vec<DetectedCode>>>,
    cancel: &CancellationToken,
) -> Option<Vec<DetectedCode>> {
    tokio::select! {
        () = cancel.cancelled() => None,
        res = task => match res {
            Ok(Some(codes)) => Some(codes),
            Ok(None) => {
                if cancel.is_cancelled() {
                    None
                } else {
                    Some(Vec::new())
                }
            }
            Err(err) => {
                warn!(error = %err, "barcode scan wrapper task failed");
                Some(Vec::new())
            }
        },
    }
}

#[cfg(test)]
mod barcode_concurrency_tests {
    use super::*;

    #[tokio::test]
    async fn barcode_scan_respects_semaphore_limit_and_cancels_while_queued() {
        let sem = Arc::new(Semaphore::new(2));
        let cache: LastBarcodeScanCache = Arc::new(Mutex::new(None));
        let img = ImageData::new_rgba(16, 16, vec![255u8; 16 * 16 * 4]).unwrap();

        // Exhaust both permits to deterministically queue a third scan.
        let p1 = Arc::clone(&sem).acquire_owned().await.unwrap();
        let p2 = Arc::clone(&sem).acquire_owned().await.unwrap();
        assert_eq!(sem.available_permits(), 0);

        let cancel = CancellationToken::new();
        let mut task = spawn_bounded_barcode_scan(
            RequestId(1),
            img,
            cancel.clone(),
            Arc::clone(&sem),
            Arc::clone(&cache),
            None,
        );

        // Verify deterministically that the third scan remains blocked while both permits are held.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut task)
                .await
                .is_err(),
            "third barcode scan must remain queued while semaphore permits are exhausted"
        );

        cancel.cancel();

        let res = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("queued barcode scan must exit immediately on cancel")
            .expect("join ok");
        assert!(res.is_none());

        drop(p1);
        drop(p2);
        assert_eq!(sem.available_permits(), 2);
    }

    #[tokio::test]
    async fn late_codes_detected_ignored_after_ocr_failed_or_during_translation() {
        let cfg = AppConfig::default();
        let (internal_tx, _internal_rx) = mpsc::channel(16);
        let event_queue = EventQueue::new();
        let mut scheduler = Scheduler::new(
            cfg,
            None,
            CacheBackend::Unconfigured,
            None,
            internal_tx,
            Arc::clone(&event_queue),
            None,
        )
        .expect("scheduler");

        let code = DetectedCode {
            format: crate::types::BarcodeFormat::QrCode,
            content: "https://slex.example/late".into(),
            bounds: None,
        };

        // 1. In Failed phase: late OcrCodesDetected MUST NOT be committed.
        scheduler.active_ocr_op = Some(ActiveOperation {
            id: RequestId(10),
            client_seq: 1,
            cancel: CancellationToken::new(),
            phase: OperationPhase::Failed,
        });
        scheduler.handle_internal_event(InternalEvent::OcrCodesDetected {
            operation_id: RequestId(10),
            codes: vec![code.clone()],
        });
        assert_eq!(event_queue.drain().len(), 0);

        // 2. In Translating phase: late OcrCodesDetected MUST NOT be committed.
        scheduler.active_ocr_op = Some(ActiveOperation {
            id: RequestId(11),
            client_seq: 2,
            cancel: CancellationToken::new(),
            phase: OperationPhase::Translating(ActiveTranslation {
                request: TranslateRequest {
                    text: "hello".into(),
                    source_lang: Language::En,
                    target_lang: Language::ZhCn,
                },
                providers: HashMap::new(),
            }),
        });
        scheduler.handle_internal_event(InternalEvent::OcrCodesDetected {
            operation_id: RequestId(11),
            codes: vec![code],
        });
        assert_eq!(event_queue.drain().len(), 0);
    }
}
