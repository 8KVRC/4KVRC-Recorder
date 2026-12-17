//! SpoutLibrary.dll (Spout 2.007.017) の C++ 仮想関数テーブルを直接呼び出すクライアント。
//!
//! Spout の OpenGL コンテキストは作成したスレッドに結び付くため、この型は `Send` ではない
//! (生ポインタを持つので自動的に `!Send` になる)。

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::OpenGL::glFinish;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{PCWSTR, s};

use crate::constants::{REQUIRED_HEIGHT, REQUIRED_WIDTH};
use crate::i18n::{tr, with_detail};
use crate::win::{from_ansi, to_ansi, wide};

const GL_BGRA: u32 = 0x80E1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpoutSenderInfo {
    /// Spout に渡し直すための元のバイト列 (NUL を含まない)。
    pub raw_name: Vec<u8>,
    pub name: String,
    pub host_path: String,
    pub width: u32,
    pub height: u32,
}

impl SpoutSenderInfo {
    #[cfg(test)]
    pub fn new(name: &str, host_path: &str, width: u32, height: u32) -> Self {
        Self { raw_name: name.as_bytes().to_vec(), name: name.into(), host_path: host_path.into(), width, height }
    }
}

impl std::fmt::Display for SpoutSenderInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}x{}, host={})", self.name, self.width, self.height, self.host_path)
    }
}

pub struct SpoutClient {
    library: HMODULE,
    instance: *mut c_void,
    open_gl: bool,
    disposed: bool,
}

type GetSpoutFn = unsafe extern "system" fn() -> *mut c_void;
type VoidFn = unsafe extern "system" fn(*mut c_void);
type BoolFn = unsafe extern "system" fn(*mut c_void) -> u8;
type IntFn = unsafe extern "system" fn(*mut c_void) -> i32;
type UIntFn = unsafe extern "system" fn(*mut c_void) -> u32;
type DoubleFn = unsafe extern "system" fn(*mut c_void) -> f64;
type PointerFn = unsafe extern "system" fn(*mut c_void) -> *const u8;
type EnableLogFileFn = unsafe extern "system" fn(*mut c_void, *const u8, u8);
type CreateOpenGlFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u8;
type SetNameFn = unsafe extern "system" fn(*mut c_void, *const u8);
#[cfg(test)]
type SetUIntFn = unsafe extern "system" fn(*mut c_void, u32);
type SetIntFn = unsafe extern "system" fn(*mut c_void, i32);
type SetBoolFn = unsafe extern "system" fn(*mut c_void, u8);
#[cfg(test)]
type ReleaseSenderFn = unsafe extern "system" fn(*mut c_void, u32);
#[cfg(test)]
type SendImageFn = unsafe extern "system" fn(*mut c_void, *const u8, u32, u32, u32, u8, u32) -> u8;
type GetSenderFn = unsafe extern "system" fn(*mut c_void, i32, *mut u8, i32) -> u8;
type GetHostPathFn = unsafe extern "system" fn(*mut c_void, *const u8, *mut u8, i32) -> u8;
type GetSenderInfoFn = unsafe extern "system" fn(*mut c_void, *const u8, *mut u32, *mut u32, *mut isize, *mut u32) -> u8;
type ReceiveTextureFn = unsafe extern "system" fn(*mut c_void, u32, u32, u8, u32) -> u8;
type ReceiveImageFn = unsafe extern "system" fn(*mut c_void, *mut u8, u32, u8, u32) -> u8;

