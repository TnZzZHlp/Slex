#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;

use rune::Waker;
use rune_update::config::UpdaterConfig;
use rune_update::machine::View;
use rune_update::service::{MakePlatform, Snapshot, UpdaterService};
use rune_update::store::{FileUpdateStore, UpdateStore};
use rune_update::trust::{SignatureMode, TrustPolicy, WindowsPublisherPolicy};

use crate::state;

pub const GITHUB_OWNER: &str = "TnZzZHlp";
pub const GITHUB_REPO: &str = "Slex";
pub const RELEASES_LATEST_URL: &str = "https://github.com/TnZzZHlp/Slex/releases/latest";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Ed25519 public key (`U8uWM269P2P72VkHYIlh8bei5JXLofO6gd99taM9va8=`) paired with the
/// release signing seed kept out of version control (`secrets/slex-update.key` /
/// GitHub Actions secret `SLEX_UPDATE_SIGNING_KEY`).
const UPDATE_PUBLIC_KEY: [u8; 32] = [
    0x53, 0xcb, 0x96, 0x33, 0x6e, 0xbd, 0x3f, 0x63, 0xfb, 0xd9, 0x59, 0x07, 0x60, 0x89, 0x61, 0xf1,
    0xb7, 0xa2, 0xe4, 0x95, 0xcb, 0xa1, 0xf3, 0xba, 0x81, 0xdf, 0x7d, 0xb5, 0xa3, 0x3d, 0xbd, 0xaf,
];

/// Lightweight UI projection of [`rune_update::service::Snapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateUiStatus {
    Starting,
    Disabled,
    #[default]
    Idle,
    Checking,
    Downloading {
        version: String,
        percent: Option<u8>,
    },
    UpToDate,
    Ready {
        version: String,
    },
    Installed {
        version: String,
    },
    DownloadRequired {
        version: String,
    },
    OpeningDownload {
        version: String,
    },
    Installing {
        version: String,
    },
    Error {
        summary: &'static str,
    },
}

impl UpdateUiStatus {
    #[must_use]
    pub fn from_snapshot(snapshot: &Snapshot, opening_external: bool) -> Self {
        match &snapshot.state {
            View::Starting => Self::Starting,
            View::Disabled => Self::Disabled,
            View::Idle => Self::Idle,
            View::Checking => Self::Checking,
            View::Downloading(version) => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let percent = snapshot
                    .progress
                    .and_then(|p| p.fraction())
                    .map(|f| (f * 100.0).round().clamp(0.0, 100.0) as u8);
                Self::Downloading {
                    version: version.clone(),
                    percent,
                }
            }
            View::UpToDate => Self::UpToDate,
            View::Installed(version) => Self::Installed {
                version: version.clone(),
            },
            View::Ready(version) => Self::Ready {
                version: version.clone(),
            },
            View::DownloadRequired(version) => Self::DownloadRequired {
                version: version.clone(),
            },
            View::Installing(version) => {
                if opening_external {
                    Self::OpeningDownload {
                        version: version.clone(),
                    }
                } else {
                    Self::Installing {
                        version: version.clone(),
                    }
                }
            }
            View::Error(message) => Self::Error {
                summary: classify_error_summary(message),
            },
        }
    }
}

#[must_use]
pub fn classify_error_summary(raw: &str) -> &'static str {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("signature") || lower.contains("ed25519") || lower.contains("checksum")
        || lower.contains("sha256")
        || lower.contains("verify")
    {
        "更新包校验失败"
    } else if lower.contains("download") || lower.contains("timeout") || lower.contains("http")
        || lower.contains("tls")
        || lower.contains("connect")
    {
        "网络请求失败"
    } else if lower.contains("install") || lower.contains("apply") || lower.contains("restart") {
        "安装更新失败"
    } else {
        "检查更新失败"
    }
}

