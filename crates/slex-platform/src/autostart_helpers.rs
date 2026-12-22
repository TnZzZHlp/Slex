use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{PlatformError, PlatformResult};

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_STARTUP_APPROVED_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_RUN_VALUE_NAME: &str = "Slex";

/// Documented maximum command length (in UTF-16 code units) for Windows `Run` registry values.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_RUN_MAX_UTF16_LEN: usize = 260;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MACOS_LAUNCH_AGENT_LABEL: &str = "io.github.tnzzzhlp.slex";

/// Maximum `LaunchAgent` plist file size read synchronously (64 KiB).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MAX_PLIST_BYTES: usize = 64 * 1024;

/// Maximum nesting depth allowed when parsing XML plist containers to prevent stack overflow.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MAX_PLIST_DEPTH: usize = 32;

static PLIST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Parsed state of a service label in `launchctl print-disabled` output.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchctlDisabledState {
    Disabled,
    Enabled,
    NotFound,
    Unknown,
}

/// Normalizes a Windows executable path for registry storage and comparison.
///
/// Unifies `/` to `\` first so slash variants cannot bypass device-namespace checks.
/// Safely converts `\\?\C:\...` to `C:\...` and case-insensitive `\\?\UNC\server\share` to
/// `\\server\share`, while rejecting device/volume GUID paths (e.g. `\\?\Volume{...}\...`,
/// `\\.\...`) whose semantics would be corrupted by naive prefix stripping.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn normalize_windows_exe_path(raw_exe: &str) -> PlatformResult<String> {
    let trimmed = raw_exe.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::AutoStartFailed(
            "executable path is empty".into(),
        ));
    }
    if trimmed
        .chars()
        .any(|c| c == '"' || c == '\0' || c == '\r' || c == '\n' || c.is_control())
    {
        return Err(PlatformError::AutoStartFailed(
            "executable path contains invalid characters".into(),
        ));
    }

    // Normalize slashes first so `//./...` and `//?/Volume{...}` cannot bypass namespace checks.
    let unified = trimmed.replace('/', r"\");

    if unified.starts_with(r"\\.\") {
        return Err(PlatformError::AutoStartFailed(
            "unsupported Windows device path for auto-start".into(),
        ));
    }

    if let Some(rest) = unified.strip_prefix(r"\\?\") {
        // Safe UTF-8 boundary check before inspecting ASCII `UNC\` prefix (avoids panic on
        // paths like `\\?\C:\中文\slex-ui.exe` where byte index 4 splits a multibyte char).
        if rest
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"UNC\"))
        {
            let unc_tail = &rest[4..];
            if unc_tail.is_empty() || unc_tail.starts_with('\\') {
                return Err(PlatformError::AutoStartFailed(
                    "extended UNC path is invalid".into(),
                ));
            }
            return Ok(format!(r"\\{unc_tail}"));
        }
        // Standard extended drive path `\\?\C:\...` -> `C:\...`
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            return Ok(rest.to_string());
        }
        return Err(PlatformError::AutoStartFailed(
            "unsupported Windows extended device path for auto-start".into(),
        ));
    }

    Ok(unified)
}

/// Formats an executable path into a quoted Windows `Run` registry command string and validates
/// that the resulting UTF-16 command fits within the 260-unit `Run` limit.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn format_windows_run_command(raw_exe: &str) -> PlatformResult<String> {
    let cleaned = normalize_windows_exe_path(raw_exe)?;
    let command = format!("\"{cleaned}\"");
    let utf16_len = command.encode_utf16().count();
    if utf16_len > WINDOWS_RUN_MAX_UTF16_LEN {
        return Err(PlatformError::AutoStartFailed(format!(
            "executable path command length ({utf16_len} UTF-16 units) exceeds Windows Run limit ({WINDOWS_RUN_MAX_UTF16_LEN})"
        )));
    }
    Ok(command)
}

/// Extracts the executable path token from a Windows `Run` registry command string.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn extract_windows_run_exe(command: &str) -> Option<&str> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end = after_quote.find('"')?;
        let exe = after_quote[..end].trim();
        return (!exe.is_empty()).then_some(exe);
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(pos) = lower.find(".exe") {
        let end = pos + 4;
        if end == trimmed.len()
            || trimmed
                .as_bytes()
                .get(end)
                .is_some_and(u8::is_ascii_whitespace)
        {
            return Some(&trimmed[..end]);
        }
    }
    Some(trimmed)
}

