use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::PCWSTR;

use crate::autostart_helpers::{
    WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME, WINDOWS_STARTUP_APPROVED_SUBKEY,
    format_windows_run_command, parse_windows_startup_approved_enabled,
    windows_run_command_matches_exe,
};
use crate::error::{PlatformError, PlatformResult};
use crate::traits::AutoStart;

const MAX_RUN_VALUE_BYTES: usize = 4096;
const MAX_STARTUP_APPROVED_BYTES: usize = 64;
const MAX_REG_QUERY_RETRIES: usize = 4;
const MAX_EXPAND_UTF16_LEN: usize = MAX_RUN_VALUE_BYTES / 2;
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub struct WindowsAutoStart;

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was obtained from `RegOpenKeyExW` or `RegCreateKeyExW` and is closed once.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Per-user cross-session exclusive file lock (`share_mode(0)`) stored under `%LOCALAPPDATA%\Slex`.
///
/// Unlike `Local\` named mutexes, a file under the user's profile synchronizes all login sessions
/// (console + RDP) for that user without requiring `SeCreateGlobalPrivilege`, and the Windows
/// kernel automatically releases the lock if a process terminates unexpectedly.
struct PerUserFileLock(#[allow(dead_code)] File);

impl PerUserFileLock {
    fn acquire() -> PlatformResult<Self> {
        let base_dir = std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("Slex");
        fs::create_dir_all(&base_dir).map_err(|e| {
            PlatformError::AutoStartFailed(format!("failed to create auto-start lock dir: {e}"))
        })?;
        let lock_path = base_dir.join(".autostart.lock");
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(&lock_path)
            {
                Ok(file) => return Ok(Self(file)),
                Err(e)
                    if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0.cast_signed())
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(LOCK_POLL_INTERVAL);
                }
                Err(e) => {
                    return Err(PlatformError::AutoStartFailed(format!(
                        "failed to acquire per-user auto-start lock: {e}"
                    )));
                }
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_hkcu_key(subkey: &str, access: REG_SAM_FLAGS) -> PlatformResult<Option<RegKeyGuard>> {
    let subkey_w = to_wide_null(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `subkey_w` is NUL-terminated UTF-16 and `hkey` is a valid out pointer.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            0,
            access,
            &raw mut hkey,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(Some(RegKeyGuard(hkey)))
    } else if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        Ok(None)
    } else {
        Err(PlatformError::AutoStartFailed(format!(
            "RegOpenKeyExW({subkey}) failed with code {}",
            status.0
        )))
    }
}

fn create_hkcu_key(subkey: &str) -> PlatformResult<RegKeyGuard> {
    let subkey_w = to_wide_null(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `subkey_w` is NUL-terminated UTF-16 and `hkey` is a valid out pointer.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &raw mut hkey,
            None,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(RegKeyGuard(hkey))
    } else {
        Err(PlatformError::AutoStartFailed(format!(
            "RegCreateKeyExW({subkey}) failed with code {}",
            status.0
        )))
    }
}

fn query_reg_value(
    key: HKEY,
    value_name: &str,
    max_bytes: usize,
) -> PlatformResult<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
    let name_w = to_wide_null(value_name);
    for _ in 0..MAX_REG_QUERY_RETRIES {
        let mut reg_type = REG_VALUE_TYPE::default();
        let mut byte_len = 0u32;
        // SAFETY: Querying value size with `lpdata = None` is valid per Win32 API contract.
        let probe = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&raw mut reg_type),
                None,
                Some(&raw mut byte_len),
            )
        };
        if probe == ERROR_FILE_NOT_FOUND || probe == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if probe != ERROR_SUCCESS && probe != ERROR_MORE_DATA {
            return Err(PlatformError::AutoStartFailed(format!(
                "RegQueryValueExW({value_name}) probe failed with code {}",
                probe.0
            )));
        }

        let probed_len = usize::try_from(byte_len).unwrap_or(usize::MAX);
        if probed_len > max_bytes {
            return Err(PlatformError::AutoStartFailed(format!(
                "registry value '{value_name}' exceeds maximum expected size ({probed_len} > {max_bytes} bytes)"
            )));
        }
        if probed_len == 0 {
            return Ok(Some((reg_type, Vec::new())));
        }

        let mut buf = vec![0u8; probed_len];
        let mut actual_len = byte_len;
        // SAFETY: `buf` has capacity `actual_len` bytes and `name_w` is NUL-terminated UTF-16.
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&raw mut reg_type),
                Some(buf.as_mut_ptr()),
                Some(&raw mut actual_len),
            )
        };
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        if status == ERROR_MORE_DATA {
            continue;
        }
        if status != ERROR_SUCCESS {
            return Err(PlatformError::AutoStartFailed(format!(
                "RegQueryValueExW({value_name}) read failed with code {}",
                status.0
            )));
        }
        buf.truncate(usize::try_from(actual_len).unwrap_or(buf.len()));
        return Ok(Some((reg_type, buf)));
    }

    Err(PlatformError::AutoStartFailed(format!(
        "RegQueryValueExW({value_name}) kept growing across retries"
    )))
}

