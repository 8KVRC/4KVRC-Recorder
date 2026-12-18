use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=resources/app.rc");
    println!("cargo:rerun-if-changed=resources/4KVRC_Logo.ico");
    println!("cargo:rerun-if-changed=resources/placeholder.ico");
    println!("cargo:rerun-if-changed=resources");
    println!("cargo:rerun-if-changed=tools");
    println!("cargo:rerun-if-env-changed=VRC4K_PLACEHOLDER_ICON");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // ロゴ (4KVRC_Logo.ico) は Apache License 2.0 の対象外 (NOTICE を参照)。
        // ロゴが無いとき、または VRC4K_PLACEHOLDER_ICON=1 のときは、代わりのアイコンでビルドする
        let logo = manifest_dir().join("resources").join("4KVRC_Logo.ico");
        let forced = env::var_os("VRC4K_PLACEHOLDER_ICON").is_some_and(|v| !v.is_empty() && v != "0");
        let macros: &[&str] = if forced || !logo.is_file() { &["VRC4K_PLACEHOLDER_ICON"] } else { &[] };
        if !macros.is_empty() {
            println!("cargo:warning=Building with the placeholder icon (resources/placeholder.ico).");
        }
        write_version_header();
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
    let source = manifest_dir().join("tools");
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

/// 実行ファイルの版の情報 (app.rc が読む)。Cargo.toml の version から作る。
fn write_version_header() {
    let number = |name: &str| env::var(name).ok().and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    let (major, minor, patch) =
        (number("CARGO_PKG_VERSION_MAJOR"), number("CARGO_PKG_VERSION_MINOR"), number("CARGO_PKG_VERSION_PATCH"));
    let header = format!(
        "#define VRC4K_VERSION_NUMBERS {major},{minor},{patch},0\n#define VRC4K_VERSION_TEXT \"{major}.{minor}.{patch}\"\n"
    );
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("version.h"), header).expect("write version.h");
}

/// このパッケージのフォルダ。`env!` だとビルドスクリプトを作った時点の場所が埋め込まれ、
/// フォルダを移したあとに古い場所を指してしまうので、実行時に受け取る。
fn manifest_dir() -> PathBuf {
    PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
}