/// Compares two Windows paths using ordinal 1:1 case-folding semantics matching NTFS `UpCase`
/// (folds ASCII and 1:1 Unicode case pairs such as `É`/`é`, while never expanding multi-char
/// mappings such as `ß` -> `SS` so `Straße` and `Strasse` remain distinct).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_path_eq_ignore_case(a: &str, b: &str) -> bool {
    let mut ia = a.chars();
    let mut ib = b.chars();
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return true,
            (Some(ca), Some(cb)) => {
                if ca == cb {
                    continue;
                }
                let mut ua = ca.to_uppercase();
                let mut ub = cb.to_uppercase();
                let (Some(fa), None) = (ua.next(), ua.next()) else {
                    return false;
                };
                let (Some(fb), None) = (ub.next(), ub.next()) else {
                    return false;
                };
                if fa != fb {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Checks whether a Windows `Run` registry command points to `target_exe` under Windows NTFS
/// ordinal case-insensitive path semantics.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn windows_run_command_matches_exe(command: &str, target_exe: &str) -> bool {
    let Some(cmd_exe) = extract_windows_run_exe(command) else {
        return false;
    };
    let Ok(norm_cmd) = normalize_windows_exe_path(cmd_exe) else {
        return false;
    };
    let Ok(norm_target) = normalize_windows_exe_path(target_exe) else {
        return false;
    };
    windows_path_eq_ignore_case(&norm_cmd, &norm_target)
}

/// Evaluates whether a Windows `StartupApproved\Run` `REG_BINARY` value marks the entry as enabled.
///
/// Windows 10/11 Task Manager writes a 12-byte `REG_BINARY` structure (4-byte status DWORD +
/// 8-byte FILETIME):
/// - Enabled status byte: `0x00`, `0x02`, `0x06` (with bytes 1..4 == `[0, 0, 0]`)
/// - Disabled status byte: `0x01`, `0x03`, `0x07` (with bytes 1..4 == `[0, 0, 0]`)
///
/// Returns `None` for truncated, oversized, or unrecognized blobs so callers surface an error
/// rather than misinterpreting unknown bytes as enabled.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn parse_windows_startup_approved_enabled(bytes: &[u8]) -> Option<bool> {
    if bytes.len() != 12 {
        return None;
    }
    if bytes[1] != 0 || bytes[2] != 0 || bytes[3] != 0 {
        return None;
    }
    match bytes[0] {
        0x00 | 0x02 | 0x06 => Some(true),
        0x01 | 0x03 | 0x07 => Some(false),
        _ => None,
    }
}

/// Returns `true` if `code` is a legal XML 1.0 character code point.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const fn is_xml_1_0_char(code: u32) -> bool {
    matches!(
        code,
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x0001_0000..=0x0010_FFFF
    )
}

/// Validates that `input` contains only XML 1.0 legal characters and no line breaks
/// (which XML parsers normalize and would corrupt filesystem paths).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_xml_1_0_single_line(input: &str, field_name: &str) -> PlatformResult<()> {
    if input.trim().is_empty() {
        return Err(PlatformError::AutoStartFailed(format!(
            "{field_name} is empty"
        )));
    }
    for ch in input.chars() {
        let code = ch as u32;
        if ch == '\n' || ch == '\r' || !is_xml_1_0_char(code) {
            return Err(PlatformError::AutoStartFailed(format!(
                "{field_name} contains character not allowed in XML 1.0 launch agent plist"
            )));
        }
    }
    Ok(())
}

/// Escapes XML special characters for safe embedding inside a macOS `LaunchAgent` plist.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Decodes XML 1.0 text content (named entities and strict decimal/hex character references).
/// Rejects raw `<` / `>` characters, uppercase `#X`, signed digits (`&#+97;`), unknown entities,
/// and invalid XML 1.0 code points.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn unescape_xml(raw: &str) -> Option<String> {
    if raw.contains('<') || raw.contains('>') {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let semi = after_amp.find(';')?;
        let entity = &after_amp[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x") {
                    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return None;
                    }
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    let dec = entity.strip_prefix('#')?;
                    if dec.is_empty() || !dec.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    dec.parse::<u32>().ok()?
                };
                if !is_xml_1_0_char(code) {
                    return None;
                }
                out.push(char::from_u32(code)?);
            }
        }
        rest = &after_amp[semi + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// Validates well-formed XML attribute syntax inside `<plist ...>` (e.g. `version="1.0"`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_xml_attributes(mut attrs: &str) -> bool {
    let mut seen_attr_names = HashSet::new();
    loop {
        attrs = attrs.trim_start();
        if attrs.is_empty() {
            return true;
        }
        let name_end = attrs
            .bytes()
            .position(|b| b == b'=' || b.is_ascii_whitespace())
            .unwrap_or(attrs.len());
        let name = &attrs[..name_end];
        if name.is_empty()
            || !name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b':')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        {
            return false;
        }
        if !seen_attr_names.insert(name) {
            return false;
        }
        let rest = attrs[name_end..].trim_start();
        let Some(after_eq) = rest.strip_prefix('=') else {
            return false;
        };
        let after_eq = after_eq.trim_start();
        let Some(quote) = after_eq.bytes().next().filter(|&b| b == b'"' || b == b'\'') else {
            return false;
        };
        let val_rest = &after_eq[1..];
        let Some(close_q) = val_rest.bytes().position(|b| b == quote) else {
            return false;
        };
        if unescape_xml(&val_rest[..close_q]).is_none() {
            return false;
        }
        let after_val = &val_rest[close_q + 1..];
        if !after_val.is_empty() && !after_val.as_bytes()[0].is_ascii_whitespace() {
            return false;
        }
        attrs = after_val;
    }
}