// SpoutLibrary.h の仮想関数の並び順 (v1 と同じ番号)。
#[cfg_attr(not(test), allow(dead_code))]
mod slot {
    pub const SET_SENDER_NAME: usize = 0;
    pub const SET_SENDER_FORMAT: usize = 1;
    pub const RELEASE_SENDER: usize = 2;
    pub const SEND_IMAGE: usize = 5;
    pub const SET_RECEIVER_NAME: usize = 16;
    pub const RELEASE_RECEIVER: usize = 18;
    pub const RECEIVE_TEXTURE: usize = 19;
    pub const RECEIVE_IMAGE: usize = 20;
    pub const IS_UPDATED: usize = 21;
    pub const IS_CONNECTED: usize = 22;
    pub const IS_FRAME_NEW: usize = 23;
    pub const GET_SENDER_WIDTH: usize = 25;
    pub const GET_SENDER_HEIGHT: usize = 26;
    pub const GET_SENDER_FPS: usize = 28;
    pub const GET_HOST_PATH: usize = 34;
    pub const ENABLE_SPOUT_LOG_FILE: usize = 58;
    pub const GET_SENDER_COUNT: usize = 111;
    pub const GET_SENDER: usize = 112;
    pub const GET_SENDER_INFO: usize = 114;
    pub const GET_PIXEL_BUFFERING: usize = 117;
    pub const SET_PIXEL_BUFFERING: usize = 118;
    pub const GET_PIXEL_BUFFER_COUNT: usize = 119;
    pub const SET_PIXEL_BUFFER_COUNT: usize = 120;
    pub const ADAPTER_NAME: usize = 141;
    pub const CREATE_OPENGL: usize = 151;
    pub const GET_DX11_DEVICE: usize = 169;
    pub const CLOSE_OPENGL: usize = 152;
    pub const RELEASE: usize = 171;
}

fn nul_terminated(bytes: &[u8]) -> Vec<u8> {
    let mut value = bytes.to_vec();
    value.push(0);
    value
}

fn until_nul(buffer: &[u8]) -> &[u8] {
    let length = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    &buffer[..length]
}

impl SpoutClient {
    pub fn new(library_path: &Path) -> Result<Self, String> {
        if !library_path.is_file() {
            let path = library_path.display();
            return Err(tr!(
                ja: "SpoutLibrary.dllがありません。\n{path}",
                zh_hans: "找不到 SpoutLibrary.dll。\n{path}",
                zh_hant: "找不到 SpoutLibrary.dll。\n{path}",
                ko: "SpoutLibrary.dll이 없습니다.\n{path}",
                en: "SpoutLibrary.dll is missing.\n{path}",
            ));
        }
        let path = wide(library_path);
        let library = unsafe { LoadLibraryW(PCWSTR(path.as_ptr())) }
            .map_err(|e| with_detail(tr!(
                ja: "SpoutLibrary.dllを読み込めませんでした。",
                zh_hans: "无法加载 SpoutLibrary.dll。",
                zh_hant: "無法載入 SpoutLibrary.dll。",
                ko: "SpoutLibrary.dll을 불러올 수 없습니다.",
                en: "Could not load SpoutLibrary.dll.",
            ), e))?;
        let export = unsafe { GetProcAddress(library, s!("GetSpout")) };
        let Some(export) = export else {
            unsafe {
                let _ = FreeLibrary(library);
            }
            return Err(tr!(
                ja: "SpoutLibrary.dllにGetSpoutがありません。",
                zh_hans: "SpoutLibrary.dll 中没有 GetSpout。",
                zh_hant: "SpoutLibrary.dll 中沒有 GetSpout。",
                ko: "SpoutLibrary.dll에 GetSpout가 없습니다.",
                en: "SpoutLibrary.dll has no GetSpout.",
            ));
        };
        let get_spout: GetSpoutFn = unsafe { std::mem::transmute(export) };
        let instance = unsafe { get_spout() };
        if instance.is_null() {
            unsafe {
                let _ = FreeLibrary(library);
            }
            return Err(tr!(
                ja: "Spout受信器を作成できませんでした。",
                zh_hans: "无法创建 Spout 接收器。",
                zh_hant: "無法建立 Spout 接收器。",
                ko: "Spout 수신기를 만들 수 없습니다.",
                en: "Could not create the Spout receiver.",
            ));
        }
        Ok(Self { library, instance, open_gl: false, disposed: false })
    }

