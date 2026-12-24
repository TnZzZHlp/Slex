use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::cache::CacheStore;
use crate::config::AppConfig;
use crate::error::{CoreError, CoreResult};
use crate::ocr::OcrEngine;
use crate::protocol::{BackendCommand, BackendEvent};
use crate::scheduler::{CacheBackend, EventQueue, InternalEvent, Scheduler, WakeCallback};

const CMD_CHANNEL_CAPACITY: usize = 256;
const INTERNAL_CHANNEL_CAPACITY: usize = 2048;
const WORKER_RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Non-blocking handle held by the UI / App main thread.
///
/// All network, OCR, and scheduling work runs inside the dedicated `slex-backend` thread.
/// Shutdown uses a dedicated `CancellationToken` that is 100% immune to command queue saturation.
/// `Drop` NEVER blocks the UI thread — it only cancels the shutdown token.
pub struct BackendHandle {
    cmd_tx: mpsc::Sender<BackendCommand>,
    event_queue: Arc<EventQueue>,
    shutdown_token: CancellationToken,
    worker: Option<JoinHandle<()>>,
}

impl BackendHandle {
    /// Spawns the dedicated `slex-backend` async worker thread without a persistent disk cache.
    pub fn spawn(
        config: AppConfig,
        system_ocr: Option<Arc<dyn OcrEngine>>,
        wake: Option<WakeCallback>,
    ) -> CoreResult<Self> {
        Self::spawn_with_cache(config, system_ocr, None, wake)
    }

    /// Spawns the dedicated `slex-backend` async worker thread with an optional SQLite cache path.
    ///
    /// The database is opened inside the background worker thread so the UI thread never performs
    /// blocking disk I/O. If opening the cache database fails, a warning is logged and the backend
    /// degrades cleanly to running without cache rather than failing startup.
    pub fn spawn_with_cache(
        config: AppConfig,
        system_ocr: Option<Arc<dyn OcrEngine>>,
        cache_path: Option<PathBuf>,
        wake: Option<WakeCallback>,
    ) -> CoreResult<Self> {
        Self::spawn_inner(config, system_ocr, cache_path, None, None, wake)
    }

    /// Spawns the dedicated `slex-backend` async worker thread with an injected `CacheStore`.
    pub fn spawn_with_cache_store(
        config: AppConfig,
        system_ocr: Option<Arc<dyn OcrEngine>>,
        cache: Option<Arc<CacheStore>>,
        wake: Option<WakeCallback>,
    ) -> CoreResult<Self> {
        Self::spawn_inner(config, system_ocr, None, cache, None, wake)
    }

    /// Spawns the dedicated `slex-backend` async worker thread with cache explicitly marked
    /// unavailable (e.g. when `config.toml` failed to load and we must fail closed without
    /// faking `CacheCleared` or writing sensitive text to disk).
    pub fn spawn_with_cache_unavailable(
        config: AppConfig,
        system_ocr: Option<Arc<dyn OcrEngine>>,
        reason: String,
        wake: Option<WakeCallback>,
    ) -> CoreResult<Self> {
        Self::spawn_inner(config, system_ocr, None, None, Some(reason), wake)
    }

