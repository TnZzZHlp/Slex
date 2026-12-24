use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::io::{Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::StreamExt;
use reqwest::Client;
use reqwest::header::USER_AGENT;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::config::{ModelDownloadSource, PaddleOcrModelVariant};
use crate::error::{CoreError, CoreResult};

pub const ORT_VERSION: &str = "1.22.0";

/// Hard upper bounds on downloaded / extracted files to prevent disk or memory exhaustion.
const MAX_YAML_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ONNX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ORT_ARCHIVE_BYTES: u64 = 160 * 1024 * 1024;
const MAX_EXTRACTED_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 4096;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Official verified SHA-256 digests for `PP-OCRv6_small` and `PP-OCRv6_tiny` ONNX assets.
#[derive(Debug, Clone, Copy)]
pub struct ModelFileSpec {
    pub repo: &'static str,
    pub filename: &'static str,
    pub sha256: &'static str,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct VariantModelSpecs {
    pub det_yml: ModelFileSpec,
    pub det_onnx: ModelFileSpec,
    pub rec_yml: ModelFileSpec,
    pub rec_onnx: ModelFileSpec,
}

impl VariantModelSpecs {
    pub const fn for_variant(variant: PaddleOcrModelVariant) -> Self {
        match variant {
            PaddleOcrModelVariant::Small => Self {
                det_yml: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_small_det_onnx",
                    filename: "inference.yml",
                    sha256: "193f435274bf9f0b5f71a929bbfbcf148282df7e633b34e7c373e8f44741b516",
                    max_bytes: MAX_YAML_BYTES,
                },
                det_onnx: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_small_det_onnx",
                    filename: "inference.onnx",
                    sha256: "d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e",
                    max_bytes: MAX_ONNX_BYTES,
                },
                rec_yml: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_small_rec_onnx",
                    filename: "inference.yml",
                    sha256: "ab078671bb49f06228eadccd34f1bb501e157f7a047095ffb943ba81512c77d1",
                    max_bytes: MAX_YAML_BYTES,
                },
                rec_onnx: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_small_rec_onnx",
                    filename: "inference.onnx",
                    sha256: "5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634",
                    max_bytes: MAX_ONNX_BYTES,
                },
            },
            PaddleOcrModelVariant::Tiny => Self {
                det_yml: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_tiny_det_onnx",
                    filename: "inference.yml",
                    sha256: "3ac018be6f97499a08faa3bbdeb33640968d9307f6736d152902747a9f259593",
                    max_bytes: MAX_YAML_BYTES,
                },
                det_onnx: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_tiny_det_onnx",
                    filename: "inference.onnx",
                    sha256: "193bab7a04fca699a6c82e6abb5b81bdb28177f0abd4062552b04908dafb19f8",
                    max_bytes: MAX_ONNX_BYTES,
                },
                rec_yml: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_tiny_rec_onnx",
                    filename: "inference.yml",
                    sha256: "66170210bad538e83fff3c4a3867e547d6bf20b50d64b20347c4b913f3034ea1",
                    max_bytes: MAX_YAML_BYTES,
                },
                rec_onnx: ModelFileSpec {
                    repo: "PaddlePaddle/PP-OCRv6_tiny_rec_onnx",
                    filename: "inference.onnx",
                    sha256: "9ef676d6ed3c88256a2d92c640c44f25b0c40947e111b14b8be8f594091563e6",
                    max_bytes: MAX_ONNX_BYTES,
                },
            },
        }
    }
}

/// Deterministic version digest for cache fingerprinting (changes when pinned weights or pipeline change).
pub const fn variant_cache_digest(variant: PaddleOcrModelVariant) -> &'static str {
    match variant {
        PaddleOcrModelVariant::Small => {
            "ppocrv6-small-v2:d73e0058:5435fd74"
        }
        PaddleOcrModelVariant::Tiny => {
            "ppocrv6-tiny-v2:193bab7a:9ef676d6"
        }
    }
}

/// Verified ONNX Runtime release archive descriptor with pinned archive & extracted dylib SHA-256.
#[derive(Debug, Clone, Copy)]
pub struct OrtReleaseAsset {
    pub url: &'static str,
    pub is_zip: bool,
    pub archive_sha256: &'static str,
    pub dylib_sha256: &'static str,
}

/// Readiness & disk footprint for a single PP-OCRv6 model variant (`small` or `tiny`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PaddleOcrVariantStatus {
    pub ready: bool,
    pub size_bytes: u64,
}