    /// 仮想関数テーブルの `index` 番目の関数を取り出す。
    ///
    /// # Safety
    /// `F` は該当する仮想関数のシグネチャと一致していなければならない。
    unsafe fn method<F: Copy>(&self, index: usize) -> F {
        debug_assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<usize>());
        unsafe {
            let vtable = *(self.instance as *const *const usize);
            let function = *vtable.add(index);
            std::mem::transmute_copy::<usize, F>(&function)
        }
    }

    pub fn open(&mut self) -> Result<(), String> {
        let create: CreateOpenGlFn = unsafe { self.method(slot::CREATE_OPENGL) };
        if unsafe { create(self.instance, std::ptr::null_mut()) } == 0 {
            return Err(tr!(
                ja: "Spout用OpenGLコンテキストを作成できませんでした。",
                zh_hans: "无法创建 Spout 所需的 OpenGL 上下文。",
                zh_hant: "無法建立 Spout 所需的 OpenGL 環境。",
                ko: "Spout용 OpenGL 컨텍스트를 만들 수 없습니다.",
                en: "Could not create the OpenGL context for Spout.",
            ));
        }
        self.open_gl = true;
        Ok(())
    }

    pub fn enable_logging(&self, path: &Path, append: bool) {
        let path = nul_terminated(&to_ansi(&path.to_string_lossy()));
        let enable: EnableLogFileFn = unsafe { self.method(slot::ENABLE_SPOUT_LOG_FILE) };
        unsafe { enable(self.instance, path.as_ptr(), append as u8) };
    }

    pub fn set_pixel_buffer_count(&self, count: i32) {
        assert!((2..=4).contains(&count));
        let set: SetIntFn = unsafe { self.method(slot::SET_PIXEL_BUFFER_COUNT) };
        unsafe { set(self.instance, count) };
    }

    pub fn set_pixel_buffering(&self, enabled: bool) {
        let set: SetBoolFn = unsafe { self.method(slot::SET_PIXEL_BUFFERING) };
        unsafe { set(self.instance, enabled as u8) };
    }

    pub fn pixel_buffering(&self) -> bool {
        let get: BoolFn = unsafe { self.method(slot::GET_PIXEL_BUFFERING) };
        unsafe { get(self.instance) != 0 }
    }

    pub fn pixel_buffer_count(&self) -> i32 {
        let get: IntFn = unsafe { self.method(slot::GET_PIXEL_BUFFER_COUNT) };
        unsafe { get(self.instance) }
    }

    pub fn current_adapter_name(&self) -> String {
        let get: PointerFn = unsafe { self.method(slot::ADAPTER_NAME) };
        let pointer = unsafe { get(self.instance) };
        if pointer.is_null() {
            return String::new();
        }
        let bytes = unsafe { std::ffi::CStr::from_ptr(pointer.cast()) }.to_bytes();
        from_ansi(bytes)
    }

    /// Spout が使っている D3D11 デバイスの GPU の LUID (同じ型番の GPU が 2 枚あっても見分けられる)。
    pub fn current_adapter_luid(&self) -> Option<i64> {
        use windows::Win32::Graphics::Direct3D11::ID3D11Device;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        use windows::core::Interface;
        let get: PointerFn = unsafe { self.method(slot::GET_DX11_DEVICE) };
        let raw = unsafe { get(self.instance) } as *mut c_void;
        if raw.is_null() {
            return None;
        }
        // デバイスは Spout のもの (借りるだけで Release しない)
        let device = unsafe { ID3D11Device::from_raw_borrowed(&raw) }?;
        let dxgi: IDXGIDevice = device.cast().ok()?;
        let desc = unsafe { dxgi.GetAdapter().ok()?.GetDesc().ok()? };
        Some(((desc.AdapterLuid.HighPart as i64) << 32) | desc.AdapterLuid.LowPart as i64)
    }

    fn sender_count(&self) -> i32 {
        let count: IntFn = unsafe { self.method(slot::GET_SENDER_COUNT) };
        unsafe { count(self.instance) }.clamp(0, 256)
    }

    fn sender_name_at(&self, index: i32) -> Option<Vec<u8>> {
        let mut buffer = vec![0u8; 512];
        let get: GetSenderFn = unsafe { self.method(slot::GET_SENDER) };
        if unsafe { get(self.instance, index, buffer.as_mut_ptr(), buffer.len() as i32) } == 0 {
            return None;
        }
        Some(until_nul(&buffer).to_vec())
    }

    pub fn get_senders(&self) -> Vec<SpoutSenderInfo> {
        let mut senders = Vec::new();
        for index in 0..self.sender_count() {
            let Some(raw_name) = self.sender_name_at(index) else { continue };
            let name = from_ansi(&raw_name);
            if name.trim().is_empty() {
                continue;
            }
            let terminated = nul_terminated(&raw_name);
            let (mut width, mut height, mut handle, mut format) = (0u32, 0u32, 0isize, 0u32);
            let info: GetSenderInfoFn = unsafe { self.method(slot::GET_SENDER_INFO) };
            unsafe { info(self.instance, terminated.as_ptr(), &mut width, &mut height, &mut handle, &mut format) };
            let host_path = self.host_path(&terminated);
            senders.push(SpoutSenderInfo { raw_name, name, host_path, width, height });
        }
        senders
    }

    fn host_path(&self, terminated_name: &[u8]) -> String {
        let mut buffer = vec![0u8; 2048];
        let get: GetHostPathFn = unsafe { self.method(slot::GET_HOST_PATH) };
        if unsafe { get(self.instance, terminated_name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as i32) } == 0 {
            return String::new();
        }
        from_ansi(until_nul(&buffer))
    }

    pub fn sender_exists(&self, raw_name: &[u8]) -> bool {
        (0..self.sender_count()).any(|index| self.sender_name_at(index).as_deref() == Some(raw_name))
    }

    pub fn select_sender(&self, raw_name: &[u8]) {
        let name = nul_terminated(raw_name);
        let set: SetNameFn = unsafe { self.method(slot::SET_RECEIVER_NAME) };
        unsafe { set(self.instance, name.as_ptr()) };
    }

    #[cfg(test)]
    pub fn set_sender_name(&self, name: &str) {
        let name = nul_terminated(&to_ansi(name));
        let set: SetNameFn = unsafe { self.method(slot::SET_SENDER_NAME) };
        unsafe { set(self.instance, name.as_ptr()) };
    }

    #[cfg(test)]
    pub fn set_sender_format(&self, format: u32) {
        let set: SetUIntFn = unsafe { self.method(slot::SET_SENDER_FORMAT) };
        unsafe { set(self.instance, format) };
    }

    #[cfg(test)]
    pub fn send_image(&self, pixels: &[u8], width: u32, height: u32) -> bool {
        assert!(pixels.len() >= width as usize * height as usize * 4);
        let send: SendImageFn = unsafe { self.method(slot::SEND_IMAGE) };
        unsafe { send(self.instance, pixels.as_ptr(), width, height, GL_BGRA, 0, 0) != 0 }
    }

    #[cfg(test)]
    pub fn release_sender(&self) {
        let release: ReleaseSenderFn = unsafe { self.method(slot::RELEASE_SENDER) };
        unsafe { release(self.instance, 0) };
    }

    pub fn release_receiver(&self) {
        let release: VoidFn = unsafe { self.method(slot::RELEASE_RECEIVER) };
        unsafe { release(self.instance) };
    }

    pub fn receive_texture(&self) -> bool {
        let receive: ReceiveTextureFn = unsafe { self.method(slot::RECEIVE_TEXTURE) };
        unsafe { receive(self.instance, 0, 0, 0, 0) != 0 }
    }

    /// 共有テクスチャを BGRA で `pixels` (3840x2160x4 バイト以上) へ読み出す。
    ///
    /// invert=true で Spout は共有テクスチャを専用の OpenGL テクスチャへ一旦コピーしてから
    /// 非同期 PBO 読み出しを行う。glFinish でそのコピーと転送を完了させてから次に進む。
    ///
    /// # Safety
    /// `pixels` は送信元の幅 x 高さ x 4 バイト以上の書き込み可能な領域でなければならない。
    pub unsafe fn receive_image_snapshot(&self, pixels: *mut u8) -> bool {
        let receive: ReceiveImageFn = unsafe { self.method(slot::RECEIVE_IMAGE) };
        let received = unsafe { receive(self.instance, pixels, GL_BGRA, 1, 0) != 0 };
        unsafe { glFinish() };
        received
    }

    pub fn is_updated(&self) -> bool {
        let get: BoolFn = unsafe { self.method(slot::IS_UPDATED) };
        unsafe { get(self.instance) != 0 }
    }

    #[allow(dead_code)]
    pub fn is_connected(&self) -> bool {
        let get: BoolFn = unsafe { self.method(slot::IS_CONNECTED) };
        unsafe { get(self.instance) != 0 }
    }

    pub fn is_frame_new(&self) -> bool {
        let get: BoolFn = unsafe { self.method(slot::IS_FRAME_NEW) };
        unsafe { get(self.instance) != 0 }
    }

    pub fn width(&self) -> u32 {
        let get: UIntFn = unsafe { self.method(slot::GET_SENDER_WIDTH) };
        unsafe { get(self.instance) }
    }

    pub fn height(&self) -> u32 {
        let get: UIntFn = unsafe { self.method(slot::GET_SENDER_HEIGHT) };
        unsafe { get(self.instance) }
    }

    #[allow(dead_code)]
    pub fn frames_per_second(&self) -> f64 {
        let get: DoubleFn = unsafe { self.method(slot::GET_SENDER_FPS) };
        unsafe { get(self.instance) }
    }
}

