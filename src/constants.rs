//! アプリ全体で共有する定数とパス。

use std::path::PathBuf;
use std::sync::OnceLock;

pub const PRODUCT_NAME: &str = "かんたん VRChat 4K録画ソフト ※4KVRCの宣伝ソフトです";
pub const REQUIRED_WIDTH: u32 = 3840;
pub const REQUIRED_HEIGHT: u32 = 2160;
pub const FRAMES_PER_SECOND: u32 = 60;
pub const COMMUNITY_URL: &str = "https://x.com/4KVRC";
pub const PASSPHRASE: &str = "daredemo4k";

/// v1 と同じ名前にして、v1 と v2 が同時に起動しないようにする。
pub const SINGLE_INSTANCE_MUTEX: &str = r"Local\4KVRCRecorder-29A4DC5C-CC45-41B7-BF6C-608339E709CD";

pub const FRAME_BYTES: usize = REQUIRED_WIDTH as usize * REQUIRED_HEIGHT as usize * 4;

/// `%LOCALAPPDATA%\4KVRC Recorder` (v1 と同じ場所、設定も引き継ぐ)
///
/// 開発・動作確認用に、環境変数 `VRC4K_DATA_DIR` で別の場所へ差し替えられる。
pub fn data_directory() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| match std::env::var_os("VRC4K_DATA_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => crate::win::known_folder_local_app_data().join("4KVRC Recorder"),
    })
}

pub fn log_directory() -> PathBuf {
    data_directory().join("logs")
}

/// `%USERPROFILE%\Videos\VRChat`
pub fn video_root() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| crate::win::known_folder_videos().join("VRChat"))
}

/// 実行ファイルと同じ場所にある `tools` フォルダ。
pub fn tools_directory() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tools")
}