/// Renders a per-user macOS `LaunchAgents` plist for launching Slex on login.
///
/// Preserves exact valid Unix path characters (including trailing spaces) without trimming.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn render_macos_launch_agent_plist(label: &str, exe_path: &str) -> PlatformResult<String> {
    validate_xml_1_0_single_line(label, "LaunchAgent label")?;
    validate_xml_1_0_single_line(exe_path, "executable path")?;

    let escaped_label = escape_xml(label);
    let escaped_exe = escape_xml(exe_path);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{escaped_label}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{escaped_exe}</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         </dict>\n\
         </plist>\n"
    ))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn strip_xml_comments(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 4..];
        let end = after_open.find("-->")?;
        rest = &after_open[end + 3..];
    }
    out.push_str(rest);
    Some(out)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum PlistValue {
    String(String),
    Bool(bool),
    StringArray(Vec<String>),
    Other,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn consume_plist_value(mut rest: &str, depth: usize) -> Option<(PlistValue, &str)> {
    if depth > MAX_PLIST_DEPTH {
        return None;
    }
    rest = rest.trim_start();
    if let Some(after) = rest.strip_prefix("<true/>") {
        return Some((PlistValue::Bool(true), after));
    }
    if let Some(after) = rest.strip_prefix("<false/>") {
        return Some((PlistValue::Bool(false), after));
    }
    if let Some(after) = rest.strip_prefix("<string>") {
        let end = after.find("</string>")?;
        let val = unescape_xml(&after[..end])?;
        return Some((PlistValue::String(val), &after[end + 9..]));
    }
    if let Some(after) = rest.strip_prefix("<string/>") {
        return Some((PlistValue::String(String::new()), after));
    }
    if let Some(after) = rest.strip_prefix("<array/>") {
        return Some((PlistValue::StringArray(Vec::new()), after));
    }
    if let Some(mut inner) = rest.strip_prefix("<array>") {
        let mut items = Vec::new();
        let mut all_strings = true;
        loop {
            inner = inner.trim_start();
            if let Some(after_end) = inner.strip_prefix("</array>") {
                return if all_strings {
                    Some((PlistValue::StringArray(items), after_end))
                } else {
                    Some((PlistValue::Other, after_end))
                };
            }
            let (child, next) = consume_plist_value(inner, depth + 1)?;
            match child {
                PlistValue::String(s) => items.push(s),
                _ => all_strings = false,
            }
            inner = next;
        }
    }
    if let Some(after) = rest.strip_prefix("<dict/>") {
        return Some((PlistValue::Other, after));
    }
    if let Some(mut inner) = rest.strip_prefix("<dict>") {
        let mut nested_keys = HashSet::new();
        loop {
            inner = inner.trim_start();
            if let Some(after_end) = inner.strip_prefix("</dict>") {
                return Some((PlistValue::Other, after_end));
            }
            let after_key = inner.strip_prefix("<key>")?;
            let key_end = after_key.find("</key>")?;
            let key = unescape_xml(&after_key[..key_end])?;
            if !nested_keys.insert(key) {
                return None;
            }
            let (_, next) = consume_plist_value(&after_key[key_end + 6..], depth + 1)?;
            inner = next;
        }
    }
    for tag in ["integer", "real", "data", "date"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if let Some(after) = rest.strip_prefix(&open) {
            let end = after.find(&close)?;
            let _ = unescape_xml(&after[..end])?;
            return Some((PlistValue::Other, &after[end + close.len()..]));
        }
    }
    None
}

/// Structurally parses a macOS `LaunchAgent` XML plist with strict tag, attribute, entity, and
/// depth checks:
/// - Rejects invalid root tags/attributes (`<plistX>`, `<plist invalid>`, `<plist version=>`),
///   deep nesting (> 32), duplicate keys (after XML entity decoding), and malformed XML;
/// - `Label` matches `label`;
/// - `Program` (if present) also matches `exe_path` (rejecting conflicting targets);
/// - `ProgramArguments` contains `[exe_path]` (or `Program` equals `exe_path` when `ProgramArguments` is absent);
/// - `RunAtLoad` is `<true/>`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_launch_agent_plist_matches(plist_xml: &str, label: &str, exe_path: &str) -> bool {
    if validate_xml_1_0_single_line(label, "label").is_err()
        || validate_xml_1_0_single_line(exe_path, "exe").is_err()
    {
        return false;
    }
    let Some(no_comments) = strip_xml_comments(plist_xml) else {
        return false;
    };

    // Strip optional XML declaration and DOCTYPE prolog, then require exact `<plist ...>` root.
    let mut cursor = no_comments.trim_start();
    if let Some(after_decl) = cursor.strip_prefix("<?xml") {
        let Some(end_decl) = after_decl.find("?>") else {
            return false;
        };
        cursor = after_decl[end_decl + 2..].trim_start();
    }
    if let Some(after_dt) = cursor.strip_prefix("<!DOCTYPE") {
        let Some(end_dt) = after_dt.find('>') else {
            return false;
        };
        cursor = after_dt[end_dt + 1..].trim_start();
    }

    let Some(after_plist_name) = cursor.strip_prefix("<plist") else {
        return false;
    };
    if !after_plist_name
        .as_bytes()
        .first()
        .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace())
    {
        return false;
    }
    let Some(plist_gt) = after_plist_name.find('>') else {
        return false;
    };
    let attrs_slice = &after_plist_name[..plist_gt];
    if !validate_xml_attributes(attrs_slice) {
        return false;
    }

    let after_plist = &after_plist_name[plist_gt + 1..];
    let Some(plist_close) = after_plist.rfind("</plist>") else {
        return false;
    };
    if !after_plist[plist_close + 8..].trim().is_empty() {
        return false;
    }
    let body = after_plist[..plist_close].trim();
    let Some(mut rest) = body.strip_prefix("<dict>") else {
        return false;
    };

    let mut seen_keys = HashSet::new();
    let mut label_val: Option<String> = None;
    let mut program_val: Option<String> = None;
    let mut program_args: Option<Vec<String>> = None;
    let mut run_at_load: Option<bool> = None;

    loop {
        rest = rest.trim_start();
        if let Some(after_dict) = rest.strip_prefix("</dict>") {
            if !after_dict.trim().is_empty() {
                return false;
            }
            break;
        }
        let Some(after_key) = rest.strip_prefix("<key>") else {
            return false;
        };
        let Some(key_end) = after_key.find("</key>") else {
            return false;
        };
        let Some(key) = unescape_xml(&after_key[..key_end]) else {
            return false;
        };
        if !seen_keys.insert(key.clone()) {
            return false;
        }
        let Some((val, next)) = consume_plist_value(&after_key[key_end + 6..], 1) else {
            return false;
        };
        match key.as_str() {
            "Label" => {
                if let PlistValue::String(s) = val {
                    label_val = Some(s);
                } else {
                    return false;
                }
            }
            "Program" => {
                if let PlistValue::String(s) = val {
                    program_val = Some(s);
                } else {
                    return false;
                }
            }
            "ProgramArguments" => {
                if let PlistValue::StringArray(args) = val {
                    program_args = Some(args);
                } else {
                    return false;
                }
            }
            "RunAtLoad" => {
                if let PlistValue::Bool(b) = val {
                    run_at_load = Some(b);
                } else {
                    return false;
                }
            }
            _ => {}
        }
        rest = next;
    }

    if label_val.as_deref() != Some(label) {
        return false;
    }
    if run_at_load != Some(true) {
        return false;
    }
    if let Some(prog) = program_val.as_deref()
        && prog != exe_path
    {
        return false;
    }
    program_args.as_deref().map_or_else(
        || program_val.as_deref() == Some(exe_path),
        |args| args.len() == 1 && args[0] == exe_path,
    )
}