impl Drop for SpoutClient {
    fn drop(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        unsafe {
            let release_receiver: VoidFn = self.method(slot::RELEASE_RECEIVER);
            release_receiver(self.instance);
            if self.open_gl {
                let close: BoolFn = self.method(slot::CLOSE_OPENGL);
                close(self.instance);
            }
            let release: VoidFn = self.method(slot::RELEASE);
            release(self.instance);
            let _ = FreeLibrary(self.library);
        }
    }
}

/// VRChat の送信元を選ぶ (v1 と同じ優先順位)。
/// 1. ホストが VRChat.exe の送信元
/// 2. 名前に "VRChat" を含む送信元 (複数あれば最後のもの)
/// 3. 3840x2160 の送信元がちょうど 1 つ
/// 4. 送信元が 1 つだけ
pub fn select_vrchat_sender(senders: &[SpoutSenderInfo]) -> Option<&SpoutSenderInfo> {
    let mut fallback = None;
    for sender in senders {
        let file_name = sender.host_path.rsplit(['\\', '/']).next().unwrap_or_default();
        if file_name.eq_ignore_ascii_case("VRChat.exe") {
            return Some(sender);
        }
        if sender.name.to_lowercase().contains("vrchat") {
            fallback = Some(sender);
        }
    }
    if fallback.is_some() {
        return fallback;
    }
    let mut matching = senders.iter().filter(|s| s.width == REQUIRED_WIDTH && s.height == REQUIRED_HEIGHT);
    if let (Some(only), None) = (matching.next(), matching.next()) {
        return Some(only);
    }
    if senders.len() == 1 { senders.first() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_selection_matches_v1() {
        let by_host = [SpoutSenderInfo::new("Camera", r"C:\Games\VRChat.exe", 1920, 1080)];
        assert_eq!(select_vrchat_sender(&by_host).unwrap().name, "Camera");

        let by_name = [
            SpoutSenderInfo::new("Other", "", 3840, 2160),
            SpoutSenderInfo::new("VRChat Stream Camera", "", 1920, 1080),
        ];
        assert_eq!(select_vrchat_sender(&by_name).unwrap().name, "VRChat Stream Camera");

        let by_resolution = [
            SpoutSenderInfo::new("Other", "", 1920, 1080),
            SpoutSenderInfo::new("Unknown VRC sender", "", 3840, 2160),
        ];
        assert_eq!(select_vrchat_sender(&by_resolution).unwrap().name, "Unknown VRC sender");

        let only = [SpoutSenderInfo::new("UnityCam", "", 1920, 1080)];
        assert_eq!(select_vrchat_sender(&only).unwrap().name, "UnityCam");

        let ambiguous = [SpoutSenderInfo::new("One", "", 1920, 1080), SpoutSenderInfo::new("Two", "", 1280, 720)];
        assert!(select_vrchat_sender(&ambiguous).is_none());

        let two_4k = [SpoutSenderInfo::new("One", "", 3840, 2160), SpoutSenderInfo::new("Two", "", 3840, 2160)];
        assert!(select_vrchat_sender(&two_4k).is_none());
        assert!(select_vrchat_sender(&[]).is_none());
    }
}