    fn spawn_inner(
        config: AppConfig,
        system_ocr: Option<Arc<dyn OcrEngine>>,
        cache_path: Option<PathBuf>,
        injected_cache: Option<Arc<CacheStore>>,
        unavailable_reason: Option<String>,
        wake: Option<WakeCallback>,
    ) -> CoreResult<Self> {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<BackendCommand>(CMD_CHANNEL_CAPACITY);
        let event_queue = EventQueue::new();
        let worker_events = Arc::clone(&event_queue);
        let shutdown_token = CancellationToken::new();
        let worker_shutdown = shutdown_token.clone();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<CoreResult<()>>();

        // Fail-closed: only derive a managed local models directory from an explicit private
        // config/cache directory; never fall back to a shared system temporary directory.
        let models_dir = cache_path
            .as_deref()
            .and_then(std::path::Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|parent| parent.join("models").join("paddleocr"));

        let worker = thread::Builder::new()
            .name("slex-backend".into())
            .spawn(move || {
                let cache = unavailable_reason.map_or_else(
                    || {
                        injected_cache.map_or_else(
                            || {
                                cache_path.map_or(CacheBackend::Unconfigured, |path| {
                                    match CacheStore::open(&path) {
                                        Ok(store) => CacheBackend::Ready(Arc::new(store)),
                                        Err(err) => {
                                            warn!(
                                                path = %path.display(),
                                                error = %err,
                                                "failed to open cache database; continuing without cache"
                                            );
                                            CacheBackend::InitFailed(err.to_string())
                                        }
                                    }
                                })
                            },
                            CacheBackend::Ready,
                        )
                    },
                    CacheBackend::InitFailed,
                );
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .thread_name("slex-worker")
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = init_tx.send(Err(CoreError::Io(e)));
                        return;
                    }
                };

                rt.block_on(async move {
                    let (internal_tx, mut internal_rx) =
                        mpsc::channel::<InternalEvent>(INTERNAL_CHANNEL_CAPACITY);

                    let mut scheduler = match Scheduler::new(
                        config,
                        system_ocr,
                        cache,
                        models_dir,
                        internal_tx,
                        Arc::clone(&worker_events),
                        wake,
                    ) {
                        Ok(s) => {
                            let _ = init_tx.send(Ok(()));
                            s
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };

                    info!("slex-backend actor loop started");
                    loop {
                        // Strict priority:
                        // 1. Out-of-band shutdown_token (immune to full cmd queue)
                        // 2. User commands (CancelCurrent / Shutdown / Translate / RunOcr)
                        // 3. Internal worker task events
                        tokio::select! {
                            biased;

                            () = worker_shutdown.cancelled() => {
                                scheduler.cancel_current();
                                scheduler.cancel_webdav_for_shutdown();
                                scheduler.cancel_paddle_ocr_download();
                                break;
                            }
                            maybe_cmd = cmd_rx.recv() => {
                                let Some(cmd) = maybe_cmd else {
                                    scheduler.cancel_current();
                                    scheduler.cancel_webdav_for_shutdown();
                                    break;
                                };
                                match cmd {
                                    BackendCommand::Translate {
                                        text,
                                        source,
                                        target,
                                        trigger,
                                        clean_options,
                                        client_seq,
                                    } => {
                                        scheduler.start_translation(
                                            text,
                                            &source,
                                            &target,
                                            trigger,
                                            clean_options.as_ref(),
                                            client_seq,
                                        );
                                    }
                                    BackendCommand::RetryProvider {
                                        request_id,
                                        provider_id,
                                        bypass_cache,
                                        retry_seq,
                                    } => {
                                        scheduler.retry_provider(
                                            request_id,
                                            &provider_id,
                                            bypass_cache,
                                            retry_seq,
                                        );
                                    }
                                    BackendCommand::CancelCurrent => {
                                        scheduler.cancel_current();
                                    }
                                    BackendCommand::CancelTranslation => {
                                        scheduler.cancel_translation();
                                    }
                                    BackendCommand::CancelOcr => {
                                        scheduler.cancel_ocr();
                                    }
                                    BackendCommand::RunOcr {
                                        image,
                                        crop,
                                        mode,
                                        language_hint,
                                        engine_id,
                                        client_seq,
                                        bypass_cache,
                                    } => {
                                        scheduler.start_ocr(
                                            image,
                                            crop,
                                            mode,
                                            language_hint,
                                            engine_id,
                                            client_seq,
                                            bypass_cache,
                                        );
                                    }
                                    BackendCommand::ClearCache => {
                                        scheduler.clear_cache();
                                    }
                                    BackendCommand::QueryCacheStats => {
                                        scheduler.query_cache_stats();
                                    }
                                    BackendCommand::UpdateConfig(new_cfg) => {
                                        scheduler.update_config(0, *new_cfg);
                                    }
                                    BackendCommand::UpdateConfigWithTx { tx_id, config } => {
                                        scheduler.update_config(tx_id, *config);
                                    }
                                    BackendCommand::WebDavTestConnection {
                                        request_id,
                                        webdav,
                                        network,
                                    } => {
                                        scheduler.start_webdav_test(request_id, *webdav, network);
                                    }
                                    BackendCommand::WebDavUpload {
                                        request_id,
                                        config,
                                        is_auto,
                                    } => {
                                        scheduler.start_webdav_upload(request_id, *config, is_auto);
                                    }
                                    BackendCommand::WebDavDownload {
                                        request_id,
                                        webdav,
                                        network,
                                        is_startup,
                                    } => {
                                        scheduler.start_webdav_download(
                                            request_id,
                                            *webdav,
                                            network,
                                            is_startup,
                                        );
                                    }
                                    BackendCommand::CancelWebDav => {
                                        scheduler.cancel_webdav();
                                    }
                                    BackendCommand::CancelPendingWebDavAutoUpload => {
                                        scheduler.cancel_pending_webdav_auto_upload();
                                    }
                                    BackendCommand::QueryPaddleOcrModelStatus => {
                                        scheduler.query_paddle_ocr_model_status();
                                    }
                                    BackendCommand::DownloadPaddleOcrModel {
                                        op_id,
                                        variant,
                                        source,
                                    } => {
                                        scheduler.start_paddle_ocr_download(op_id, variant, source);
                                    }
                                    BackendCommand::CancelPaddleOcrDownload => {
                                        scheduler.cancel_paddle_ocr_download();
                                    }
                                    BackendCommand::DeletePaddleOcrModel { op_id, variant } => {
                                        scheduler.delete_paddle_ocr_model(op_id, variant);
                                    }
                                    BackendCommand::Shutdown => {
                                        scheduler.cancel_current();
                                        scheduler.cancel_webdav_for_shutdown();
                                        scheduler.cancel_paddle_ocr_download();
                                        break;
                                    }
                                }
                            }
                            Some(internal) = internal_rx.recv() => {
                                scheduler.handle_internal_event(internal);
                            }
                        }
                    }

                    worker_events.close();
                    info!("slex-backend actor loop stopped");
                });

                // Bounded runtime teardown ensures a wedged blocking OS OCR call cannot hang exit.
                rt.shutdown_timeout(WORKER_RUNTIME_SHUTDOWN_TIMEOUT);
            })
            .map_err(CoreError::Io)?;