fn snapshot_hkcu_value(
    subkey: &str,
    value_name: &str,
    max_bytes: usize,
) -> PlatformResult<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
    let Some(key) = open_hkcu_key(subkey, KEY_QUERY_VALUE)? else {
        return Ok(None);
    };
    query_reg_value(key.0, value_name, max_bytes)
}

fn write_hkcu_value(
    subkey: &str,
    value_name: &str,
    reg_type: REG_VALUE_TYPE,
    data: &[u8],
) -> PlatformResult<()> {
    let key = create_hkcu_key(subkey)?;
    let name_w = to_wide_null(value_name);
    // SAFETY: `key.0` is open for `KEY_SET_VALUE`, `name_w` is NUL-terminated UTF-16,
    // and `data` matches `reg_type`.
    let status = unsafe { RegSetValueExW(key.0, PCWSTR(name_w.as_ptr()), 0, reg_type, Some(data)) };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(PlatformError::AutoStartFailed(format!(
            "RegSetValueExW({subkey}\\{value_name}) failed with code {}",
            status.0
        )))
    }
}

fn delete_hkcu_value(subkey: &str, value_name: &str) -> PlatformResult<()> {
    let Some(key) = open_hkcu_key(subkey, KEY_SET_VALUE)? else {
        return Ok(());
    };
    let name_w = to_wide_null(value_name);
    // SAFETY: `key.0` is an open HKCU key with `KEY_SET_VALUE` and `name_w` is NUL-terminated.
    let status: WIN32_ERROR = unsafe { RegDeleteValueW(key.0, PCWSTR(name_w.as_ptr())) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        Ok(())
    } else {
        Err(PlatformError::AutoStartFailed(format!(
            "RegDeleteValueW({subkey}\\{value_name}) failed with code {}",
            status.0
        )))
    }
}

fn decode_utf16_reg_string(bytes: &[u8]) -> String {
    let (chunks, _) = bytes.as_chunks::<2>();
    let words: Vec<u16> = chunks
        .iter()
        .map(|&chunk| u16::from_le_bytes(chunk))
        .take_while(|&w| w != 0)
        .collect();
    String::from_utf16_lossy(&words)
}

fn expand_env_vars(raw: &str) -> PlatformResult<String> {
    let src_w = to_wide_null(raw);
    for _ in 0..MAX_REG_QUERY_RETRIES {
        // SAFETY: Querying required length with `None` destination buffer is valid per Win32 docs.
        let needed = unsafe { ExpandEnvironmentStringsW(PCWSTR(src_w.as_ptr()), None) };
        if needed == 0 {
            return Err(PlatformError::AutoStartFailed(
                "ExpandEnvironmentStringsW failed".into(),
            ));
        }
        let needed_usize = usize::try_from(needed).unwrap_or(usize::MAX);
        if needed_usize > MAX_EXPAND_UTF16_LEN {
            return Err(PlatformError::AutoStartFailed(format!(
                "expanded environment string exceeds limit ({needed_usize} UTF-16 units)"
            )));
        }
        let mut dst = vec![0u16; needed_usize];
        // SAFETY: `dst` has length `needed_usize` UTF-16 code units.
        let written = unsafe { ExpandEnvironmentStringsW(PCWSTR(src_w.as_ptr()), Some(&mut dst)) };
        if written == 0 {
            return Err(PlatformError::AutoStartFailed(
                "ExpandEnvironmentStringsW write failed".into(),
            ));
        }
        let written_usize = usize::try_from(written).unwrap_or(usize::MAX);
        if written_usize > dst.len() {
            continue;
        }
        let valid_slice = &dst[..written_usize];
        let len = valid_slice
            .iter()
            .position(|&w| w == 0)
            .unwrap_or(valid_slice.len());
        return Ok(String::from_utf16_lossy(&valid_slice[..len]));
    }
    Err(PlatformError::AutoStartFailed(
        "ExpandEnvironmentStringsW buffer size kept growing across retries".into(),
    ))
}

