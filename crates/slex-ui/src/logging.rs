use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use slex_core::LogLevel;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, Registry, reload};

/// Maximum size per log file before rotation (5 MiB).
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Number of rotated backup files retained (`slex.log.1` .. `slex.log.5`).
pub const MAX_ROTATED_FILES: usize = 5;

static RELOAD_HANDLE: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

/// Resolves `<data_dir>/logs` from the active `config.toml` path.
#[must_use]
pub fn default_log_dir(config_path: &Path) -> PathBuf {
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base.join("logs")
}

/// Initializes global `tracing` logging into `<data_dir>/logs/slex.log` with size-based rotation
/// and runtime-reloadable log levels.
pub fn init_logging(config_path: &Path, initial_level: LogLevel) {
    let log_dir = default_log_dir(config_path);
    let filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| EnvFilter::try_new(s).ok())
        .unwrap_or_else(|| build_env_filter(initial_level));

    let (filter_layer, handle) = reload::Layer::new(filter);
    let _ = RELOAD_HANDLE.set(handle);

    if let Ok(writer) =
        RotatingFileWriter::new(log_dir, "slex.log", MAX_LOG_FILE_BYTES, MAX_ROTATED_FILES)
    {
        let fmt_layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(true)
            .with_writer(writer);
        let _ = tracing_subscriber::registry()
            .with(filter_layer)
            .with(fmt_layer)
            .try_init();
    } else {
        // Fall back to stderr if the log directory is not writable (e.g. restricted sandbox).
        let fmt_layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(true);
        let _ = tracing_subscriber::registry()
            .with(filter_layer)
            .with(fmt_layer)
            .try_init();
    }
}

/// Dynamically updates the active log level at runtime without restarting the app.
pub fn set_log_level(level: LogLevel) {
    if let Some(handle) = RELOAD_HANDLE.get() {
        let _ = handle.reload(build_env_filter(level));
    }
}

#[must_use]
pub fn build_env_filter(level: LogLevel) -> EnvFilter {
    EnvFilter::try_new(level.as_filter_str()).unwrap_or_else(|_| EnvFilter::new("info"))
}

struct RotatingState {
    dir: PathBuf,
    base_name: String,
    max_bytes: u64,
    max_files: usize,
    current_size: u64,
    file: Option<File>,
}

impl RotatingState {
    fn active_path(&self) -> PathBuf {
        self.dir.join(&self.base_name)
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.{index}", self.base_name))
    }

    fn ensure_open(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            fs::create_dir_all(&self.dir)?;
            let path = self.active_path();
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            self.current_size = file.metadata().map_or(0, |m| m.len());
            self.file = Some(file);
        }
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file handle missing"))
    }

    fn rotate(&mut self) {
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
        }
        if self.max_files == 0 {
            let _ = fs::remove_file(self.active_path());
            self.current_size = 0;
            return;
        }

        let oldest = self.rotated_path(self.max_files);
        if oldest.exists() {
            let _ = fs::remove_file(&oldest);
        }
        for idx in (1..self.max_files).rev() {
            let src = self.rotated_path(idx);
            let dst = self.rotated_path(idx + 1);
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        let active = self.active_path();
        if active.exists() {
            let _ = fs::rename(&active, self.rotated_path(1));
        }
        self.current_size = 0;
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        let incoming = buf.len() as u64;
        if self.current_size > 0 && self.current_size.saturating_add(incoming) > self.max_bytes {
            self.rotate();
        }
        let file = self.ensure_open()?;
        let written = file.write(buf)?;
        self.current_size = self.current_size.saturating_add(written as u64);
        Ok(written)
    }

    fn flush_file(&mut self) -> io::Result<()> {
        if let Some(f) = &mut self.file {
            f.flush()?;
        }
        Ok(())
    }
}

/// Thread-safe size-rotating file writer compatible with `tracing_subscriber::fmt::MakeWriter`.
#[derive(Clone)]
pub struct RotatingFileWriter {
    state: Arc<Mutex<RotatingState>>,
}

impl RotatingFileWriter {
    pub fn new(
        dir: PathBuf,
        base_name: impl Into<String>,
        max_bytes: u64,
        max_files: usize,
    ) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let mut st = RotatingState {
            dir,
            base_name: base_name.into(),
            max_bytes: max_bytes.max(1024),
            max_files,
            current_size: 0,
            file: None,
        };
        let _ = st.ensure_open()?;
        Ok(Self {
            state: Arc::new(Mutex::new(st)),
        })
    }
}

pub struct RotatingGuard {
    state: Arc<Mutex<RotatingState>>,
}

impl Write for RotatingGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.write_bytes(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.flush_file()
    }
}

impl<'a> MakeWriter<'a> for RotatingFileWriter {
    type Writer = RotatingGuard;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingGuard {
            state: Arc::clone(&self.state),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn rotating_writer_rolls_files_and_caps_archive_count() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("slex-log-rotate-test-{nanos}"));
        let writer = RotatingFileWriter::new(dir.clone(), "slex.log", 1024, 3).unwrap();

        let chunk = vec![b'A'; 600];
        for _ in 0..8 {
            let mut g = writer.make_writer();
            g.write_all(&chunk).unwrap();
            g.flush().unwrap();
        }

        assert!(dir.join("slex.log").exists());
        assert!(dir.join("slex.log.1").exists());
        assert!(dir.join("slex.log.2").exists());
        assert!(dir.join("slex.log.3").exists());
        assert!(
            !dir.join("slex.log.4").exists(),
            "rotated archive count must be capped at max_files"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