/// Snapshot of local ONNX Runtime and PP-OCRv6 model assets on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PaddleOcrModelsSnapshot {
    pub runtime_ready: bool,
    pub runtime_size_bytes: u64,
    pub small: PaddleOcrVariantStatus,
    pub tiny: PaddleOcrVariantStatus,
}

impl PaddleOcrModelsSnapshot {
    pub const fn variant_status(self, variant: PaddleOcrModelVariant) -> PaddleOcrVariantStatus {
        match variant {
            PaddleOcrModelVariant::Small => self.small,
            PaddleOcrModelVariant::Tiny => self.tiny,
        }
    }

    pub const fn is_variant_runnable(self, variant: PaddleOcrModelVariant) -> bool {
        self.runtime_ready && self.variant_status(variant).ready
    }
}

/// Resolved file paths for one PP-OCRv6 variant's detection and recognition ONNX assets.
#[derive(Debug, Clone)]
pub struct VariantModelPaths {
    pub det_onnx: PathBuf,
    pub det_yml: PathBuf,
    pub rec_onnx: PathBuf,
    pub rec_yml: PathBuf,
}

impl VariantModelPaths {
    pub fn for_variant(models_dir: &Path, variant: PaddleOcrModelVariant) -> Self {
        let base = models_dir.join(variant.as_str());
        Self {
            det_onnx: base.join("det").join("inference.onnx"),
            det_yml: base.join("det").join("inference.yml"),
            rec_onnx: base.join("rec").join("inference.onnx"),
            rec_yml: base.join("rec").join("inference.yml"),
        }
    }

    pub fn files_with_specs(&self, variant: PaddleOcrModelVariant) -> [(&Path, ModelFileSpec); 4] {
        let specs = VariantModelSpecs::for_variant(variant);
        [
            (self.det_yml.as_path(), specs.det_yml),
            (self.det_onnx.as_path(), specs.det_onnx),
            (self.rec_yml.as_path(), specs.rec_yml),
            (self.rec_onnx.as_path(), specs.rec_onnx),
        ]
    }
}

/// Expected shared library filename for ONNX Runtime on the current OS.
pub const fn ort_dylib_filename() -> &'static str {
    if cfg!(target_os = "windows") {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    }
}

/// Verified ONNX Runtime dynamic library handle bound to an immutable verified snapshot,
/// eliminating TOCTOU path replacement or concurrent modification before `ort::init_from`.
pub struct VerifiedOrtDylib {
    load_path: PathBuf,
    canonical_path: PathBuf,
    cleanup_path: Option<PathBuf>,
    lock_file: Option<File>,
}

impl VerifiedOrtDylib {
    /// Path passed directly to `ort::init_from` (on Linux, `/proc/self/fd/<fd>` of an unlinked snapshot).
    pub fn load_path(&self) -> &Path {
        &self.load_path
    }

    /// Logical path on disk (for diagnostics/logging).
    pub fn display_path(&self) -> &Path {
        &self.canonical_path
    }
}