fn decode_run_command(reg_type: REG_VALUE_TYPE, raw_bytes: &[u8]) -> PlatformResult<Option<String>> {
    if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
        return Ok(None);
    }
    let decoded = decode_utf16_reg_string(raw_bytes);
    if decoded.trim().is_empty() {
        return Ok(None);
    }
    if reg_type == REG_EXPAND_SZ {
        Ok(Some(expand_env_vars(&decoded)?))
    } else {
        Ok(Some(decoded))
    }
}

fn read_run_command() -> PlatformResult<Option<String>> {
    let Some((reg_type, raw_bytes)) =
        snapshot_hkcu_value(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME, MAX_RUN_VALUE_BYTES)?
    else {
        return Ok(None);
    };
    decode_run_command(reg_type, &raw_bytes)
}

fn rollback_autostart_transaction(
    orig_run: Option<&(REG_VALUE_TYPE, Vec<u8>)>,
    expected_written_run: &(REG_VALUE_TYPE, Vec<u8>),
    orig_approved: Option<&(REG_VALUE_TYPE, Vec<u8>)>,
    approved_deleted: bool,
) -> PlatformResult<()> {
    let mut errors = Vec::new();

    // Only roll back Run if the current value still matches what we just wrote.
    match snapshot_hkcu_value(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME, MAX_RUN_VALUE_BYTES) {
        Ok(current_run) if current_run.as_ref() == Some(expected_written_run) => {
            let res = match orig_run {
                Some((orig_type, orig_bytes)) => write_hkcu_value(
                    WINDOWS_RUN_SUBKEY,
                    WINDOWS_RUN_VALUE_NAME,
                    *orig_type,
                    orig_bytes,
                ),
                None => delete_hkcu_value(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME),
            };
            if let Err(e) = res {
                errors.push(format!("Run rollback: {e}"));
            }
        }
        Ok(_) => {}
        Err(e) => errors.push(format!("Run rollback inspect: {e}")),
    }

    // Restore StartupApproved if we deleted a pre-existing value and no external writer recreated it.
    if approved_deleted
        && let Some((orig_type, orig_bytes)) = orig_approved
    {
        match snapshot_hkcu_value(
            WINDOWS_STARTUP_APPROVED_SUBKEY,
            WINDOWS_RUN_VALUE_NAME,
            MAX_STARTUP_APPROVED_BYTES,
        ) {
            Ok(None) => {
                if let Err(e) = write_hkcu_value(
                    WINDOWS_STARTUP_APPROVED_SUBKEY,
                    WINDOWS_RUN_VALUE_NAME,
                    *orig_type,
                    orig_bytes,
                ) {
                    errors.push(format!("StartupApproved rollback: {e}"));
                }
            }
            Ok(Some(_)) => {}
            Err(e) => errors.push(format!("StartupApproved rollback inspect: {e}")),
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(PlatformError::AutoStartFailed(errors.join("; ")))
    }
}

fn query_startup_approved_enabled() -> PlatformResult<bool> {
    let Some((approved_type, approved_bytes)) = snapshot_hkcu_value(
        WINDOWS_STARTUP_APPROVED_SUBKEY,
        WINDOWS_RUN_VALUE_NAME,
        MAX_STARTUP_APPROVED_BYTES,
    )?
    else {
        return Ok(true);
    };
    if approved_type != REG_BINARY {
        return Err(PlatformError::AutoStartFailed(format!(
            "unexpected StartupApproved registry value type ({})",
            approved_type.0
        )));
    }
    parse_windows_startup_approved_enabled(&approved_bytes).ok_or_else(|| {
        PlatformError::AutoStartFailed(
            "StartupApproved registry value has invalid length or unrecognized status code".into(),
        )
    })
}

fn current_exe_utf8() -> PlatformResult<String> {
    let exe = std::env::current_exe().map_err(|e| {
        PlatformError::AutoStartFailed(format!("failed to resolve current exe: {e}"))
    })?;
    exe.to_str()
        .map(str::to_string)
        .ok_or_else(|| PlatformError::AutoStartFailed("executable path is not valid UTF-8".into()))
}

fn is_enabled_unlocked(current_exe: &str) -> PlatformResult<bool> {
    let Some(command) = read_run_command()? else {
        return Ok(false);
    };
    if !windows_run_command_matches_exe(&command, current_exe) {
        return Ok(false);
    }
    query_startup_approved_enabled()
}

fn disable_for_exe_unlocked(target_exe: &str) -> PlatformResult<()> {
    let Some(orig_run) =
        snapshot_hkcu_value(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME, MAX_RUN_VALUE_BYTES)?
    else {
        return Ok(());
    };
    let existing_cmd = decode_run_command(orig_run.0, &orig_run.1)?;
    let matches_target = existing_cmd
        .as_deref()
        .is_some_and(|cmd| windows_run_command_matches_exe(cmd, target_exe));
    if !matches_target {
        return Ok(());
    }
    delete_hkcu_value(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME)?;
    if let Err(err) = delete_hkcu_value(WINDOWS_STARTUP_APPROVED_SUBKEY, WINDOWS_RUN_VALUE_NAME) {
        // Restore the original Run value if no external writer recreated it so disable never
        // leaves a half-committed state that blocks subsequent retries.
        let rb_res = match snapshot_hkcu_value(
            WINDOWS_RUN_SUBKEY,
            WINDOWS_RUN_VALUE_NAME,
            MAX_RUN_VALUE_BYTES,
        ) {
            Ok(None) => write_hkcu_value(
                WINDOWS_RUN_SUBKEY,
                WINDOWS_RUN_VALUE_NAME,
                orig_run.0,
                &orig_run.1,
            ),
            Ok(Some(_)) => Ok(()),
            Err(e) => Err(e),
        };
        return match rb_res {
            Ok(()) => Err(err),
            Err(rb_err) => Err(PlatformError::AutoStartFailed(format!(
                "{err}; Run rollback also failed: {rb_err}"
            ))),
        };
    }
    Ok(())
}

/// Removes the `HKCU\...\Run\Slex` entry only if it points to `target_exe`,
/// serialized across all sessions for the current user via a per-user exclusive lock file.
pub fn disable_for_exe(target_exe: &Path) -> PlatformResult<()> {
    let _lock = PerUserFileLock::acquire()?;
    let exe_str = target_exe.to_str().ok_or_else(|| {
        PlatformError::AutoStartFailed("executable path is not valid UTF-8".into())
    })?;
    disable_for_exe_unlocked(exe_str)
}

impl AutoStart for WindowsAutoStart {
    fn is_supported(&self) -> bool {
        true
    }

    fn is_enabled(&self) -> PlatformResult<bool> {
        let _lock = PerUserFileLock::acquire()?;
        let current_exe = current_exe_utf8()?;
        is_enabled_unlocked(&current_exe)
    }

    fn set_enabled(&self, enabled: bool) -> PlatformResult<()> {
        let _lock = PerUserFileLock::acquire()?;
        let current_exe = current_exe_utf8()?;
        if !enabled {
            return disable_for_exe_unlocked(&current_exe);
        }

        // Snapshot both Run and StartupApproved before mutating so any failure restores the
        // entire auto-start state losslessly.
        let orig_run =
            snapshot_hkcu_value(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE_NAME, MAX_RUN_VALUE_BYTES)?;
        let orig_approved = snapshot_hkcu_value(
            WINDOWS_STARTUP_APPROVED_SUBKEY,
            WINDOWS_RUN_VALUE_NAME,
            MAX_STARTUP_APPROVED_BYTES,
        )?;

        let command = format_windows_run_command(&current_exe)?;
        let wide_bytes: Vec<u8> = to_wide_null(&command)
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let written_run = (REG_SZ, wide_bytes);

        write_hkcu_value(
            WINDOWS_RUN_SUBKEY,
            WINDOWS_RUN_VALUE_NAME,
            written_run.0,
            &written_run.1,
        )?;

        if let Err(err) = delete_hkcu_value(WINDOWS_STARTUP_APPROVED_SUBKEY, WINDOWS_RUN_VALUE_NAME)
        {
            return match rollback_autostart_transaction(
                orig_run.as_ref(),
                &written_run,
                orig_approved.as_ref(),
                false,
            ) {
                Ok(()) => Err(err),
                Err(rb_err) => Err(PlatformError::AutoStartFailed(format!(
                    "{err}; rollback also failed: {rb_err}"
                ))),
            };
        }

        match is_enabled_unlocked(&current_exe) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let err = PlatformError::AutoStartFailed(
                    "auto-start entry did not verify as enabled after write".into(),
                );
                match rollback_autostart_transaction(
                    orig_run.as_ref(),
                    &written_run,
                    orig_approved.as_ref(),
                    true,
                ) {
                    Ok(()) => Err(err),
                    Err(rb_err) => Err(PlatformError::AutoStartFailed(format!(
                        "{err}; rollback also failed: {rb_err}"
                    ))),
                }
            }
            Err(err) => match rollback_autostart_transaction(
                orig_run.as_ref(),
                &written_run,
                orig_approved.as_ref(),
                true,
            ) {
                Ok(()) => Err(err),
                Err(rb_err) => Err(PlatformError::AutoStartFailed(format!(
                    "{err}; rollback also failed: {rb_err}"
                ))),
            },
        }
    }
}
