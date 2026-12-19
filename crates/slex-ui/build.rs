use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(slex_win_icon_res)");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let ico_path = manifest_dir.join("../../assets/icons/slex.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    if !ico_path.is_file() {
        println!(
            "cargo:warning=slex-ui: Windows icon not found at {}; skipping PE icon resource",
            ico_path.display()
        );
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());
    let rc_path = out_dir.join("slex-icon.rc");
    let escaped_ico = ico_path.to_string_lossy().replace('\\', "/");
    let rc_contents = format!("1 ICON \"{escaped_ico}\"\n");
    if let Err(e) = fs::write(&rc_path, rc_contents) {
        println!("cargo:warning=slex-ui: failed to write {}: {e}", rc_path.display());
        return;
    }

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    let linked = if target_env == "msvc" {
        compile_msvc_rc(&rc_path, &out_dir)
    } else {
        compile_gnu_windres(&rc_path, &out_dir, &target_arch)
    };

    if let Some(obj_path) = linked {
        println!("cargo:rustc-link-arg={}", obj_path.display());
        println!("cargo:rustc-cfg=slex_win_icon_res");
    } else {
        println!(
            "cargo:warning=slex-ui: no Windows resource compiler found; executable will fall back to runtime PNG icon"
        );
    }
}

fn compile_gnu_windres(rc_path: &Path, out_dir: &Path, target_arch: &str) -> Option<PathBuf> {
    let out_obj = out_dir.join("slex-icon.res.o");
    let prefixed = match target_arch {
        "x86_64" => "x86_64-w64-mingw32-windres",
        "aarch64" => "aarch64-w64-mingw32-windres",
        "x86" => "i686-w64-mingw32-windres",
        _ => "windres",
    };

    let candidates = [prefixed, "windres", "llvm-windres"];
    for tool in candidates {
        let status = Command::new(tool)
            .args(["-O", "coff"])
            .arg(rc_path)
            .arg(&out_obj)
            .status();
        if matches!(status, Ok(s) if s.success()) && out_obj.is_file() {
            return Some(out_obj);
        }
    }
    None
}

fn compile_msvc_rc(rc_path: &Path, out_dir: &Path) -> Option<PathBuf> {
    let out_res = out_dir.join("slex-icon.res");
    for tool in ["rc.exe", "rc", "llvm-rc"] {
        let status = Command::new(tool)
            .arg("/fo")
            .arg(&out_res)
            .arg(rc_path)
            .status();
        if matches!(status, Ok(s) if s.success()) && out_res.is_file() {
            return Some(out_res);
        }
    }
    None
}