impl Drop for VerifiedOrtDylib {
    fn drop(&mut self) {
        self.lock_file.take();
        if let Some(path) = self.cleanup_path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Verifies the managed ONNX Runtime binary without staging a loadable snapshot (used for status checks).
pub fn resolve_ort_dylib_path(models_dir: &Path) -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("ORT_DYLIB_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let asset = ort_release_asset().ok()?;
    let managed = models_dir.join("runtime").join(ort_dylib_filename());
    if verify_file_sha256(&managed, asset.dylib_sha256, MAX_EXTRACTED_ENTRY_BYTES).is_ok() {
        Some(managed)
    } else {
        None
    }
}

/// Opens and verifies the ONNX Runtime dynamic library, returning an immutable verified handle
/// suitable for passing directly into `ort::init_from`.
///
/// - On Linux: copies the managed library into a private `0o500` snapshot while computing SHA-256
///   against the pinned official constant, opens a read-only descriptor, immediately `unlink`s the
///   snapshot path so no other process can open or mutate the inode by path, and fails closed if
///   `/proc/self/fd/<fd>` is unavailable (never falling back to the mutable path).
/// - On Windows: verifies parent directories are not symlinks/reparse points, stages a private
///   snapshot, re-opens it with `FILE_SHARE_READ` (`0x1`, blocking concurrent writes/deletes/renames),
///   re-verifies SHA-256 on the locked handle, and holds the handle across `ort::init_from`.
/// - On macOS: verifies parent directories are not symlinks, stages a private `0o500` read-only
///   snapshot, verifies SHA-256 on the opened handle, and cleans up after loading.
pub fn open_verified_ort_dylib(models_dir: &Path) -> CoreResult<VerifiedOrtDylib> {
    if let Ok(env_path) = std::env::var("ORT_DYLIB_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(VerifiedOrtDylib {
                    load_path: p.clone(),
                    canonical_path: p,
                    cleanup_path: None,
                    lock_file: None,
                });
            }
        }
    }

    let asset = ort_release_asset()?;
    let runtime_dir = models_dir.join("runtime");
    verify_no_symlink_components(&runtime_dir)?;
    ensure_private_dir(&runtime_dir)?;

    let managed = runtime_dir.join(ort_dylib_filename());
    let meta = fs::symlink_metadata(&managed).map_err(|_| {
        CoreError::Ocr(
            "未找到已校验的 ONNX Runtime 运行时库，请在设置 → OCR 中点击「下载模型」".into(),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
        return Err(CoreError::Ocr(
            "ONNX Runtime 运行时文件无效或为符号链接，请重新下载".into(),
        ));
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        // Create a 0o600 snapshot file and immediately unlink it BEFORE copying or hashing,
        // so the verified bytes live exclusively on an unreachable anonymous inode.
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let snap_path = runtime_dir.join(format!(".ort-snap.{pid}.{seq}.tmp"));
        let mut snap_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&snap_path)?;
        fs::remove_file(&snap_path)?;

        let mut src_file = File::open(&managed)?;
        let staged_sha = copy_bounded_cancellable(
            &mut src_file,
            &mut snap_file,
            MAX_EXTRACTED_ENTRY_BYTES,
            &CancellationToken::new(),
        )?;
        drop(src_file);
        if !staged_sha.eq_ignore_ascii_case(asset.dylib_sha256) {
            return Err(CoreError::Ocr(
                "ONNX Runtime 运行时完整性校验失败，请重新下载".into(),
            ));
        }

        // Re-verify from the unlinked descriptor itself before passing `/proc/self/fd/<fd>` to `ort`.
        snap_file.seek(SeekFrom::Start(0))?;
        let rechecked_sha = compute_reader_sha256(&mut snap_file, MAX_EXTRACTED_ENTRY_BYTES)?;
        if !rechecked_sha.eq_ignore_ascii_case(asset.dylib_sha256) {
            return Err(CoreError::Ocr(
                "ONNX Runtime 运行时快照二次校验失败，已中止加载".into(),
            ));
        }

        let fd_path = PathBuf::from(format!("/proc/self/fd/{}", snap_file.as_raw_fd()));
        if !fd_path.exists() {
            return Err(CoreError::Ocr(
                "当前 Linux 环境未挂载 /proc/self/fd，无法安全加载已校验的 ONNX Runtime".into(),
            ));
        }
        Ok(VerifiedOrtDylib {
            load_path: fd_path,
            canonical_path: managed,
            cleanup_path: None,
            lock_file: Some(snap_file),
        })
    }

    #[cfg(not(target_os = "linux"))]
    {
        // Stage into a private unique snapshot while hashing against the pinned official SHA-256.
        let (mut snap_guard, mut snap_file) = TempFileGuard::create_near(&managed)?;
        let mut src_file = File::open(&managed)?;
        let staged_sha = copy_bounded_cancellable(
            &mut src_file,
            &mut snap_file,
            MAX_EXTRACTED_ENTRY_BYTES,
            &CancellationToken::new(),
        )?;
        drop(src_file);
        drop(snap_file);

        if !staged_sha.eq_ignore_ascii_case(asset.dylib_sha256) {
            return Err(CoreError::Ocr(
                "ONNX Runtime 运行时完整性校验失败，请重新下载".into(),
            ));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(snap_guard.path(), fs::Permissions::from_mode(0o500))?;
        }

        let mut locked_ro = open_readonly_locked(snap_guard.path())?;
        let locked_sha = compute_reader_sha256(&mut locked_ro, MAX_EXTRACTED_ENTRY_BYTES)?;
        if !locked_sha.eq_ignore_ascii_case(asset.dylib_sha256) {
            return Err(CoreError::Ocr(
                "ONNX Runtime 运行时快照二次校验失败，已中止加载".into(),
            ));
        }

        let snap_path = snap_guard.path().to_path_buf();
        snap_guard.committed = true;
        Ok(VerifiedOrtDylib {
            load_path: snap_path.clone(),
            canonical_path: managed,
            cleanup_path: Some(snap_path),
            lock_file: Some(locked_ro),
        })
    }
}

