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
        rune_update::win_install::cli::run_if_asked_with_product(
            || Some(slex_product_spec()),
            || Some(slex_user_data_dir()),
        );
        rune_update::windows::run_if_asked_with(windows_supervisor_config);
    }

    None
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
fn slex_product_spec() -> rune_update::win_install::ProductSpec {
    let mut spec =
        rune_update::win_install::ProductSpec::new("Slex", "Slex", "slex-ui.exe", CURRENT_VERSION);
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
