use rune::Icon;

/// Embedded 512×512 PNG application icon (light / default variant).
pub const APP_ICON_LIGHT_PNG: &[u8] = include_bytes!("../../../assets/icons/slex-icon.png");

/// Embedded 512×512 PNG application icon (dark-appearance variant for macOS Dock).
pub const APP_ICON_DARK_PNG: &[u8] = include_bytes!("../../../assets/icons/slex-icon-dark.png");

/// Embedded 128×128 monochrome template PNG used to construct multi-DPI system tray icons.
pub const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/slex-tray.png");

/// Registers the Slex application icon with Rune before opening any windows.
///
/// - **Windows (with embedded PE icon resource)**: loads icon resource `1` directly via Win32
///   `LoadImageW` so taskbar, title bar, Alt+Tab, and Explorer share the exact same icon with
///   zero startup PNG decode overhead.
/// - **macOS**: installs a light/dark [`rune::AppIcon::Pair`] that follows system Appearance in
///   the Dock and App Switcher.
/// - **Linux & Windows fallback**: decodes the embedded PNG for window/taskbar icons.
pub fn install_app_icon() {
    #[cfg(all(target_os = "windows", slex_win_icon_res))]
    {
        rune::set_app_icon_resource(1);
    }

    #[cfg(not(all(target_os = "windows", slex_win_icon_res)))]
    {
        if let Err(e) = rune::set_app_icon_choice(rune::AppIcon::Pair {
            light: APP_ICON_LIGHT_PNG.to_vec(),
            dark: APP_ICON_DARK_PNG.to_vec(),
        }) {
            tracing::warn!("failed to set application icon: {e}");
        }
    }
}

/// Geometric Slex brand mark matching `assets/icons/slex-icon.svg`.
pub static APP_LOGO: Icon = Icon::svg(
    "slex_logo",
    r#"<svg viewBox="0 0 100 100" fill="none" stroke="currentColor" stroke-width="12.5" stroke-linecap="round" stroke-linejoin="round"><path d="M 65.5 31.5 C 63.5 24.5, 57.5 23.0, 50.0 23.0 C 37.5 23.0, 32.5 31.0, 34.5 39.0 C 36.5 46.0, 43.0 48.0, 50.0 50.0 C 57.0 52.0, 63.5 54.0, 65.5 61.0 C 67.5 69.0, 62.5 77.0, 50.0 77.0 C 42.5 77.0, 36.5 75.5, 34.5 68.5"/></svg>"#,
);

/// Minimalist 24x24 stroke/fill icons matching Material Symbols Outlined from the Stitch screens.
/// Merge hard line breaks into one flowing line (multiple source lines converge into a single one).
pub static JOIN_LINES: Icon = Icon::svg(
    "join_lines",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7h9"/><path d="M3 17h9"/><path d="M12 7l5 5"/><path d="M12 17l5-5"/><path d="M17 12h4"/></svg>"#,
);

/// Remove redundant horizontal spaces (inward-pointing arrows squeeze text together).
pub static STRIP_SPACES: Icon = Icon::svg(
    "strip_spaces",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 12h4"/><path d="M8 9l3 3-3 3"/><path d="M20 12h-4"/><path d="M16 9l-3 3 3 3"/></svg>"#,
);

pub static SWAP_HORIZ: Icon = Icon::svg(
    "swap_horiz",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M7 10l-4 4 4 4"/><path d="M3 14h14"/><path d="M17 4l4 4-4 4"/><path d="M21 8H7"/></svg>"#,
);

pub static VOLUME_UP: Icon = Icon::svg(
    "volume_up",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/></svg>"#,
);

pub static CLOSE: Icon = Icon::svg(
    "close",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6L6 18"/><path d="M6 6l12 12"/></svg>"#,
);

pub static PUSH_PIN: Icon = Icon::svg(
    "push_pin",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16h14v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>"#,
);

pub static PUSH_PIN_FILLED: Icon = Icon::svg(
    "push_pin_filled",
    r#"<svg viewBox="0 0 24 24" fill="currentColor"><path d="M16 12V4h1V2H7v2h1v8l-2 2v2h5.2v6h1.6v-6H18v-2l-2-2z"/></svg>"#,
);

pub static CONTENT_COPY: Icon = Icon::svg(
    "content_copy",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="13" height="13" rx="2" ry="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>"#,
);

pub static CHECK: Icon = Icon::svg(
    "check",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>"#,
);

