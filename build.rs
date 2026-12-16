use std::{env, fs, path::Path, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/app.rc");
    println!("cargo:rerun-if-changed=resources/4KVRC_Logo.ico");
    println!("cargo:rerun-if-changed=resources/placeholder.ico");
    println!("cargo:rerun-if-changed=resources");
    println!("cargo:rerun-if-changed=tools");
    println!("cargo:rerun-if-env-changed=VRC4K_PLACEHOLDER_ICON");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // ロゴ (4KVRC_Logo.ico) は Apache License 2.0 の対象外 (NOTICE を参照)。
        // ロゴが無いとき、または VRC4K_PLACEHOLDER_ICON=1 のときは、代わりのアイコンでビルドする
        let logo = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources").join("4KVRC_Logo.ico");
        let forced = env::var_os("VRC4K_PLACEHOLDER_ICON").is_some_and(|v| !v.is_empty() && v != "0");
        let macros: &[&str] = if forced || !logo.is_file() { &["VRC4K_PLACEHOLDER_ICON"] } else { &[] };
        if !macros.is_empty() {
            println!("cargo:warning=Building with the placeholder icon (resources/placeholder.ico).");
        }
        embed_resource::compile("resources/app.rc", macros)
            .manifest_required()
            .unwrap();
    }

    copy_tools_next_to_binaries();
}

/// `cargo run` / `cargo test` でも同梱ツールを見つけられるよう、
/// tools フォルダを target/<profile>/tools にコピーする。
fn copy_tools_next_to_binaries() {
    let Some(profile_dir) = profile_dir() else { return };
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools");
    let Ok(entries) = fs::read_dir(&source) else { return };
    let destination = profile_dir.join("tools");
    if fs::create_dir_all(&destination).is_err() {
        return;
    }
    for entry in entries.flatten() {
        let from = entry.path();
        if !from.is_file() {
            continue;
        }
        let to = destination.join(entry.file_name());
        let up_to_date = match (fs::metadata(&from), fs::metadata(&to)) {
            (Ok(a), Ok(b)) => a.len() == b.len() && b.modified().ok() >= a.modified().ok(),
            _ => false,
        };
        if !up_to_date {
            let _ = fs::copy(&from, &to);
        }
    }
}

fn profile_dir() -> Option<PathBuf> {
    // OUT_DIR は target/<profile>/build/<crate>-<hash>/out (従来)
    // または target/<profile>/build/<crate>/<hash>/out (新しい build-dir レイアウト)。
    // どちらも最初に現れる "build" フォルダーの親が target/<profile>。
    let out_dir = PathBuf::from(env::var_os("OUT_DIR")?);
    let build = out_dir.ancestors().find(|p| p.file_name().is_some_and(|n| n == "build"))?;
    Some(build.parent()?.to_path_buf())
}
