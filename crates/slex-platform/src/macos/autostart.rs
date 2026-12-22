use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::autostart_helpers::{
    LaunchctlDisabledState, MACOS_LAUNCH_AGENT_LABEL, MAX_PLIST_BYTES,
    macos_launch_agent_plist_matches, parse_launchctl_disabled_state, read_plist_bounded,
    render_macos_launch_agent_plist, write_plist_atomic,
};
use crate::error::{PlatformError, PlatformResult};
use crate::traits::AutoStart;

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;
const O_NOFOLLOW_MACOS: i32 = 0x0100;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LAUNCHCTL_STDOUT_BYTES: usize = 512 * 1024;
const MAX_LAUNCHCTL_STDERR_BYTES: usize = 16 * 1024;

unsafe extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn getuid() -> u32;
}

static MACOS_AUTOSTART_LOCK: Mutex<()> = Mutex::new(());

pub struct MacAutoStart;

/// Bounded non-blocking `flock` guard protecting cross-process `LaunchAgent` reads and mutations.
struct FileLockGuard(File);

impl FileLockGuard {
    fn acquire(launch_agents_dir: &Path) -> PlatformResult<Self> {
        fs::create_dir_all(launch_agents_dir).map_err(|e| {
            PlatformError::AutoStartFailed(format!("failed to create LaunchAgents directory: {e}"))
        })?;
        let lock_path = launch_agents_dir.join(format!(".{MACOS_LAUNCH_AGENT_LABEL}.lock"));
        if let Ok(meta) = fs::symlink_metadata(&lock_path)
            && (meta.file_type().is_symlink() || !meta.file_type().is_file())
        {
            return Err(PlatformError::AutoStartFailed(
                "refusing to use non-regular LaunchAgent lock file".into(),
            ));
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(O_NOFOLLOW_MACOS)
            .open(&lock_path)
            .map_err(|e| {
                PlatformError::AutoStartFailed(format!("failed to open LaunchAgent lock file: {e}"))
            })?;
        let fd_meta = file.metadata().map_err(|e| {
            PlatformError::AutoStartFailed(format!("failed to inspect LaunchAgent lock file: {e}"))
        })?;
        if !fd_meta.is_file() {
            return Err(PlatformError::AutoStartFailed(
                "LaunchAgent lock file is not a regular file".into(),
            ));
        }

        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            // SAFETY: `file.as_raw_fd()` is a valid open regular file descriptor.
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc == 0 {
                return Ok(Self(file));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline {
                std::thread::sleep(LOCK_POLL_INTERVAL);
                continue;
            }
            return Err(PlatformError::AutoStartFailed(format!(
                "failed to lock LaunchAgent lock file within timeout: {err}"
            )));
        }
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open locked file descriptor.
        unsafe {
            let _ = flock(self.0.as_raw_fd(), LOCK_UN);
        }
    }
}

fn launch_agents_dir() -> PlatformResult<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        PlatformError::AutoStartFailed("HOME environment variable is not set".into())
    })?;
    Ok(PathBuf::from(home).join("Library").join("LaunchAgents"))
}

fn launch_agent_plist_path(dir: &Path) -> PathBuf {
    dir.join(format!("{MACOS_LAUNCH_AGENT_LABEL}.plist"))
}

fn current_exe_utf8() -> PlatformResult<String> {
    let exe = std::env::current_exe().map_err(|e| {
        PlatformError::AutoStartFailed(format!("failed to resolve current exe: {e}"))
    })?;
    exe.to_str()
        .map(str::to_string)
        .ok_or_else(|| PlatformError::AutoStartFailed("executable path is not valid UTF-8".into()))
}

fn gui_domain() -> String {
    // SAFETY: `getuid` has no preconditions and always succeeds.
    let uid = unsafe { getuid() };
    format!("gui/{uid}")
}

fn read_pipe_bounded<R: Read>(mut pipe: R, max_bytes: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    pipe.by_ref()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
        // Drain remaining bytes so the child process does not stall on a full pipe.
        let mut sink = [0u8; 4096];
        while pipe.read(&mut sink)? > 0 {}
    }
    Ok((buf, truncated))
}