pub static MORE_HORIZ: Icon = Icon::svg(
    "more_horiz",
    r#"<svg viewBox="0 0 24 24" fill="currentColor"><circle cx="6" cy="12" r="1.6"/><circle cx="12" cy="12" r="1.6"/><circle cx="18" cy="12" r="1.6"/></svg>"#,
);

pub static SEARCH: Icon = Icon::svg(
    "search",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="7"/><path d="M21 21l-4.35-4.35"/></svg>"#,
);

pub static CHEVRON_DOWN: Icon = Icon::svg(
    "chevron_down",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"/></svg>"#,
);

pub static TRANSLATE: Icon = Icon::svg(
    "translate",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M5 8l6 6"/><path d="M4 14l6-6 2-3"/><path d="M2 5h12"/><path d="M7 2h1"/><path d="M22 22l-5-10-5 10"/><path d="M14 18h6"/></svg>"#,
);

pub static CROP_FREE: Icon = Icon::svg(
    "crop_free",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 8V6a2 2 0 0 1 2-2h2"/><path d="M4 16v2a2 2 0 0 0 2 2h2"/><path d="M16 4h2a2 2 0 0 1 2 2v2"/><path d="M16 20h2a2 2 0 0 0 2-2v-2"/></svg>"#,
);

pub static IMAGE: Icon = Icon::svg(
    "image",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="18" height="18" rx="2"/><circle cx="8.5" cy="8.5" r="1.5"/><path d="M21 15l-5-5L5 21"/></svg>"#,
);

pub static TUNE: Icon = Icon::svg(
    "tune",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><line x1="4" y1="6" x2="20" y2="6"/><circle cx="9" cy="6" r="2"/><line x1="4" y1="12" x2="20" y2="12"/><circle cx="15" cy="12" r="2"/><line x1="4" y1="18" x2="20" y2="18"/><circle cx="10" cy="18" r="2"/></svg>"#,
);

pub static DOCUMENT_SCANNER: Icon = Icon::svg(
    "document_scanner",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7V5a2 2 0 0 1 2-2h2"/><path d="M16 3h2a2 2 0 0 1 2 2v2"/><path d="M20 17v2a2 2 0 0 1-2 2h-2"/><path d="M8 21H6a2 2 0 0 1-2-2v-2"/><rect x="7" y="7" width="10" height="10" rx="1"/><line x1="9.5" y1="10.5" x2="14.5" y2="10.5"/><line x1="9.5" y1="13.5" x2="13" y2="13.5"/></svg>"#,
);

pub static KEYBOARD: Icon = Icon::svg(
    "keyboard",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="5" width="20" height="14" rx="2"/><line x1="6" y1="9" x2="6.01" y2="9"/><line x1="10" y1="9" x2="10.01" y2="9"/><line x1="14" y1="9" x2="14.01" y2="9"/><line x1="18" y1="9" x2="18.01" y2="9"/><line x1="6" y1="13" x2="6.01" y2="13"/><line x1="18" y1="13" x2="18.01" y2="13"/><line x1="9" y1="15" x2="15" y2="15"/></svg>"#,
);

pub static CONTRAST: Icon = Icon::svg(
    "contrast",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 3a9 9 0 0 1 0 18z" fill="currentColor"/></svg>"#,
);

#[allow(dead_code)]
pub static ADD: Icon = Icon::svg(
    "add",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg>"#,
);

pub static REFRESH: Icon = Icon::svg(
    "refresh",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><polyline points="21 3 21 9 15 9"/></svg>"#,
);

pub static QR_CODE: Icon = Icon::svg(
    "qr_code",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="7" height="7" rx="1"/><rect x="14" y="3" width="7" height="7" rx="1"/><rect x="3" y="14" width="7" height="7" rx="1"/><path d="M14 14h3v3h-3z"/><path d="M20 14v3h1"/><path d="M14 20h3"/><path d="M20 20h1"/></svg>"#,
);

pub static BARCODE: Icon = Icon::svg(
    "barcode",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 5v14"/><path d="M7 5v14"/><path d="M11 5v14"/><path d="M14 5v14"/><path d="M18 5v14"/><path d="M21 5v14"/></svg>"#,
);

pub static OPEN_IN_NEW: Icon = Icon::svg(
    "open_in_new",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>"#,
);

pub static WIFI: Icon = Icon::svg(
    "wifi",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><circle cx="12" cy="19.5" r="0.8" fill="currentColor"/></svg>"#,
);