        init_rx.recv().map_err(|_| {
            CoreError::Platform("backend thread exited during initialization".into())
        })??;

        Ok(Self {
            cmd_tx,
            event_queue,
            shutdown_token,
            worker: Some(worker),
        })
    }

    /// Sends a command to the background worker without blocking the UI thread.
    pub fn send(&self, cmd: BackendCommand) -> CoreResult<()> {
        if matches!(cmd, BackendCommand::Shutdown) {
            self.request_shutdown();
            return Ok(());
        }
        self.cmd_tx.try_send(cmd).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => {
                CoreError::Platform("backend command queue is full".into())
            }
            mpsc::error::TrySendError::Closed(_) => {
                CoreError::Platform("backend command channel closed".into())
            }
        })
    }

    /// Non-blocking poll for the next `BackendEvent` (ideal for UI frame pumps).
    pub fn try_recv_event(&mut self) -> Option<BackendEvent> {
        self.event_queue.try_pop()
    }

    /// Drains all currently queued `BackendEvent`s without blocking.
    pub fn drain_events(&mut self) -> Vec<BackendEvent> {
        self.event_queue.drain()
    }

    /// Async receive helper (useful for tests and CLI runners).
    pub async fn recv_event(&mut self) -> Option<BackendEvent> {
        self.event_queue.pop_async().await
    }

    /// Infallible, non-blocking out-of-band shutdown signal (works even if cmd queue is full).
    pub fn request_shutdown(&self) {
        self.shutdown_token.cancel();
    }

    /// Requests shutdown and waits up to `timeout` for the worker thread to exit.
    /// Returns `true` if the worker thread finished within `timeout`.
    pub fn shutdown_and_wait(mut self, timeout: Duration) -> bool {
        self.request_shutdown();
        let Some(handle) = self.worker.take() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if handle.is_finished() {
            let _ = handle.join();
            true
        } else {
            false
        }
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        // Non-blocking & infallible: UI thread must never stall on Drop.
        self.request_shutdown();
    }
}