/// Runs `/bin/launchctl` with a strict wall-clock timeout and bounded pipe reading that explicitly
/// propagates I/O errors, reader panics, and output truncation.
fn run_launchctl_with_timeout(args: &[&str]) -> PlatformResult<(bool, String, String)> {
    let mut child = Command::new("/bin/launchctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| PlatformError::AutoStartFailed(format!("failed to spawn launchctl: {e}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || -> std::io::Result<(Vec<u8>, bool)> {
        match stdout_pipe {
            Some(pipe) => read_pipe_bounded(pipe, MAX_LAUNCHCTL_STDOUT_BYTES),
            None => Ok((Vec::new(), false)),
        }
    });
    let stderr_reader = std::thread::spawn(move || -> std::io::Result<(Vec<u8>, bool)> {
        match stderr_pipe {
            Some(pipe) => read_pipe_bounded(pipe, MAX_LAUNCHCTL_STDERR_BYTES),
            None => Ok((Vec::new(), false)),
        }
    });

    let deadline = Instant::now() + LAUNCHCTL_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(LOCK_POLL_INTERVAL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(PlatformError::AutoStartFailed(
                    "launchctl timed out".into(),
                ));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(PlatformError::AutoStartFailed(format!(
                    "failed to wait on launchctl: {e}"
                )));
            }
        }
    };

    let (stdout_bytes, stdout_truncated) = stdout_reader
        .join()
        .map_err(|_| PlatformError::AutoStartFailed("launchctl stdout reader panicked".into()))?
        .map_err(|e| {
            PlatformError::AutoStartFailed(format!("failed to read launchctl stdout: {e}"))
        })?;
    if stdout_truncated {
        return Err(PlatformError::AutoStartFailed(format!(
            "launchctl stdout exceeded {MAX_LAUNCHCTL_STDOUT_BYTES} bytes"
        )));
    }
    let (stderr_bytes, stderr_truncated) = stderr_reader
        .join()
        .map_err(|_| PlatformError::AutoStartFailed("launchctl stderr reader panicked".into()))?
        .map_err(|e| {
            PlatformError::AutoStartFailed(format!("failed to read launchctl stderr: {e}"))
        })?;

    let stdout = String::from_utf8(stdout_bytes).map_err(|_| {
        PlatformError::AutoStartFailed("launchctl stdout is not valid UTF-8".into())
    })?;
    let mut stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    if stderr_truncated {
        stderr.push_str(" [stderr truncated]");
    }
    Ok((status.success(), stdout, stderr))
}

fn query_launchctl_disabled() -> PlatformResult<bool> {
    let domain = gui_domain();
    let (ok, stdout, stderr) = run_launchctl_with_timeout(&["print-disabled", &domain])?;
    if !ok {
        return Err(PlatformError::AutoStartFailed(format!(
            "launchctl print-disabled failed: {}",
            stderr.trim()
        )));
    }
    match parse_launchctl_disabled_state(&stdout, MACOS_LAUNCH_AGENT_LABEL) {
        LaunchctlDisabledState::Disabled => Ok(true),
        LaunchctlDisabledState::Enabled | LaunchctlDisabledState::NotFound => Ok(false),
        LaunchctlDisabledState::Unknown => Err(PlatformError::AutoStartFailed(
            "unrecognized launchctl disabled state for Slex".into(),
        )),
    }
}

fn enable_in_launchctl() -> PlatformResult<()> {
    let target = format!("{}/{MACOS_LAUNCH_AGENT_LABEL}", gui_domain());
    let (ok, _stdout, stderr) = run_launchctl_with_timeout(&["enable", &target])?;
    if !ok {
        return Err(PlatformError::AutoStartFailed(format!(
            "launchctl enable failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

/// Conditionally rolls back `path` only if its current content still matches `expected_written`,
/// preventing clobbering concurrent external modifications.
fn rollback_plist_conditional(
    path: &Path,
    original_plist: Option<&str>,
    expected_written: &str,
) -> PlatformResult<()> {
    let current = read_plist_bounded(path, MAX_PLIST_BYTES)?;
    if current.as_deref() != Some(expected_written) {
        return Err(PlatformError::AutoStartFailed(
            "LaunchAgent plist was modified externally before rollback".into(),
        ));
    }
    match original_plist {
        Some(orig) => write_plist_atomic(path, orig.as_bytes()),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(PlatformError::AutoStartFailed(format!(
                "failed to remove newly written LaunchAgent plist during rollback: {e}"
            ))),
        },
    }
}

impl AutoStart for MacAutoStart {
    fn is_supported(&self) -> bool {
        true
    }

    fn is_enabled(&self) -> PlatformResult<bool> {
        let _thread_guard = MACOS_AUTOSTART_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = launch_agents_dir()?;
        let _proc_guard = FileLockGuard::acquire(&dir)?;
        let path = launch_agent_plist_path(&dir);
        let exe_str = current_exe_utf8()?;
        let Some(content) = read_plist_bounded(&path, MAX_PLIST_BYTES)? else {
            return Ok(false);
        };
        if !macos_launch_agent_plist_matches(&content, MACOS_LAUNCH_AGENT_LABEL, &exe_str) {
            return Ok(false);
        }
        Ok(!query_launchctl_disabled()?)
    }

    fn set_enabled(&self, enabled: bool) -> PlatformResult<()> {
        let _thread_guard = MACOS_AUTOSTART_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = launch_agents_dir()?;
        let _proc_guard = FileLockGuard::acquire(&dir)?;
        let path = launch_agent_plist_path(&dir);
        let exe_str = current_exe_utf8()?;

        if enabled {
            let original_plist = read_plist_bounded(&path, MAX_PLIST_BYTES)?;
            let plist = render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, &exe_str)?;
            write_plist_atomic(&path, plist.as_bytes())?;
            if let Err(err) = enable_in_launchctl() {
                return match rollback_plist_conditional(&path, original_plist.as_deref(), &plist) {
                    Ok(()) => Err(err),
                    Err(rb_err) => Err(PlatformError::AutoStartFailed(format!(
                        "{err}; rollback skipped/failed: {rb_err}"
                    ))),
                };
            }
            Ok(())
        } else {
            let Some(content) = read_plist_bounded(&path, MAX_PLIST_BYTES)? else {
                return Ok(());
            };
            if !macos_launch_agent_plist_matches(&content, MACOS_LAUNCH_AGENT_LABEL, &exe_str) {
                return Ok(());
            }
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(PlatformError::AutoStartFailed(format!(
                    "failed to remove LaunchAgent plist: {e}"
                ))),
            }
        }
    }
}