/// Handles `--version` and Windows `--install-windows` / `--uninstall` / `--apply-update`
/// invocations before starting the GUI.
#[must_use]
pub fn handle_early_cli_flags() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_updater_or_install = args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--apply-update" | "--install-windows" | "--uninstall" | "--uninstall-cleanup"
        )
    });

    if !is_updater_or_install && args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("slex {CURRENT_VERSION} (stable)");
        return Some(0);
    }

    #[cfg(windows)]
    {
        maybe_cleanup_autostart_for_uninstall(&args);
        rune_update::win_install::cli::run_if_asked_with_product(
            || Some(slex_product_spec()),
            || Some(slex_user_data_dir()),
        );
        rune_update::windows::run_if_asked_with(windows_supervisor_config);
    }

    None
}

/// Parses `--uninstall` / `--uninstall-cleanup` CLI arguments using the same strict validation
/// rules as `rune-update`'s `win_install` CLI so malformed invocations never trigger side effects.
///
/// Fails closed if `current_exe` is unavailable or either path cannot be canonicalized into a
/// comparable absolute path. Returns `Some((canonical_target_root, quiet))` only when auto-start
/// cleanup should run in this process.
#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_uninstall_autostart_root_with(
    args: &[String],
    current_exe: Option<&std::path::Path>,
    canonicalize: impl Fn(&std::path::Path) -> std::io::Result<PathBuf>,
) -> Option<(PathBuf, bool)> {
    let exe = current_exe?;
    let first = args.first().map(String::as_str)?;
    let (target_root, quiet) = match first {
        "--uninstall-cleanup" => {
            let mut root_arg: Option<PathBuf> = None;
            let mut wait_pid: Option<u32> = None;
            let mut purge_seen = false;
            let mut idx = 1;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--root" => {
                        if root_arg.is_some() {
                            return None;
                        }
                        let val = args.get(idx + 1)?;
                        if val.trim().is_empty() {
                            return None;
                        }
                        root_arg = Some(PathBuf::from(val));
                        idx += 2;
                    }
                    "--wait" => {
                        if wait_pid.is_some() {
                            return None;
                        }
                        let val = args.get(idx + 1)?;
                        wait_pid = Some(val.parse::<u32>().ok()?);
                        idx += 2;
                    }
                    "--purge" => {
                        if purge_seen {
                            return None;
                        }
                        purge_seen = true;
                        idx += 1;
                    }
                    _ => return None,
                }
            }
            let _pid = wait_pid?;
            let root = root_arg?;
            (root, true)
        }
        "--uninstall" => {
            let mut root_arg: Option<PathBuf> = None;
            let mut quiet = false;
            let mut purge_seen = false;
            let mut idx = 1;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--root" => {
                        if root_arg.is_some() {
                            return None;
                        }
                        let val = args.get(idx + 1)?;
                        if val.trim().is_empty() {
                            return None;
                        }
                        root_arg = Some(PathBuf::from(val));
                        idx += 2;
                    }
                    "--quiet" => {
                        if quiet {
                            return None;
                        }
                        quiet = true;
                        idx += 1;
                    }
                    "--purge" => {
                        if purge_seen {
                            return None;
                        }
                        purge_seen = true;
                        idx += 1;
                    }
                    _ => return None,
                }
            }
            let root = root_arg.or_else(|| exe.parent().map(PathBuf::from))?;
            (root, quiet)
        }
        _ => return None,
    };

    // Fail closed if either path cannot be canonicalized into a reliable absolute path.
    let norm_exe = canonicalize(exe).ok()?;
    let norm_root = canonicalize(&target_root).ok()?;
    if norm_exe.starts_with(&norm_root) {
        return None;
    }

    Some((norm_root, quiet))
}

#[cfg(windows)]
fn maybe_cleanup_autostart_for_uninstall(args: &[String]) {
    let current_exe = std::env::current_exe().ok();
    let Some((canonical_root, quiet)) = resolve_uninstall_autostart_root_with(
        args,
        current_exe.as_deref(),
        |p| std::fs::canonicalize(p),
    ) else {
        return;
    };

    let spec = slex_product_spec();
    if !rune_update::win_install::has_receipt(&spec, &canonical_root) {
        return;
    }
    let target_exe = canonical_root.join(WINDOWS_EXE_NAME);
    if let Err(e) = slex_platform::disable_autostart_for_exe(&target_exe)
        && !quiet
    {
        eprintln!("warning: failed to remove auto-start entry during uninstall: {e}");
    }
}

