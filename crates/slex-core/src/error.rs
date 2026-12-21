use thiserror::Error;

/// Unified error type for `slex-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("request was cancelled")]
    Cancelled,

    #[error("request timed out after {0}ms")]
    Timeout(u64),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("network error: {0}")]
    Network(String),

    #[error("http status {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("provider '{provider}' failed: {message}")]
    Provider { provider: String, message: String },

    #[error("invalid image data: {0}")]
    InvalidImage(String),

    #[error("ocr failed: {0}")]
    Ocr(String),

    #[error("platform error: {0}")]
    Platform(String),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("cache error: {0}")]
    Cache(String),

    #[error("webdav sync error: {0}")]
    WebDav(String),
}

impl CoreError {
    /// Returns `true` if this error represents an intentional cancellation.
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

pub type CoreResult<T> = Result<T, CoreError>;
