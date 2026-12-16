//! 小さな Win32 ヘルパー群。

use std::ffi::OsStr;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HWND;
use windows::Win32::Globalization::{CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar, WideCharToMultiByte};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_ICONEXCLAMATION, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MESSAGEBOX_STYLE, MessageBoxW,
    SW_SHOWNORMAL,
};
use windows::core::{GUID, PCWSTR, w};

/// NUL 終端付き UTF-16 文字列。
pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// 固定長 UTF-16 バッファへ、収まる範囲で書き込む (末尾 NUL を保証)。
pub fn copy_to_wide_buffer(target: &mut [u16], text: &str) {
    if target.is_empty() {
        return;
    }
    let mut length = 0;
    let max = target.len() - 1;
    for ch in text.chars() {
        let mut units = [0u16; 2];
        let encoded = ch.encode_utf16(&mut units);
        if length + encoded.len() > max {
            break;
        }
        target[length..length + encoded.len()].copy_from_slice(encoded);
        length += encoded.len();
    }
    target[length] = 0;
}

/// UTF-16 単位で `max_units` を超える場合に末尾を `...` に置き換える (v1 の 255 文字制限と同等)。
pub fn truncate_utf16(text: &str, max_units: usize) -> String {
    if text.encode_utf16().count() <= max_units {
        return text.to_owned();
    }
    let budget = max_units.saturating_sub(3);
    let mut used = 0;
    let mut result = String::new();
    for ch in text.chars() {
        if used + ch.len_utf16() > budget {
            break;
        }
        used += ch.len_utf16();
        result.push(ch);
    }
    result.push_str("...");
    result
}

/// プロセスの ANSI コードページ (CP_ACP) のバイト列へ変換する。Spout の char* API 用。
pub fn to_ansi(text: &str) -> Vec<u8> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return Vec::new();
    }
    unsafe {
        let needed = WideCharToMultiByte(CP_ACP, 0, &wide, None, None, None);
        if needed <= 0 {
            return text.as_bytes().to_vec();
        }
        let mut buffer = vec![0u8; needed as usize];
        let written = WideCharToMultiByte(CP_ACP, 0, &wide, Some(&mut buffer), None, None);
        buffer.truncate(written.max(0) as usize);
        buffer
    }
}

/// CP_ACP のバイト列を文字列へ変換する (表示・ログ用)。
pub fn from_ansi(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    unsafe {
        let needed = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        if needed <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut buffer = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut buffer));
        buffer.truncate(written.max(0) as usize);
        String::from_utf16_lossy(&buffer)
    }
}

fn known_folder(id: &GUID, fallback_env: &str, fallback_child: &str) -> PathBuf {
    unsafe {
        if let Ok(path) = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) {
            let length = (0..).take_while(|&i| *path.0.add(i) != 0).count();
            let units = std::slice::from_raw_parts(path.0, length);
            let result = PathBuf::from(std::ffi::OsString::from_wide(units));
            CoTaskMemFree(Some(path.0 as *const _));
            return result;
        }
    }
    let base = std::env::var_os(fallback_env).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    if fallback_child.is_empty() { base } else { base.join(fallback_child) }
}

pub fn known_folder_local_app_data() -> PathBuf {
    known_folder(&FOLDERID_LocalAppData, "LOCALAPPDATA", "")
}

pub fn known_folder_videos() -> PathBuf {
    known_folder(&FOLDERID_Videos, "USERPROFILE", "Videos")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MessageKind {
    Information,
    Warning,
    Error,
}

pub fn message_box(text: &str, caption: &str, kind: MessageKind) {
    let icon = match kind {
        MessageKind::Information => MB_ICONINFORMATION,
        MessageKind::Warning => MB_ICONEXCLAMATION,
        MessageKind::Error => MB_ICONERROR,
    };
    let text = wide(text);
    let caption = wide(caption);
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | icon | MB_SETFOREGROUND,
        );
    }
}

/// フォルダやURLを既定のアプリで開く。
pub fn shell_open(target: impl AsRef<OsStr>) -> Result<(), String> {
    let target = wide(target);
    let result = unsafe {
        ShellExecuteW(Some(HWND::default()), w!("open"), PCWSTR(target.as_ptr()), None, None, SW_SHOWNORMAL)
    };
    // ShellExecute は 32 以下の値でエラーを示す。
    if result.0 as isize > 32 { Ok(()) } else { Err(format!("ShellExecute error {}", result.0 as isize)) }
}

/// ShellExecute 用に、このスレッドで COM (STA) を初期化して `f` を実行する。
pub fn with_com<R>(f: impl FnOnce() -> R) -> R {
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    let result = f();
    if initialized {
        unsafe { CoUninitialize() };
    }
    result
}

pub fn open_folder(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
    shell_open(path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemSound {
    /// System.Media.SystemSounds.Asterisk 相当
    Asterisk,
    /// System.Media.SystemSounds.Exclamation 相当
    Exclamation,
    /// System.Media.SystemSounds.Beep 相当
    Beep,
}

pub fn play_sound(sound: SystemSound) {
    let style: MESSAGEBOX_STYLE = match sound {
        SystemSound::Asterisk => MB_ICONINFORMATION,
        SystemSound::Exclamation => MB_ICONEXCLAMATION,
        SystemSound::Beep => MB_OK,
    };
    unsafe {
        let _ = MessageBeep(style);
    }
}

/// 一意な識別子 (パイプ名などに使う)。
pub fn unique_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{:x}{:04x}", nanos, COUNTER.fetch_add(1, Ordering::Relaxed) & 0xffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_matches_v1_rule() {
        let short = "a".repeat(255);
        assert_eq!(truncate_utf16(&short, 255), short);
        let long = "あ".repeat(300);
        let truncated = truncate_utf16(&long, 255);
        assert_eq!(truncated.encode_utf16().count(), 255);
        assert!(truncated.ends_with("..."));
    }

    #[test]
    fn wide_buffer_is_terminated() {
        let mut buffer = [0xffffu16; 4];
        copy_to_wide_buffer(&mut buffer, "abcdef");
        assert_eq!(buffer, [b'a' as u16, b'b' as u16, b'c' as u16, 0]);
    }

    #[test]
    fn ansi_round_trip_ascii() {
        assert_eq!(from_ansi(&to_ansi("VRChat.exe")), "VRChat.exe");
    }
}