/// Spawns a fresh instance of the currently installed executable (used when an update is
/// already `Installed` on disk and the running process just needs to restart).
pub fn relaunch_current_app() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("locate current exe: {e}"))?;
    std::process::Command::new(exe)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("relaunch current exe: {e}"))
}

fn slex_user_data_dir() -> PathBuf {
    state::default_config_path()
        .parent()
        .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf)
}

fn default_updates_dir() -> PathBuf {
    slex_user_data_dir().join("updates")
}

#[cfg(windows)]
const WINDOWS_EXE_NAME: &str = "slex-ui.exe";

#[cfg(windows)]
fn slex_product_spec() -> rune_update::win_install::ProductSpec {
    let mut spec = rune_update::win_install::ProductSpec::new(
        "Slex",
        "Slex",
        WINDOWS_EXE_NAME,
        CURRENT_VERSION,
    );
    GITHUB_OWNER.clone_into(&mut spec.publisher);
    spec.homepage = format!("https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}");
    spec.scheme.clear();
    spec.protected_data_dirs.push(slex_user_data_dir());
    spec
}

#[cfg(windows)]
fn windows_supervisor_config() -> rune_update::windows::supervisor::SupervisorConfig {
    rune_update::windows::supervisor::SupervisorConfig {
        product: Some(slex_product_spec()),
        ..Default::default()
    }
}

#[cfg(windows)]
fn is_verified_owned_install(
    exe: &std::path::Path,
    spec: &rune_update::win_install::ProductSpec,
) -> bool {
    let Some(root) = exe.parent() else {
        return false;
    };
    if !rune_update::win_install::has_receipt(spec, root) {
        return false;
    }
    let Some(registered_root) = rune_update::win_install::installed_root(spec) else {
        return false;
    };
    let norm = |p: &std::path::Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_ascii_lowercase()
    };
    norm(root) == norm(&registered_root)
}

/// Starts the background `rune-update` service targeting GitHub Releases for `TnZzZHlp/Slex`.
#[must_use]
pub fn start_updater(waker: Waker) -> UpdaterService {
    let updates_dir = default_updates_dir();
    let mut config = UpdaterConfig::new("Slex", CURRENT_VERSION)
        .with_updates_dir(updates_dir.clone())
        .with_user_agent(format!("Slex/{CURRENT_VERSION}"))
        .with_trust(TrustPolicy {
            ed25519_public_keys: vec![UPDATE_PUBLIC_KEY],
            signature_mode: SignatureMode::Required,
            enforce_monotonic_sequence: true,
            windows_publisher: WindowsPublisherPolicy::Disabled,
            ..Default::default()
        });
    "io.github.tnzzzhlp.slex".clone_into(&mut config.bundle_id);
    config.prewarm = false;
    config.auto_check = true;
    config.auto_install_on_ready = false;
    config.install_on_quit = false;

    let store: Arc<dyn UpdateStore> =
        Arc::new(FileUpdateStore::new(updates_dir.join("state.json")));

    #[cfg(windows)]
    let make: MakePlatform = {
        let cfg = config.clone();
        let store_for_platform = Arc::clone(&store);
        Box::new(move || {
            if cfg!(debug_assertions) && std::env::var_os("SLEX_ENABLE_DEV_UPDATER").is_none() {
                tracing::info!("updater: disabled in debug build");
                return None;
            }
            let exe = std::env::current_exe().ok()?;
            let spec = slex_product_spec();
            if !is_verified_owned_install(&exe, &spec) {
                tracing::info!(
                    "updater: disabled for unowned/portable executable at {}",
                    exe.display()
                );
                return None;
            }
            let feed = Arc::new(rune_update::feed::GitHubReleasesFeed::latest_download(
                GITHUB_OWNER,
                GITHUB_REPO,
            ));
            let transport = Arc::new(rune_update::transport::UreqTransport::new());
            let opts = rune_update::windows::WindowsOptions {
                product: Some(spec),
                external_installer_url: Some(RELEASES_LATEST_URL.to_owned()),
                force_owned: false,
                ..Default::default()
            };
            rune_update::windows::WindowsPlatform::build(
                &exe,
                cfg,
                feed,
                transport,
                Some(store_for_platform),
                None,
                opts,
            )
            .map(|platform| platform as Arc<dyn rune_update::platform::Platform>)
        })
    };

    #[cfg(not(windows))]
    let make: MakePlatform = Box::new(|| None);

    UpdaterService::start(&config, make, Some(store), None, None, Some(waker))
}

