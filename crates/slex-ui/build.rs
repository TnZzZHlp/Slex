use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(slex_win_icon_res)");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_owned());
    let icon = Path::new("../../assets/icons/slex.ico");
    let manifest = Path::new("../../installer/windows/slex.manifest");
    let resources = rune_update::win_install::resources::Resources::new(
        icon,
        manifest,
        "slex-ui.exe",
        &version,
    )
    .names("Slex", "Slex", "TnZzZHlp");

    if let Err(err) = rune_update::win_install::resources::embed(&resources) {
        panic!("failed to embed Windows resources: {err}");
    }
    println!("cargo::rustc-cfg=slex_win_icon_res");
}