/// Parses `launchctl print-disabled gui/<uid>` output for `label`.
///
/// Explicitly distinguishes `Disabled`, `Enabled`, `NotFound`, and `Unknown` (label present
/// with an unrecognized value or malformed output structure).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_launchctl_disabled_state(output: &str, label: &str) -> LaunchctlDisabledState {
    let quoted_label = format!("\"{label}\"");
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(&quoted_label) else {
            continue;
        };
        let Some(rhs) = rest.trim_start().strip_prefix("=>") else {
            return LaunchctlDisabledState::Unknown;
        };
        let state = rhs.trim().trim_end_matches(';').trim();
        if state.eq_ignore_ascii_case("disabled") || state.eq_ignore_ascii_case("true") {
            return LaunchctlDisabledState::Disabled;
        }
        if state.eq_ignore_ascii_case("enabled") || state.eq_ignore_ascii_case("false") {
            return LaunchctlDisabledState::Enabled;
        }
        return LaunchctlDisabledState::Unknown;
    }
    LaunchctlDisabledState::NotFound
}

/// Safely reads a regular plist file with strict type, symlink, and size bounds (`max_bytes`)
/// so a malformed symlink, FIFO, or oversized file can never block the UI thread or exhaust memory.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn read_plist_bounded(path: &Path, max_bytes: usize) -> PlatformResult<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(PlatformError::AutoStartFailed(format!(
                "failed to stat LaunchAgent plist: {e}"
            )));
        }
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(PlatformError::AutoStartFailed(
            "refusing to read symlink LaunchAgent plist".into(),
        ));
    }
    if !ft.is_file() {
        return Err(PlatformError::AutoStartFailed(
            "LaunchAgent plist path is not a regular file".into(),
        ));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "macos")]
        const FLAGS: i32 = 0x0100 | 0x0004; // O_NOFOLLOW | O_NONBLOCK on macOS
        #[cfg(target_os = "linux")]
        const FLAGS: i32 = 0x20000 | 0x0800; // O_NOFOLLOW | O_NONBLOCK on Linux x86_64
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        opts.custom_flags(FLAGS);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(PlatformError::AutoStartFailed(format!(
                "failed to open LaunchAgent plist: {e}"
            )));
        }
    };

    let fd_meta = file.metadata().map_err(|e| {
        PlatformError::AutoStartFailed(format!("failed to inspect LaunchAgent plist: {e}"))
    })?;
    if !fd_meta.is_file() {
        return Err(PlatformError::AutoStartFailed(
            "LaunchAgent plist is not a regular file".into(),
        ));
    }
    if fd_meta.len() > max_bytes as u64 {
        return Err(PlatformError::AutoStartFailed(format!(
            "LaunchAgent plist exceeds size limit ({} > {max_bytes} bytes)",
            fd_meta.len()
        )));
    }

    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| {
            PlatformError::AutoStartFailed(format!("failed to read LaunchAgent plist: {e}"))
        })?;
    if buf.len() > max_bytes {
        return Err(PlatformError::AutoStartFailed(format!(
            "LaunchAgent plist exceeds size limit ({max_bytes} bytes)"
        )));
    }

    let text = String::from_utf8(buf).map_err(|_| {
        PlatformError::AutoStartFailed("LaunchAgent plist is not valid UTF-8".into())
    })?;
    Ok(Some(text))
}

