use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::config::AppConfig;
use crate::error::CoreResult;
use crate::http::build_http_client;
use crate::ocr::{BuiltOcrEngine, OcrEngine, build_ocr_engine};
use crate::protocol::{BackendEvent, OperationSlot, TriggerSource};
use crate::text::{TextCleanOptions, clean_text};
use crate::translator::{StreamSink, TranslateRequest, Translator, build_translator};
use crate::types::{AttemptId, ImageData, Language, OcrMode, Rect, RequestId};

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

/// Internal events emitted by background worker tasks and validated serially by the Scheduler Actor.
/// Background tasks NEVER emit `BackendEvent` directly, eliminating check-then-send races.
#[derive(Debug)]
pub(crate) enum InternalEvent {
    OcrCompleted {
        operation_id: RequestId,
        text: String,
        latency_ms: u64,
    },
    OcrFailed {
        operation_id: RequestId,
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
    },
    ProviderFailed {
        operation_id: RequestId,
        provider_id: String,
        attempt_id: AttemptId,
        error: String,
    },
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
    Recognizing { mode: OcrMode, engine_id: String },
    Translating(ActiveTranslation),
    Failed,
}

struct ActiveOperation {
    id: RequestId,
    client_seq: u64,
    cancel: CancellationToken,
    phase: OperationPhase,
}

/// Single-commit-point Scheduler Actor managing operation lifecycles, provider attempts,
/// OCR-to-translation chaining, and transactional configuration hot-reload.
pub struct Scheduler {
    config: AppConfig,
    translators: Vec<Arc<dyn Translator>>,
    system_ocr: Option<Arc<dyn OcrEngine>>,
    ocr_engines: Vec<BuiltOcrEngine>,

    next_id: u64,
    active_translation: Option<ActiveOperation>,
    active_ocr_op: Option<ActiveOperation>,

    internal_tx: mpsc::Sender<InternalEvent>,
    event_queue: Arc<EventQueue>,
    wake: Option<WakeCallback>,
}

impl Scheduler {
    pub(crate) fn new(
        config: AppConfig,
        system_ocr: Option<Arc<dyn OcrEngine>>,
        internal_tx: mpsc::Sender<InternalEvent>,
        event_queue: Arc<EventQueue>,
        wake: Option<WakeCallback>,
    ) -> CoreResult<Self> {
        let (translators, ocr_engines) = build_runtime_engines(&config, system_ocr.as_ref())?;
        Ok(Self {
            config,
            translators,
            system_ocr,
            ocr_engines,
            next_id: 1,
            active_translation: None,
            active_ocr_op: None,
            internal_tx,
            event_queue,
            wake,
        })
    }

