//! 誰でも書き込める場所 (このソフトの隣の `QTfiles64`) の DLL を、安全なときだけ読み込むための確認。
//!
//! - フォルダの中の DLL が 1 つ残らず Apple か Microsoft の正しい署名を持つときだけ使う
//! - 確かめてから読み込むまでの間に差し替えられないよう、DLL を書き込み・削除できない形で開いたままにする
//! - 確かめた後に DLL が増えていたら使わない
//! - ショートカットのようなリンク (再解析ポイント) は、指す先を後から変えられるので使わない

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, HWND};
use windows::Win32::Security::Cryptography::{CERT_NAME_ATTR_TYPE, CertGetNameStringW, szOID_ORGANIZATION_NAME};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL,
    WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, OPEN_EXISTING,
};
use windows::core::PCWSTR;

/// 使ってよい署名者 (証明書の O=)
const TRUSTED_PUBLISHERS: [&str; 2] = ["Apple Inc.", "Microsoft Corporation"];

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// 確かめた DLL を、書き込み・削除できない形で開いたまま持つ。持っている間は差し替えられない。
pub struct LockedFolder {
    handles: Vec<HANDLE>,
}

// ファイルのハンドルだけなので、スレッドをまたいで持ってよい
unsafe impl Send for LockedFolder {}
unsafe impl Sync for LockedFolder {}

impl Drop for LockedFolder {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

/// フォルダ直下の DLL の一覧 (名前順)。リンクがあれば使わない。
fn dll_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| format!("cannot list the folder ({e})"))? {
        let entry = entry.map_err(|e| format!("cannot list the folder ({e})"))?;
        let path = entry.path();
        let is_dll = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("dll"));
        if !is_dll {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("cannot read {} ({e})", file_name(&path)))?;
        if is_reparse_point(&meta) {
            return Err(format!("{} is a link", file_name(&path)));
        }
        if meta.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// フォルダの DLL をすべて開いて、署名を確かめる。1 つでも使えないものがあれば理由を返す。
pub fn lock_trusted_folder(dir: &Path) -> Result<LockedFolder, String> {
    let dir_meta = std::fs::symlink_metadata(dir).map_err(|e| format!("cannot open the folder ({e})"))?;
    if is_reparse_point(&dir_meta) {
        return Err("the folder is a link".into());
    }
    let files = dll_files(dir)?;
    let mut locked = LockedFolder { handles: Vec::with_capacity(files.len()) };
    for path in &files {
        let name = wide_path(path);
        let handle = unsafe {
            CreateFileW(PCWSTR(name.as_ptr()), GENERIC_READ.0, FILE_SHARE_READ, None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None)
        }
        .map_err(|e| format!("cannot open {} ({e})", file_name(path)))?;
        locked.handles.push(handle);
        let publisher = verified_publisher(path, handle).map_err(|e| format!("{}: {e}", file_name(path)))?;
        if !TRUSTED_PUBLISHERS.contains(&publisher.as_str()) {
            return Err(format!("{} is signed by {publisher}", file_name(path)));
        }
    }
    // 確かめている間に DLL が足されていないか
    if dll_files(dir)? != files {
        return Err("the DLLs in the folder changed while checking".into());
    }
    Ok(locked)
}

/// Authenticode の署名が正しければ、署名者の組織名 (証明書の O=) を返す。
/// 失効の確認でネットワークにはつながない。
fn verified_publisher(path: &Path, handle: HANDLE) -> Result<String, String> {
    let name = wide_path(path);
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(name.as_ptr()),
        hFile: handle,
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe { WinVerifyTrust(HWND::default(), &mut action, &mut data as *mut _ as *mut _) };
    let publisher = if status == 0 {
        signer_organization(data.hWVTStateData)
    } else {
        Err(format!("no valid signature (0x{:08X})", status as u32))
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        WinVerifyTrust(HWND::default(), &mut action, &mut data as *mut _ as *mut _);
    }
    publisher
}

fn signer_organization(state: HANDLE) -> Result<String, String> {
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        if provider.is_null() {
            return Err("no signer".into());
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, false, 0);
        if signer.is_null() || (*signer).csCertChain == 0 || (*signer).pasCertChain.is_null() {
            return Err("no signer".into());
        }
        let cert = (*(*signer).pasCertChain).pCert;
        if cert.is_null() {
            return Err("no signer".into());
        }
        let organization = szOID_ORGANIZATION_NAME.0 as *const std::ffi::c_void;
        let mut buffer = [0u16; 256];
        let len = CertGetNameStringW(cert, CERT_NAME_ATTR_TYPE, 0, Some(organization), Some(&mut buffer)) as usize;
        let text = String::from_utf16_lossy(&buffer[..len.saturating_sub(1)]);
        if text.is_empty() { Err("no organization in the signer certificate".into()) } else { Ok(text) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// iTunes のフォルダ (署名の例として使う)
    fn itunes_dir() -> Option<PathBuf> {
        let dir = PathBuf::from(std::env::var_os("ProgramFiles")?).join("iTunes");
        dir.join("CoreAudioToolbox.dll").is_file().then_some(dir)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vrc4k-dll-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn apple_and_microsoft_signatures_are_trusted() {
        let Some(itunes) = itunes_dir() else {
            eprintln!("skip: iTunes is not installed");
            return;
        };
        let dir = temp_dir("ok");
        for name in ["CoreAudioToolbox.dll", "vcruntime140.dll"] {
            std::fs::copy(itunes.join(name), dir.join(name)).unwrap();
        }
        let locked = lock_trusted_folder(&dir);
        assert!(locked.is_ok(), "{:?}", locked.err());
        // 開いている間は差し替えられない
        assert!(std::fs::write(dir.join("vcruntime140.dll"), b"x").is_err());
        drop(locked);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsigned_dll_rejects_the_folder() {
        let Some(itunes) = itunes_dir() else {
            eprintln!("skip: iTunes is not installed");
            return;
        };
        let dir = temp_dir("unsigned");
        std::fs::copy(itunes.join("CoreAudioToolbox.dll"), dir.join("CoreAudioToolbox.dll")).unwrap();
        std::fs::write(dir.join("evil.dll"), b"MZ not really a dll").unwrap();
        let error = lock_trusted_folder(&dir).err().expect("must be rejected");
        assert!(error.contains("evil.dll"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_publishers_reject_the_folder() {
        let Some(itunes) = itunes_dir() else {
            eprintln!("skip: iTunes is not installed");
            return;
        };
        // iTunes のフォルダには Gracenote の署名の DLL も入っている
        let Some(other) = std::fs::read_dir(&itunes)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| file_name(p).to_ascii_lowercase().starts_with("gnsdk_"))
        else {
            eprintln!("skip: no DLL signed by another publisher");
            return;
        };
        let dir = temp_dir("other");
        std::fs::copy(itunes.join("CoreAudioToolbox.dll"), dir.join("CoreAudioToolbox.dll")).unwrap();
        std::fs::copy(&other, dir.join(file_name(&other))).unwrap();
        let error = lock_trusted_folder(&dir).err().expect("must be rejected");
        assert!(error.contains("signed by"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