/// Atomically writes `content` to `dest_path` using an exclusively-created (`create_new`)
/// unpredictable temporary file in the same directory, synced before rename, with cleanup on error.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn write_plist_atomic(dest_path: &Path, content: &[u8]) -> PlatformResult<()> {
    let parent = dest_path.parent().ok_or_else(|| {
        PlatformError::AutoStartFailed("LaunchAgents directory path is invalid".into())
    })?;
    fs::create_dir_all(parent).map_err(|e| {
        PlatformError::AutoStartFailed(format!("failed to create LaunchAgents directory: {e}"))
    })?;

    let base_name = dest_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(MACOS_LAUNCH_AGENT_LABEL);

    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..8 {
            let seq = PLIST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let candidate = parent.join(format!(
                ".{base_name}.tmp.{}.{}.{seq}",
                std::process::id(),
                nanos
            ));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o644);
            }
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((f, candidate));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(PlatformError::AutoStartFailed(format!(
                        "failed to create temporary LaunchAgent plist: {e}"
                    )));
                }
            }
        }
        created.ok_or_else(|| {
            PlatformError::AutoStartFailed(
                "failed to allocate unique temporary LaunchAgent plist".into(),
            )
        })?
    };

    let write_res = file
        .write_all(content)
        .and_then(|()| file.sync_all())
        .map_err(|e| {
            PlatformError::AutoStartFailed(format!("failed to write LaunchAgent plist: {e}"))
        });
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(e) = fs::rename(&tmp_path, dest_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(PlatformError::AutoStartFailed(format!(
            "failed to install LaunchAgent plist: {e}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_run_command_quotes_and_normalizes_valid_and_unicode_paths() {
        assert_eq!(
            format_windows_run_command(r"C:\Program Files\Slex\slex-ui.exe").unwrap(),
            r#""C:\Program Files\Slex\slex-ui.exe""#
        );
        assert_eq!(
            format_windows_run_command(
                r"\\?\C:\Users\Alice\AppData\Local\Programs\Slex\slex-ui.exe"
            )
            .unwrap(),
            r#""C:\Users\Alice\AppData\Local\Programs\Slex\slex-ui.exe""#
        );
        assert_eq!(
            format_windows_run_command(r"\\?\C:\中文\slex-ui.exe").unwrap(),
            r#""C:\中文\slex-ui.exe""#
        );
        assert_eq!(
            format_windows_run_command(r"\\?\D:\日本語\slex-ui.exe").unwrap(),
            r#""D:\日本語\slex-ui.exe""#
        );
        assert_eq!(
            format_windows_run_command(r"\\?\E:\Éditeur\slex-ui.exe").unwrap(),
            r#""E:\Éditeur\slex-ui.exe""#
        );
        assert!(windows_run_command_matches_exe(
            r#""C:\中文\slex-ui.exe""#,
            r"\\?\C:\中文\slex-ui.exe"
        ));
        assert!(windows_run_command_matches_exe(
            r#""C:\Users\Élodie\Slex\slex-ui.exe""#,
            r"C:\Users\élodie\Slex\slex-ui.exe"
        ));
        // Multi-character Unicode expansion (`ß` -> `SS`) must NOT match distinct paths.
        assert!(!windows_run_command_matches_exe(
            r#""C:\Users\Straße\Slex\slex-ui.exe""#,
            r"C:\Users\Strasse\Slex\slex-ui.exe"
        ));
        assert_eq!(
            format_windows_run_command(r"\\?\UNC\fileserver\share\slex-ui.exe").unwrap(),
            r#""\\fileserver\share\slex-ui.exe""#
        );
        assert_eq!(
            format_windows_run_command(r"\\?\unc\fileserver\share\slex-ui.exe").unwrap(),
            r#""\\fileserver\share\slex-ui.exe""#
        );
    }

    #[test]
    fn windows_run_command_rejects_device_paths_slash_variants_and_invalid_chars() {
        assert!(format_windows_run_command("   ").is_err());
        assert!(format_windows_run_command("C:\\Slex\\slex\"ui.exe").is_err());
        assert!(format_windows_run_command("C:\\Slex\\slex\0.exe").is_err());
        assert!(format_windows_run_command("C:\\Slex\\slex\nui.exe").is_err());
        assert!(format_windows_run_command(r"\\?\Volume{1234}\Slex\slex-ui.exe").is_err());
        assert!(format_windows_run_command(r"//?/Volume{1234}/Slex/slex-ui.exe").is_err());
        assert!(format_windows_run_command(r"\\.\PhysicalDrive0\slex-ui.exe").is_err());
        assert!(format_windows_run_command(r"//./PhysicalDrive0").is_err());
        assert!(format_windows_run_command(r"/\.\PhysicalDrive0").is_err());
    }

    #[test]
    fn windows_run_command_enforces_260_utf16_limit_including_non_bmp() {
        let prefix = r"C:\";
        let suffix = ".exe";
        let base_units = prefix.len() + suffix.len() + 2;

        let len_259 = format!("{prefix}{}{suffix}", "a".repeat(259 - base_units));
        let len_260 = format!("{prefix}{}{suffix}", "a".repeat(260 - base_units));
        let len_261 = format!("{prefix}{}{suffix}", "a".repeat(261 - base_units));
        assert_eq!(
            format_windows_run_command(&len_259)
                .unwrap()
                .encode_utf16()
                .count(),
            259
        );
        assert_eq!(
            format_windows_run_command(&len_260)
                .unwrap()
                .encode_utf16()
                .count(),
            260
        );
        assert!(format_windows_run_command(&len_261).is_err());

        let emoji_count = (260 - base_units) / 2;
        let pad = (260 - base_units) % 2;
        let emoji_260 = format!(
            "{prefix}{}{}{suffix}",
            "😀".repeat(emoji_count),
            "a".repeat(pad)
        );
        let emoji_261 = format!("{prefix}{}{suffix}", "😀".repeat(emoji_count + 1));
        assert_eq!(
            format_windows_run_command(&emoji_260)
                .unwrap()
                .encode_utf16()
                .count(),
            260
        );
        assert!(format_windows_run_command(&emoji_261).is_err());
    }

    #[test]
    fn windows_run_command_matches_only_same_executable() {
        let current = r"C:\Users\Alice\AppData\Local\Programs\Slex\slex-ui.exe";
        assert!(windows_run_command_matches_exe(
            r#""C:\Users\Alice\AppData\Local\Programs\Slex\slex-ui.exe""#,
            current
        ));
        assert!(windows_run_command_matches_exe(
            r#""c:\users\alice\appdata\local\programs\slex\SLEX-UI.EXE" --silent"#,
            current
        ));
        assert!(windows_run_command_matches_exe(
            r"C:\Users\Alice\AppData\Local\Programs\Slex\slex-ui.exe --silent",
            current
        ));
        assert!(!windows_run_command_matches_exe(
            r#""D:\OldSlex\slex-ui.exe""#,
            current
        ));
        assert!(!windows_run_command_matches_exe(
            r#""C:\OtherApp\other.exe""#,
            current
        ));
        assert!(!windows_run_command_matches_exe("   ", current));
    }

    #[test]
    fn windows_startup_approved_strictly_validates_12_byte_format_and_known_codes() {
        assert_eq!(parse_windows_startup_approved_enabled(&[]), None);
        assert_eq!(parse_windows_startup_approved_enabled(&[0x02]), None);
        assert_eq!(parse_windows_startup_approved_enabled(&[0x03]), None);
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0x02, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );

        assert_eq!(
            parse_windows_startup_approved_enabled(&[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(true)
        );
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(true)
        );
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(true)
        );
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0x03, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]),
            Some(false)
        );
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(false)
        );
        assert_eq!(
            parse_windows_startup_approved_enabled(&[0x07, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some(false)
        );
    }

    #[test]
    fn macos_plist_rejects_bad_root_attrs_invalid_entities_conflicts_and_exact_depth_bounds() {
        let exe = "/Applications/Slex & Co <Test>/Contents/MacOS/slex-ui ";
        let plist = render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, exe).unwrap();
        assert!(macos_launch_agent_plist_matches(
            &plist,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        // Invalid root tags and malformed attributes must be rejected.
        for bad_open in ["<plistX ", "<plist invalid ", "<plist version=>"] {
            let mutated = if bad_open.ends_with('>') {
                plist.replace("<plist version=\"1.0\">", bad_open)
            } else {
                plist.replace("<plist ", bad_open)
            };
            assert!(
                !macos_launch_agent_plist_matches(&mutated, MACOS_LAUNCH_AGENT_LABEL, exe),
                "should reject malformed root: {bad_open}"
            );
        }

        // Strict XML 1.0 character references: uppercase `#X` and signed `&#+97;` must be rejected.
        let bad_hex = plist.replace("Label", "Lab&#X65;l");
        assert!(!macos_launch_agent_plist_matches(
            &bad_hex,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));
        let bad_signed_dec = plist.replace("Label", "Lab&#+101;l");
        assert!(!macos_launch_agent_plist_matches(
            &bad_signed_dec,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        // Entity-encoded conflicting `Program` key (`Progr&#97;m`) must be decoded and rejected.
        let with_entity_program = plist.replace(
            "<dict>",
            "<dict>\n\t<key>Progr&#97;m</key>\n\t<string>/Applications/OtherApp</string>",
        );
        assert!(!macos_launch_agent_plist_matches(
            &with_entity_program,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        // Plain conflicting `Program` key must be rejected.
        let with_other_program = plist.replace(
            "<dict>",
            "<dict>\n\t<key>Program</key>\n\t<string>/Applications/OtherApp</string>",
        );
        assert!(!macos_launch_agent_plist_matches(
            &with_other_program,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        // Commented-out RunAtLoad must not satisfy match.
        let commented_run_at_load = plist.replace(
            "<key>RunAtLoad</key>\n\t<true/>",
            "<!-- <key>RunAtLoad</key><true/> -->",
        );
        assert!(!macos_launch_agent_plist_matches(
            &commented_run_at_load,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        // Duplicate key (including entity-encoded duplicate) must be rejected.
        let duplicate_key = plist.replace(
            "<dict>",
            "<dict>\n\t<key>Lab&#101;l</key>\n\t<string>io.github.tnzzzhlp.slex</string>",
        );
        assert!(!macos_launch_agent_plist_matches(
            &duplicate_key,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        // Nested dict with fake RunAtLoad must not satisfy top-level RunAtLoad.
        let nested_fake = plist.replace(
            "<key>RunAtLoad</key>\n\t<true/>",
            "<key>EnvironmentVariables</key><dict><key>RunAtLoad</key><true/></dict>",
        );
        assert!(!macos_launch_agent_plist_matches(
            &nested_fake,
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        // Exact depth boundary tests built on top of a valid matching plist:
        // Top-level value starts at depth=1; N nested `<array>` tags reach depth=N+1 for inner `<true/>`.
        // So N=31 reaches depth=32 (allowed), N=32 reaches depth=33 (rejected).
        let inject_nested_array = |levels: usize| {
            let extra = format!(
                "<key>Extra</key>{}<true/>{}",
                "<array>".repeat(levels),
                "</array>".repeat(levels)
            );
            plist.replace("</dict>", &format!("\t{extra}\n</dict>"))
        };
        assert!(macos_launch_agent_plist_matches(
            &inject_nested_array(31),
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));
        assert!(!macos_launch_agent_plist_matches(
            &inject_nested_array(32),
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));
        assert!(!macos_launch_agent_plist_matches(
            &inject_nested_array(4_300),
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));

        let inject_nested_dict = |levels: usize| {
            let mut open = String::new();
            let mut close = String::new();
            for _ in 0..levels {
                open.push_str("<dict><key>K</key>");
                close.push_str("</dict>");
            }
            let extra = format!("<key>Extra</key>{open}<true/>{close}");
            plist.replace("</dict>", &format!("\t{extra}\n</dict>"))
        };
        assert!(macos_launch_agent_plist_matches(
            &inject_nested_dict(31),
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));
        assert!(!macos_launch_agent_plist_matches(
            &inject_nested_dict(32),
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));
        assert!(!macos_launch_agent_plist_matches(
            &inject_nested_dict(500),
            MACOS_LAUNCH_AGENT_LABEL,
            exe
        ));
    }

    #[test]
    fn macos_plist_rejects_empty_newlines_and_xml_control_chars() {
        assert!(render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, "").is_err());
        assert!(render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, "   ").is_err());
        assert!(
            render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, "/tmp/slex\0ui").is_err()
        );
        assert!(
            render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, "/tmp/slex\nui").is_err()
        );
        assert!(
            render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, "/tmp/slex\x07ui").is_err()
        );
    }

    #[test]
    fn parse_launchctl_disabled_state_distinguishes_all_four_states() {
        let sample = r#"disabled services = {
	"com.apple.example" => enabled
	"io.github.tnzzzhlp.slex" => disabled
	"com.example.weird" => mystery_state
}"#;
        assert_eq!(
            parse_launchctl_disabled_state(sample, MACOS_LAUNCH_AGENT_LABEL),
            LaunchctlDisabledState::Disabled
        );
        assert_eq!(
            parse_launchctl_disabled_state(sample, "com.apple.example"),
            LaunchctlDisabledState::Enabled
        );
        assert_eq!(
            parse_launchctl_disabled_state(sample, "com.example.weird"),
            LaunchctlDisabledState::Unknown
        );
        assert_eq!(
            parse_launchctl_disabled_state(sample, "io.github.missing"),
            LaunchctlDisabledState::NotFound
        );

        let bool_sample = "\t\"io.github.tnzzzhlp.slex\" => true\n";
        assert_eq!(
            parse_launchctl_disabled_state(bool_sample, MACOS_LAUNCH_AGENT_LABEL),
            LaunchctlDisabledState::Disabled
        );
    }

    #[test]
    fn read_plist_bounded_rejects_oversized_and_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "slex-plist-read-test-{}-{}",
            std::process::id(),
            PLIST_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("missing.plist");
        assert_eq!(read_plist_bounded(&missing, MAX_PLIST_BYTES).unwrap(), None);

        let ok_file = dir.join("ok.plist");
        fs::write(&ok_file, "hello").unwrap();
        assert_eq!(
            read_plist_bounded(&ok_file, MAX_PLIST_BYTES).unwrap(),
            Some("hello".into())
        );

        let big_file = dir.join("big.plist");
        fs::write(&big_file, vec![b'a'; 128]).unwrap();
        assert!(read_plist_bounded(&big_file, 64).is_err());

        #[cfg(unix)]
        {
            let link = dir.join("link.plist");
            std::os::unix::fs::symlink(&ok_file, &link).unwrap();
            assert!(read_plist_bounded(&link, MAX_PLIST_BYTES).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_plist_write_handles_concurrent_writers_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "slex-plist-atomic-test-{}-{}",
            std::process::id(),
            PLIST_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let dest = dir.join(format!("{MACOS_LAUNCH_AGENT_LABEL}.plist"));
        let plist_a =
            render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, "/Applications/SlexA")
                .unwrap();
        let plist_b =
            render_macos_launch_agent_plist(MACOS_LAUNCH_AGENT_LABEL, "/Applications/SlexB")
                .unwrap();

        let threads: Vec<_> = (0..8)
            .map(|i| {
                let d = dest.clone();
                let payload = if i % 2 == 0 {
                    plist_a.clone()
                } else {
                    plist_b.clone()
                };
                std::thread::spawn(move || write_plist_atomic(&d, payload.as_bytes()))
            })
            .collect();

        for th in threads {
            th.join().unwrap().unwrap();
        }

        let final_content = fs::read_to_string(&dest).unwrap();
        assert!(
            macos_launch_agent_plist_matches(
                &final_content,
                MACOS_LAUNCH_AGENT_LABEL,
                "/Applications/SlexA"
            ) || macos_launch_agent_plist_matches(
                &final_content,
                MACOS_LAUNCH_AGENT_LABEL,
                "/Applications/SlexB"
            ),
            "final plist must be one complete valid payload"
        );
        let leftover_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover_tmps.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