    /// Transactionally validates and builds new engines before replacing active configuration.
    /// On error, existing config and engines remain untouched and `ConfigUpdateFailed` is emitted.
    pub fn update_config(&mut self, new_config: AppConfig) {
        match build_runtime_engines(&new_config, self.system_ocr.as_ref()) {
            Ok((translators, ocr_engines)) => {
                self.config = new_config;
                self.translators = translators;
                self.ocr_engines = ocr_engines;
                self.commit(BackendEvent::ConfigUpdated);
            }
            Err(err) => {
                warn!(error = %err, "transactional config update rejected");
                self.commit(BackendEvent::ConfigUpdateFailed {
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
        let descriptors: Vec<_> = providers_snapshot.iter().map(|t| t.descriptor()).collect();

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

        let target_slot = match slot {
            OperationSlot::Ocr => &mut self.active_ocr_op,
            OperationSlot::Translation => &mut self.active_translation,
        };

        if cleaned_text.is_empty() || providers_snapshot.is_empty() {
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
        for provider in providers_snapshot {
            let attempt_id = AttemptId(1);
            let child_cancel = op_cancel.child_token();
            let provider_id = provider.id().to_string();

            spawn_provider_attempt(
                op_id,
                attempt_id,
                Arc::clone(&provider),
                translate_req.clone(),
                child_cancel.clone(),
                self.internal_tx.clone(),
            );

            provider_runs.insert(
                provider_id,
                ProviderRun {
                    translator: provider,
                    attempt_id,
                    cancel: child_cancel,
                    finished: false,
                },
            );
        }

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
    pub fn retry_provider(&mut self, request_id: RequestId, provider_id: &str) -> bool {
        let internal_tx = self.internal_tx.clone();
        let reject = |scheduler: &mut Self, reason: &str| {
            scheduler.commit(BackendEvent::ProviderFailed {
                request_id,
                provider_id: provider_id.to_string(),
                attempt_id: AttemptId(0),
                error: reason.to_string(),
            });
            false
        };

        let Some(latest_translator) = self
            .translators
            .iter()
            .find(|t| t.id() == provider_id)
            .cloned()
        else {
            return reject(self, "该翻译源已在最新设置中移除或禁用");
        };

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
            next_cancel,
            internal_tx,
        );
        true
    }

    /// Starts an OCR operation in its independent slot (cancelling only a prior OCR operation).
    /// When `mode == OcrMode::TranslateAndShow`, successful OCR transitions the SAME `RequestId`
    /// into the translation phase so stale OCR can never overwrite a newer user operation.
    pub fn start_ocr(
        &mut self,
        image: ImageData,
        crop: Option<Rect>,
        mode: OcrMode,
        language_hint_override: Option<String>,
        requested_engine_id: Option<String>,
        client_seq: u64,
    ) -> RequestId {
        self.cancel_ocr();
        let op_id = self.alloc_request_id();

        let resolved = if let Some(req_id) = requested_engine_id.as_deref() {
            self.ocr_engines.iter().find(|e| e.id == req_id).cloned()
        } else {
            let preferred_id = self.config.ocr.resolve_default_engine_id();
            preferred_id
                .and_then(|id| self.ocr_engines.iter().find(|e| e.id == id))
                .or_else(|| self.ocr_engines.first())
                .cloned()
        };

        let Some(built) = resolved else {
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
                error,
            });
            return op_id;
        };

        let engine_id = built.id.clone();
        let engine = built.engine;
        let lang_hint = language_hint_override.or(built.default_language_hint);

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
            phase: OperationPhase::Recognizing { mode, engine_id },
        });

        let internal_tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let mut guard = OcrPanicGuard::new(op_id, internal_tx.clone(), cancel.clone());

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

            match engine
                .recognize(&target_image, lang_hint.as_deref(), cancel.clone())
                .await
            {
                Ok(result) => {
                    guard.disarm();
                    let _ = internal_tx
                        .send(InternalEvent::OcrCompleted {
                            operation_id: op_id,
                            text: result.text,
                            latency_ms: result.latency_ms,
                        })
                        .await;
                }
                Err(err) if err.is_cancelled() => {
                    guard.disarm();
                    debug!(%op_id, "OCR request cancelled");
                }
                Err(err) => {
                    guard.disarm();
                    let _ = internal_tx
                        .send(InternalEvent::OcrFailed {
                            operation_id: op_id,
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
            InternalEvent::OcrCompleted {
                operation_id,
                text,
                latency_ms,
            } => {
                let Some(active) = self.active_ocr_op.as_ref() else {
                    return;
                };
                if active.id != operation_id || active.cancel.is_cancelled() {
                    return;
                }
                let OperationPhase::Recognizing { mode, ref engine_id } = active.phase else {
                    return;
                };
                let engine_id = engine_id.clone();

                let client_seq = active.client_seq;
                self.commit(BackendEvent::OcrCompleted {
                    request_id: operation_id,
                    client_seq,
                    engine_id,
                    text: text.clone(),
                    latency_ms,
                    mode,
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
                    );
                } else {
                    self.active_ocr_op = None;
                }
            }
            InternalEvent::OcrFailed {
                operation_id,
                error,
            } => {
                let Some(active) = self.active_ocr_op.as_mut() else {
                    return;
                };
                if active.id != operation_id || active.cancel.is_cancelled() {
                    return;
                }
                let OperationPhase::Recognizing { ref engine_id, .. } = active.phase else {
                    return;
                };
                let engine_id = engine_id.clone();
                let client_seq = active.client_seq;
                active.phase = OperationPhase::Failed;
                self.commit(BackendEvent::OcrFailed {
                    request_id: operation_id,
                    client_seq,
                    engine_id,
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
            } => {
                if !self.mark_attempt_finished(operation_id, &provider_id, attempt_id) {
                    return;
                }
                self.commit(BackendEvent::ProviderCompleted {
                    request_id: operation_id,
                    provider_id,
                    attempt_id,
                    full_text,
                    latency_ms,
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
                });
                if self.all_providers_finished(operation_id) {
                    self.commit(BackendEvent::TranslationFinished {
                        request_id: operation_id,
                    });
                }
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

type BuiltEngines = (Vec<Arc<dyn Translator>>, Vec<BuiltOcrEngine>);

fn build_runtime_engines(
    config: &AppConfig,
    system_ocr: Option<&Arc<dyn OcrEngine>>,
) -> CoreResult<BuiltEngines> {
    config.validate()?;
    let http = build_http_client(&config.network)?;
    let translators = config
        .translators
        .iter()
        .filter(|t| t.enabled)
        .map(|t| build_translator(t, http.clone()))
        .collect();

    // Only allow skipping `SystemNative` without an injected platform OCR backend;
    // explicit VLM / Mock configuration errors on enabled engines MUST surface and roll back updates.
    let mut ocr_engines = Vec::new();
    for entry in config.ocr.engines.iter().filter(|e| e.enabled) {
        if let Some(built) = build_ocr_engine(entry, http.clone(), system_ocr.cloned())? {
            ocr_engines.push(built);
        }
    }

    Ok((translators, ocr_engines))
}

fn spawn_provider_attempt(
    operation_id: RequestId,
    attempt_id: AttemptId,
    provider: Arc<dyn Translator>,
    req: TranslateRequest,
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
                error: "OCR task panicked unexpectedly".into(),
            };
            if self.internal_tx.try_send(ev).is_err() {
                let tx = self.internal_tx.clone();
                let op_id = self.operation_id;
                tokio::spawn(async move {
                    let _ = tx
                        .send(InternalEvent::OcrFailed {
                            operation_id: op_id,
                            error: "OCR task panicked unexpectedly".into(),
                        })
                        .await;
                });
            }
        }
    }
}