#[cfg(test)]
mod tests {
    use super::resolve_uninstall_autostart_root_with;
    use std::io;
    use std::path::{Path, PathBuf};

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[cfg(windows)]
    const TEST_ROOT: &str = r"C:\opt\slex";
    #[cfg(not(windows))]
    const TEST_ROOT: &str = "/opt/slex";

    #[cfg(windows)]
    const TEST_INSIDE_EXE: &str = r"C:\opt\slex\slex-ui.exe";
    #[cfg(not(windows))]
    const TEST_INSIDE_EXE: &str = "/opt/slex/slex-ui.exe";

    #[cfg(windows)]
    const TEST_OUTSIDE_EXE: &str = r"C:\tmp\rune-uninstall-123.exe";
    #[cfg(not(windows))]
    const TEST_OUTSIDE_EXE: &str = "/tmp/rune-uninstall-123.exe";

    fn fake_canon(p: &Path) -> io::Result<PathBuf> {
        if p == Path::new("./Slex") {
            return Ok(PathBuf::from(TEST_ROOT));
        }
        if p.is_absolute() {
            Ok(p.to_path_buf())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
        }
    }

    #[test]
    fn uninstall_autostart_root_strictly_validates_flags_containment_and_fail_closed() {
        let root = PathBuf::from(TEST_ROOT);
        let inside_exe = Path::new(TEST_INSIDE_EXE);
        let outside_exe = Path::new(TEST_OUTSIDE_EXE);

        // Regular `--uninstall` running inside install root defers cleanup to `--uninstall-cleanup`.
        assert_eq!(
            resolve_uninstall_autostart_root_with(
                &args(&["--uninstall"]),
                Some(inside_exe),
                fake_canon
            ),
            None
        );

        // Missing `current_exe` must fail closed even when `--root` is provided.
        assert_eq!(
            resolve_uninstall_autostart_root_with(
                &args(&["--uninstall", "--root", TEST_ROOT]),
                None,
                fake_canon
            ),
            None
        );

        // Relative `--root ./Slex` resolves to canonical absolute path.
        assert_eq!(
            resolve_uninstall_autostart_root_with(
                &args(&["--uninstall", "--root", "./Slex", "--quiet"]),
                Some(outside_exe),
                fake_canon
            ),
            Some((root.clone(), true))
        );

        // Uncanonicalizable path fails closed.
        assert_eq!(
            resolve_uninstall_autostart_root_with(
                &args(&["--uninstall", "--root", "./nonexistent"]),
                Some(outside_exe),
                fake_canon
            ),
            None
        );

        // Valid `--uninstall-cleanup` from temp dir resolves cleanly.
        assert_eq!(
            resolve_uninstall_autostart_root_with(
                &args(&["--uninstall-cleanup", "--wait", "4242", "--root", TEST_ROOT]),
                Some(outside_exe),
                fake_canon
            ),
            Some((root, true))
        );

        // Duplicate `--quiet`, malformed `--wait`, missing `--wait`, duplicate `--purge`,
        // inside-root cleanup, and unknown flags are all rejected.
        for bad in [
            args(&["--uninstall", "--root", TEST_ROOT, "--quiet", "--quiet"]),
            args(&["--uninstall", "--root", TEST_ROOT, "--purge", "--purge"]),
            args(&["--uninstall-cleanup", "--wait", "not-a-pid", "--root", TEST_ROOT]),
            args(&["--uninstall-cleanup", "--root", TEST_ROOT]),
            args(&["--uninstall", "--unknown-flag"]),
        ] {
            assert_eq!(
                resolve_uninstall_autostart_root_with(&bad, Some(outside_exe), fake_canon),
                None,
                "expected rejection for args {bad:?}"
            );
        }
        assert_eq!(
            resolve_uninstall_autostart_root_with(
                &args(&["--uninstall-cleanup", "--wait", "42", "--root", TEST_ROOT]),
                Some(inside_exe),
                fake_canon
            ),
            None
        );
    }
}
