use slex_core::CoreError;
use thiserror::Error;

/// Unified error type for `slex-platform`.
#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("operation '{0}' is not supported on this platform")]
    Unsupported(&'static str),

    #[error("OS permission denied: {0}")]
    PermissionDenied(String),

    #[error("screen capture failed: {0}")]
    CaptureFailed(String),

    #[error("native OCR failed: {0}")]
    OcrFailed(String),

    #[error("clipboard operation failed: {0}")]
    ClipboardFailed(String),

    #[error("selection capture failed: {0}")]
    SelectionFailed(String),

    #[error("auto-start operation failed: {0}")]
    AutoStartFailed(String),

    #[error(transparent)]
    Core(#[from] CoreError),
}

impl From<PlatformError> for CoreError {
    fn from(err: PlatformError) -> Self {
        Self::Platform(err.to_string())
    }
}

pub type PlatformResult<T> = Result<T, PlatformError>;