fn verify_no_symlink_components(dir: &Path) -> CoreResult<()> {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        cur.push(comp);
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let meta = fs::symlink_metadata(&cur).map_err(|e| {
            CoreError::Ocr(format!(
                "无法验证 ONNX Runtime 路径组件安全性 ({}): {e}",
                cur.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(CoreError::Ocr(format!(
                "拒绝从包含符号链接的路径加载 ONNX Runtime: {}",
                cur.display()
            )));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err(CoreError::Ocr(format!(
                    "拒绝从包含重解析点的路径加载 ONNX Runtime: {}",
                    cur.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn open_readonly_locked(path: &Path) -> CoreResult<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (0x1): allow LoadLibrary/readers while denying concurrent write/delete/rename.
        opts.share_mode(0x1);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0);
    }
    Ok(opts.open(path)?)
}

/// Returns the direct download URL for a file inside a `PaddleOCR` ONNX repo.
pub fn model_file_url(repo: &str, filename: &str, source: ModelDownloadSource) -> String {
    match source {
        ModelDownloadSource::ModelScope => {
            format!("https://modelscope.cn/models/{repo}/resolve/master/{filename}")
        }
        ModelDownloadSource::HuggingFace => {
            format!("https://huggingface.co/{repo}/resolve/main/{filename}")
        }
    }
}

/// Returns the official ONNX Runtime release archive descriptor matching this OS/architecture.
pub fn ort_release_asset() -> CoreResult<OrtReleaseAsset> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok(OrtReleaseAsset {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-win-x64-1.22.0.zip",
            is_zip: true,
            archive_sha256: "174c616efc0271194488642a72f1a514e01487da4dfe84c49296d66e40ebe0da",
            dylib_sha256: "579b636403983254346a5c1d80bd28f1519cd1e284cd204f8d4ff41f8d711559",
        }),
        ("windows", "aarch64") => Ok(OrtReleaseAsset {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-win-arm64-1.22.0.zip",
            is_zip: true,
            archive_sha256: "7008f7ff82f8e7de563a22f2b590e08e706a1289eba606b93de2b56edfb1e04b",
            dylib_sha256: "79281671a386ed1baab9dbdbb09fe55f99577011472e9526cf9d0b468bb6bcc7",
        }),
        ("linux", "x86_64") => Ok(OrtReleaseAsset {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-linux-x64-1.22.0.tgz",
            is_zip: false,
            archive_sha256: "8344d55f93d5bc5021ce342db50f62079daf39aaafb5d311a451846228be49b3",
            dylib_sha256: "3da6146e14e7b8aaec625dde11d6114c7457c87a5f93d744897da8781e35c673",
        }),
        ("linux", "aarch64") => Ok(OrtReleaseAsset {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-linux-aarch64-1.22.0.tgz",
            is_zip: false,
            archive_sha256: "bb76395092d150b52c7092dc6b8f2fe4d80f0f3bf0416d2f269193e47e24702",
            dylib_sha256: "0afd69a0ae38c5099fd0e8604dda398ac43dee67cd9c6394b5142b19e82528de",
        }),
        ("macos", "aarch64") => Ok(OrtReleaseAsset {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-osx-arm64-1.22.0.tgz",
            is_zip: false,
            archive_sha256: "cab6dcbd77e7ec775390e7b73a8939d45fec3379b017c7cb74f5b204c1a1cc07",
            dylib_sha256: "2b885992d3d6fa4130d39ec84a80d7504ff52750027c547bb22c86165f19406a",
        }),
        ("macos", "x86_64") => Ok(OrtReleaseAsset {
            url: "https://github.com/microsoft/onnxruntime/releases/download/v1.22.0/onnxruntime-osx-x86_64-1.22.0.tgz",
            is_zip: false,
            archive_sha256: "e4ec94a7696de74fb1b12846569aa94e499958af6ffa186022cfde16c9d617f0",
            dylib_sha256: "283e595e61cf65df7a6b1d59a1616cbd35c8b6399dd90d799d99b71a3ff83160",
        }),
        (os, arch) => Err(CoreError::Ocr(format!(
            "当前平台 ({os}/{arch}) 暂不支持自动下载 ONNX Runtime，请手动设置 ORT_DYLIB_PATH 环境变量"
        ))),
    }
}

fn ensure_private_dir(dir: &Path) -> CoreResult<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let mode = fs::symlink_metadata(dir)?.permissions().mode();
        if (mode & 0o077) != 0 {
            return Err(CoreError::Ocr(format!(
                "本地模型目录权限不安全 ({:o})，要求仅当前用户可访问: {}",
                mode & 0o777,
                dir.display()
            )));
        }
    }
    Ok(())
}

fn file_len(path: &Path) -> u64 {
    fs::symlink_metadata(path).map_or(0, |m| {
        if !m.file_type().is_symlink() && m.is_file() {
            m.len()
        } else {
            0
        }
    })
}

fn compute_reader_sha256<R: Read>(reader: &mut R, max_bytes: u64) -> CoreResult<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(CoreError::Ocr(format!(
                "读取文件超过最大允许体积 ({max_bytes} bytes)"
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn compute_file_sha256(path: &Path, max_bytes: u64) -> CoreResult<String> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CoreError::Ocr(format!(
            "拒绝读取非普通文件或符号链接: {}",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(CoreError::Ocr(format!(
            "文件体积超限 ({} bytes > {} bytes): {}",
            meta.len(),
            max_bytes,
            path.display()
        )));
    }
    let mut file = File::open(path)?;
    compute_reader_sha256(&mut file, max_bytes)
}

fn verify_file_sha256(path: &Path, expected_hex: &str, max_bytes: u64) -> CoreResult<()> {
    let actual = compute_file_sha256(path, max_bytes)?;
    if !actual.eq_ignore_ascii_case(expected_hex) {
        return Err(CoreError::Ocr(format!(
            "文件完整性校验失败 ({}): 期望 {expected_hex}, 实际 {actual}",
            path.display()
        )));
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// RAII temporary file guard with unique filename (`create_new(true)`) that cleans up on drop
/// unless explicitly committed via `commit_to`.
struct TempFileGuard {
    path: PathBuf,
    committed: bool,
}

impl TempFileGuard {
    fn create_near(dest: &Path) -> CoreResult<(Self, File)> {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        ensure_private_dir(parent)?;
        let fname = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("asset");
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{fname}.{pid}.{seq}.tmp"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        Ok((
            Self {
                path: tmp_path,
                committed: false,
            },
            file,
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn commit_to(mut self, dest: &Path) -> CoreResult<()> {
        fs::rename(&self.path, dest)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn inspect_variant(models_dir: &Path, variant: PaddleOcrModelVariant) -> PaddleOcrVariantStatus {
    let paths = VariantModelPaths::for_variant(models_dir, variant);
    let pairs = paths.files_with_specs(variant);
    let size_bytes: u64 = pairs.iter().map(|(p, _)| file_len(p)).sum();
    let ready = pairs
        .iter()
        .all(|(p, spec)| verify_file_sha256(p, spec.sha256, spec.max_bytes).is_ok());
    PaddleOcrVariantStatus { ready, size_bytes }
}

/// Inspects ONNX Runtime and both PP-OCRv6 model variants on disk (including SHA-256 verification).
pub fn inspect_models_snapshot(models_dir: &Path) -> PaddleOcrModelsSnapshot {
    let runtime_path = resolve_ort_dylib_path(models_dir);
    let (runtime_ready, runtime_size_bytes) =
        runtime_path.map_or((false, 0), |p| (true, file_len(&p)));
    PaddleOcrModelsSnapshot {
        runtime_ready,
        runtime_size_bytes,
        small: inspect_variant(models_dir, PaddleOcrModelVariant::Small),
        tiny: inspect_variant(models_dir, PaddleOcrModelVariant::Tiny),
    }
}

/// Deletes the local ONNX model files for `variant` to reclaim disk space.
pub fn delete_variant_models(models_dir: &Path, variant: PaddleOcrModelVariant) -> CoreResult<()> {
    let dir = models_dir.join(variant.as_str());
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

/// Progress update emitted while downloading ONNX Runtime or PP-OCRv6 model files.
#[derive(Debug, Clone)]
pub struct DownloadProgressUpdate {
    pub stage: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// Downloads the ONNX Runtime shared library (if missing or corrupted) and all 4 verified files
/// (`det` + `rec` ONNX & YAML) for `variant`, streaming atomically into `models_dir`.
pub async fn download_variant_and_runtime<F>(
    http: &Client,
    models_dir: &Path,
    variant: PaddleOcrModelVariant,
    source: ModelDownloadSource,
    cancel: &CancellationToken,
    mut on_progress: F,
) -> CoreResult<PaddleOcrModelsSnapshot>
where
    F: FnMut(DownloadProgressUpdate),
{
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    ensure_private_dir(models_dir)?;

    // 1. Ensure ONNX Runtime shared library is available and verified.
    if resolve_ort_dylib_path(models_dir).is_none() {
        let asset = ort_release_asset()?;
        let runtime_dir = models_dir.join("runtime");
        ensure_private_dir(&runtime_dir)?;
        let stage = format!("下载 ONNX Runtime {ORT_VERSION}");
        let archive_guard = download_to_temp_verified(
            http,
            asset.url,
            &runtime_dir.join(if asset.is_zip {
                "ort-archive.zip"
            } else {
                "ort-archive.tgz"
            }),
            asset.archive_sha256,
            MAX_ORT_ARCHIVE_BYTES,
            &stage,
            cancel,
            &mut on_progress,
        )
        .await?;

        on_progress(DownloadProgressUpdate {
            stage: "解压 ONNX Runtime 运行时".into(),
            downloaded_bytes: 0,
            total_bytes: None,
        });

        let out_dir = runtime_dir.clone();
        let expected_dylib_sha = asset.dylib_sha256;
        let cancel_extract = cancel.clone();
        let extract_res = tokio::task::spawn_blocking(move || {
            let res = if asset.is_zip {
                extract_ort_from_zip(
                    archive_guard.path(),
                    &out_dir,
                    expected_dylib_sha,
                    &cancel_extract,
                )
            } else {
                extract_ort_from_tgz(
                    archive_guard.path(),
                    &out_dir,
                    expected_dylib_sha,
                    &cancel_extract,
                )
            };
            drop(archive_guard);
            res
        })
        .await
        .map_err(|e| CoreError::Ocr(format!("解压 ONNX Runtime 任务失败: {e}")))?;
        extract_res?;
    }

    // 2. Download det + rec ONNX and inference.yml files with SHA-256 verification.
    let paths = VariantModelPaths::for_variant(models_dir, variant);
    let specs = VariantModelSpecs::for_variant(variant);
    let downloads = [
        (
            specs.det_yml,
            paths.det_yml.as_path(),
            format!("下载 {} 检测配置", variant.short_label()),
        ),
        (
            specs.det_onnx,
            paths.det_onnx.as_path(),
            format!("下载 {} 检测模型", variant.short_label()),
        ),
        (
            specs.rec_yml,
            paths.rec_yml.as_path(),
            format!("下载 {} 识别字典", variant.short_label()),
        ),
        (
            specs.rec_onnx,
            paths.rec_onnx.as_path(),
            format!("下载 {} 识别模型", variant.short_label()),
        ),
    ];

    for (spec, dest, stage) in downloads {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        if verify_file_sha256(dest, spec.sha256, spec.max_bytes).is_ok() {
            continue;
        }
        let url = model_file_url(spec.repo, spec.filename, source);
        let tmp_guard = download_to_temp_verified(
            http,
            &url,
            dest,
            spec.sha256,
            spec.max_bytes,
            &stage,
            cancel,
            &mut on_progress,
        )
        .await?;
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        tmp_guard.commit_to(dest)?;
    }

    Ok(inspect_models_snapshot(models_dir))
}

#[allow(clippy::too_many_arguments)]
async fn download_to_temp_verified<F>(
    http: &Client,
    url: &str,
    dest_hint: &Path,
    expected_sha256: &str,
    max_bytes: u64,
    stage: &str,
    cancel: &CancellationToken,
    on_progress: &mut F,
) -> CoreResult<TempFileGuard>
where
    F: FnMut(DownloadProgressUpdate),
{
    let response = tokio::select! {
        () = cancel.cancelled() => return Err(CoreError::Cancelled),
        res = http
            .get(url)
            .header(USER_AGENT, "Slex-PaddleOCR/1.0 (compatible; ModelScope-Client)")
            .send() => res.map_err(|e| CoreError::Network(format!("{stage} 失败: {e}")))?,
    };

    let status = response.status();
    if !status.is_success() {
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            body: format!("{stage} HTTP {}", status.as_u16()),
        });
    }

    let total_bytes = response.content_length();
    if let Some(declared) = total_bytes
        && declared > max_bytes
    {
        return Err(CoreError::Ocr(format!(
            "{stage} 文件体积超限 ({declared} bytes > {max_bytes} bytes)"
        )));
    }

    let (guard, mut file) = TempFileGuard::create_near(dest_hint)?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_reported: u64 = 0;

    on_progress(DownloadProgressUpdate {
        stage: stage.to_string(),
        downloaded_bytes: 0,
        total_bytes,
    });

    let mut stream = response.bytes_stream();
    loop {
        let next_chunk = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            chunk = stream.next() => chunk,
        };
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|e| CoreError::Network(format!("{stage} 流中断: {e}")))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > max_bytes {
            return Err(CoreError::Ocr(format!(
                "{stage} 下载体积超过上限 ({max_bytes} bytes)"
            )));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)?;
        if downloaded.saturating_sub(last_reported) >= 128 * 1024
            || total_bytes.is_some_and(|t| downloaded >= t)
        {
            last_reported = downloaded;
            on_progress(DownloadProgressUpdate {
                stage: stage.to_string(),
                downloaded_bytes: downloaded,
                total_bytes,
            });
        }
    }

    if downloaded == 0 {
        return Err(CoreError::Ocr(format!("{stage} 下载结果为空文件")));
    }

    let actual_sha = hex_lower(&hasher.finalize());
    if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
        return Err(CoreError::Ocr(format!(
            "{stage} SHA-256 校验失败（可能镜像文件已损坏或被篡改）"
        )));
    }

    file.sync_all()?;
    drop(file);

    on_progress(DownloadProgressUpdate {
        stage: stage.to_string(),
        downloaded_bytes: downloaded,
        total_bytes: total_bytes.or(Some(downloaded)),
    });
    Ok(guard)
}

fn copy_bounded_cancellable<R: Read>(
    reader: &mut R,
    writer: &mut File,
    max_bytes: u64,
    cancel: &CancellationToken,
) -> CoreResult<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(CoreError::Ocr(format!(
                "解压条目超过最大允许体积 ({max_bytes} bytes)"
            )));
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
    }
    if total == 0 {
        return Err(CoreError::Ocr("解压条目为空文件".into()));
    }
    writer.sync_all()?;
    Ok(hex_lower(&hasher.finalize()))
}

fn extract_ort_from_zip(
    archive_path: &Path,
    out_dir: &Path,
    expected_dylib_sha: &str,
    cancel: &CancellationToken,
) -> CoreResult<()> {
    let file = File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| CoreError::Ocr(format!("打开 ONNX Runtime ZIP 失败: {e}")))?;

    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(CoreError::Ocr("ONNX Runtime ZIP 条目数量超过安全上限".into()));
    }

    let target_name = ort_dylib_filename();
    let mut extracted_main = false;

    for i in 0..archive.len() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let mut entry = archive
            .by_index(i)
            .map_err(|e| CoreError::Ocr(format!("读取 ZIP 条目失败: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let Some(fname) = enclosed.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_main = fname.eq_ignore_ascii_case(target_name);
        let is_shared_provider = fname.eq_ignore_ascii_case("onnxruntime_providers_shared.dll");
        if is_main || is_shared_provider {
            let dest = out_dir.join(fname);
            let (guard, mut out) = TempFileGuard::create_near(&dest)?;
            let sha = copy_bounded_cancellable(
                &mut entry,
                &mut out,
                MAX_EXTRACTED_ENTRY_BYTES,
                cancel,
            )?;
            drop(out);
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if is_main && !sha.eq_ignore_ascii_case(expected_dylib_sha) {
                return Err(CoreError::Ocr(format!(
                    "解压后的 {target_name} SHA-256 校验失败"
                )));
            }
            guard.commit_to(&dest)?;
            if is_main {
                extracted_main = true;
            }
        }
    }

    if !extracted_main {
        return Err(CoreError::Ocr(format!(
            "ONNX Runtime 压缩包中未找到 {target_name}"
        )));
    }
    Ok(())
}

fn extract_ort_from_tgz(
    archive_path: &Path,
    out_dir: &Path,
    expected_dylib_sha: &str,
    cancel: &CancellationToken,
) -> CoreResult<()> {
    let file = File::open(archive_path)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let target_name = ort_dylib_filename();
    let mut extracted_main = false;

    let entries = archive
        .entries()
        .map_err(|e| CoreError::Ocr(format!("读取 ONNX Runtime TGZ 失败: {e}")))?;

    for (count, entry_res) in entries.enumerate() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        if count >= MAX_ARCHIVE_ENTRIES {
            return Err(CoreError::Ocr("ONNX Runtime TGZ 条目数量超过安全上限".into()));
        }
        let mut entry = entry_res
            .map_err(|e| CoreError::Ocr(format!("解析 TGZ 条目失败: {e}")))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| CoreError::Ocr(format!("读取 TGZ 路径失败: {e}")))?;
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        let is_linux_so = cfg!(target_os = "linux")
            && (fname == "libonnxruntime.so" || fname.starts_with("libonnxruntime.so."));
        let is_macos_dylib = cfg!(target_os = "macos")
            && (fname == "libonnxruntime.dylib"
                || (fname.starts_with("libonnxruntime.")
                    && Path::new(fname)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("dylib"))));

        if is_linux_so || is_macos_dylib {
            let dest = out_dir.join(target_name);
            let (guard, mut out) = TempFileGuard::create_near(&dest)?;
            let sha = copy_bounded_cancellable(
                &mut entry,
                &mut out,
                MAX_EXTRACTED_ENTRY_BYTES,
                cancel,
            )?;
            drop(out);
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if !sha.eq_ignore_ascii_case(expected_dylib_sha) {
                return Err(CoreError::Ocr(format!(
                    "解压后的 {target_name} SHA-256 校验失败"
                )));
            }
            guard.commit_to(&dest)?;
            extracted_main = true;
            break;
        }
    }

    if !extracted_main {
        return Err(CoreError::Ocr(format!(
            "ONNX Runtime 压缩包中未找到 {target_name}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn builds_expected_download_urls() {
        assert_eq!(
            model_file_url(
                PaddleOcrModelVariant::Small.det_repo(),
                "inference.onnx",
                ModelDownloadSource::ModelScope
            ),
            "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/master/inference.onnx"
        );
        assert_eq!(
            model_file_url(
                PaddleOcrModelVariant::Tiny.rec_repo(),
                "inference.yml",
                ModelDownloadSource::HuggingFace
            ),
            "https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/main/inference.yml"
        );
    }

    #[test]
    fn rejects_unverified_or_corrupted_model_and_runtime_files() {
        let dir = tempdir().unwrap();
        let tiny = VariantModelPaths::for_variant(dir.path(), PaddleOcrModelVariant::Tiny);
        for (p, _) in tiny.files_with_specs(PaddleOcrModelVariant::Tiny) {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"corrupted-html-error-page").unwrap();
        }
        // Corrupted files must NOT be reported as ready, but size_bytes is reported so UI can delete them.
        let snap = inspect_models_snapshot(dir.path());
        assert!(!snap.tiny.ready);
        assert!(snap.tiny.size_bytes > 0);
        assert!(!snap.runtime_ready);

        // Managed runtime binary whose SHA-256 does not match the pinned official constant is rejected,
        // even if an attacker writes a forged sidecar digest file next to it.
        let runtime_lib = dir.path().join("runtime").join(ort_dylib_filename());
        fs::create_dir_all(runtime_lib.parent().unwrap()).unwrap();
        fs::write(&runtime_lib, b"fake-binary").unwrap();
        let forged_sha = compute_file_sha256(&runtime_lib, 1024).unwrap();
        fs::write(dir.path().join("runtime").join(".ort-dylib.sha256"), forged_sha).unwrap();
        assert!(resolve_ort_dylib_path(dir.path()).is_none());

        delete_variant_models(dir.path(), PaddleOcrModelVariant::Tiny).unwrap();
        let snap2 = inspect_models_snapshot(dir.path());
        assert_eq!(snap2.tiny.size_bytes, 0);
    }

    #[test]
    fn temp_file_guard_cleans_up_on_drop_and_uses_unique_names() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("inference.onnx");
        let tmp_path = {
            let (g1, _f1) = TempFileGuard::create_near(&target).unwrap();
            let (g2, _f2) = TempFileGuard::create_near(&target).unwrap();
            assert_ne!(g1.path(), g2.path());
            assert!(g1.path().is_file());
            g1.path().to_path_buf()
        };
        assert!(!tmp_path.exists());
    }
}
