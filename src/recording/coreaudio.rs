//! CoreAudio AAC: 利用者の PC にある `CoreAudioToolbox.dll` (音楽管理ソフトのデスクトップ版が入れるもの) を直接呼んで、
//! プロキシの音声を AAC (VBR・最高品質) にする。
//!
//! ffmpeg の `aac_at` は Mac 専用なので、Windows では「ffmpeg が出す PCM → ここで AAC (ADTS) → ffmpeg で `-c:a copy` で入れる」
//! とつなぐ。DLL は配布できないので同梱せず、利用者の PC で次の順に探す (`dll_candidates`)。
//!
//! 1. レジストリに登録された場所
//! 2. Program Files の決まった場所 (音楽管理ソフトのフォルダと、共通のサポートのフォルダ)
//! 3. このソフトの隣の `QTfiles64`
//!
//! 1 と 2 は管理者しか書き込めない場所なので、そのまま読む。3 は誰でも書き込めるので、フォルダの DLL が
//! 1 つ残らず Apple か Microsoft の正しい署名のときだけ使う (`dll_trust`)。どの場所でも、一緒に読まれる
//! DLL は、その DLL のフォルダと Windows のシステムのフォルダからだけ読む。
//!
//! 同じ作者の vrchat_live (`easy-audio-streamer-rs/src/coreaudio.rs`、流れの符号化) と
//! multi-camera-video-edit (`lemonteavideo-media/src/coreaudio_aac.rs`、VBR の設定) をもとにしている。
//! VBR の最高品質は Mac の ffmpeg の `-c:a aac_at -aac_at_mode vbr -q:a 0` と同じ
//! (kAudioCodecPropertySoundQualityForVBR = 127、kAudioConverterCodecQuality = Max)。

use std::ffi::c_void;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::i18n::tr;
use crate::recording::dll_trust::{self, LockedFolder};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// `prim` を読めなかったときの先頭の遅延 (サンプル)
pub const DEFAULT_PRIMING: u32 = 2112;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Asbd {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}
#[repr(C)]
struct AudioBuffer {
    n_ch: u32,
    size: u32,
    data: *mut c_void,
}
#[repr(C)]
struct AudioBufferList {
    n: u32,
    buf: [AudioBuffer; 1],
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct PacketDesc {
    start: i64,
    var_frames: u32,
    size: u32,
}

type ConvRef = *mut c_void;
type InputProc = unsafe extern "C" fn(ConvRef, *mut u32, *mut AudioBufferList, *mut *mut PacketDesc, *mut c_void) -> i32;
type FnNew = unsafe extern "C" fn(*const Asbd, *const Asbd, *mut ConvRef) -> i32;
type FnSet = unsafe extern "C" fn(ConvRef, u32, u32, *const c_void) -> i32;
type FnGet = unsafe extern "C" fn(ConvRef, u32, *mut u32, *mut c_void) -> i32;
type FnFill = unsafe extern "C" fn(ConvRef, InputProc, *mut c_void, *mut u32, *mut AudioBufferList, *mut PacketDesc) -> i32;
type FnDispose = unsafe extern "C" fn(ConvRef) -> i32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(m: *mut c_void, name: *const u8) -> *mut c_void;
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(hkey: isize, sub: *const u16, value: *const u16, flags: u32, ty: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
const fn fcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

struct Api {
    /// `QTfiles64` から読んだときは、DLL を差し替えられないよう開いたままにしておく
    _locked: Option<LockedFolder>,
    new: FnNew,
    set: FnSet,
    get: FnGet,
    fill: FnFill,
    dispose: FnDispose,
}
// 関数ポインタだけなのでスレッドをまたいで使ってよい
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// レジストリから `InstallDir` を読む (HKEY_LOCAL_MACHINE)
fn reg_install_dir(sub: &str) -> Option<PathBuf> {
    const HKLM: isize = 0x8000_0002u32 as i32 as isize;
    const RRF_RT_REG_SZ: u32 = 0x2;
    let (sub, val) = (wide(sub), wide("InstallDir"));
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKLM, sub.as_ptr(), val.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as _, &mut size)
    };
    if r != 0 {
        return None;
    }
    let n = (size as usize / 2).saturating_sub(1);
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

const DLL_NAME: &str = "CoreAudioToolbox.dll";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// レジストリに登録された場所
    Registry,
    /// Program Files の決まった場所
    ProgramFiles,
    /// このソフトの隣の `QTfiles64` (署名を確かめる)
    NextToApp,
}

/// `CoreAudioToolbox.dll` を探すフォルダ (探す順)。
/// 新しい構成は音楽管理ソフトのフォルダに直接、古い構成は共通のサポートのフォルダに入っている。
fn dll_candidates() -> Vec<(PathBuf, Place)> {
    let mut candidates = Vec::new();
    for key in ["SOFTWARE\\Apple Computer, Inc.\\iTunes", "SOFTWARE\\Apple Inc.\\Apple Application Support"] {
        if let Some(dir) = reg_install_dir(key) {
            candidates.push((dir, Place::Registry));
        }
    }
    if let Some(dir) = std::env::var_os("ProgramFiles") {
        candidates.push((PathBuf::from(dir).join("iTunes"), Place::ProgramFiles));
    }
    if let Some(dir) = std::env::var_os("CommonProgramFiles") {
        candidates.push((PathBuf::from(dir).join("Apple").join("Apple Application Support"), Place::ProgramFiles));
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        candidates.push((dir.join("QTfiles64"), Place::NextToApp));
    }
    // 同じフォルダを 2 回試さない (レジストリの場所と Program Files の場所は、ふつう同じ)
    let mut seen = Vec::new();
    candidates.retain(|(dir, _)| {
        let key = dir.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
        let first = !seen.contains(&key);
        seen.push(key);
        first
    });
    candidates
}

fn load() -> Option<Api> {
    for (dir, place) in dll_candidates() {
        let path = dir.join(DLL_NAME);
        if !path.is_file() {
            continue;
        }
        let locked = if place == Place::NextToApp {
            match dll_trust::lock_trusted_folder(&dir) {
                Ok(locked) => Some(locked),
                Err(reason) => {
                    log::warn!("CoreAudio AAC: not using {} ({reason})", dir.display());
                    continue;
                }
            }
        } else {
            None
        };
        match load_from(&path, locked) {
            Some(api) => {
                log::info!("CoreAudio AAC: loaded {} ({place:?})", path.display());
                return Some(api);
            }
            None => log::warn!("CoreAudio AAC: could not load {}", path.display()),
        }
    }
    None
}

fn load_from(path: &Path, locked: Option<LockedFolder>) -> Option<Api> {
    // 一緒に読まれる DLL は、その DLL のフォルダと Windows のシステムのフォルダからだけ読む
    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x100;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
    unsafe {
        let h = LoadLibraryExW(
            wide(&path.to_string_lossy()).as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if h.is_null() {
            return None;
        }
        let sym = |n: &str| {
            let p = GetProcAddress(h, format!("{n}\0").as_ptr());
            (!p.is_null()).then_some(p)
        };
        Some(Api {
            _locked: locked,
            new: std::mem::transmute::<*mut c_void, FnNew>(sym("AudioConverterNew")?),
            set: std::mem::transmute::<*mut c_void, FnSet>(sym("AudioConverterSetProperty")?),
            get: std::mem::transmute::<*mut c_void, FnGet>(sym("AudioConverterGetProperty")?),
            fill: std::mem::transmute::<*mut c_void, FnFill>(sym("AudioConverterFillComplexBuffer")?),
            dispose: std::mem::transmute::<*mut c_void, FnDispose>(sym("AudioConverterDispose")?),
        })
    }
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

/// この PC で CoreAudio AAC が使えるか (DLL が見つかって読み込め、実際に VBR の符号化の準備ができるか)
pub fn available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| Encoder::new().is_ok())
}

/// ADTS のヘッダー (7 バイト、CRC なし)
pub fn adts_header(len: usize, rate: u32, ch: u32) -> Option<[u8; 7]> {
    let rates = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    let sf = rates.iter().position(|&r| r == rate)? as u8;
    let fl = len + 7;
    if fl >= 1 << 13 {
        return None;
    }
    Some([
        0xFF,
        0xF1,
        (1 << 6) | (sf << 2) | ((ch >> 2) as u8 & 1),
        (((ch & 3) as u8) << 6) | ((fl >> 11) as u8 & 3),
        (fl >> 3) as u8,
        (((fl & 7) as u8) << 5) | 0x1F,
        0xFC,
    ])
}

/// 符号化器 (AAC LC・VBR 最高品質、48 kHz・2 チャンネル)
struct Encoder {
    conv: ConvRef,
    api: &'static Api,
    priming: u32,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            (self.api.dispose)(self.conv);
        }
    }
}

impl Encoder {
    fn new() -> Result<Encoder, String> {
        let api = api().ok_or_else(|| tr!(
            ja: "CoreAudio AAC が見つかりません",
            zh_hans: "找不到 CoreAudio AAC",
            zh_hant: "找不到 CoreAudio AAC",
            ko: "CoreAudio AAC를 찾을 수 없습니다",
            en: "CoreAudio AAC was not found",
        ))?;
        Self::with_api(api)
    }

    fn with_api(api: &'static Api) -> Result<Encoder, String> {
        let (rate, ch) = (SAMPLE_RATE, CHANNELS);
        unsafe {
            let inf = Asbd {
                sample_rate: rate as f64,
                format_id: fcc(b"lpcm"),
                format_flags: 1 | 8, // 浮動小数点・詰めて並ぶ
                bytes_per_packet: 4 * ch,
                frames_per_packet: 1,
                bytes_per_frame: 4 * ch,
                channels_per_frame: ch,
                bits_per_channel: 32,
                reserved: 0,
            };
            let outf =
                Asbd { sample_rate: rate as f64, format_id: fcc(b"aac "), frames_per_packet: 1024, channels_per_frame: ch, ..Default::default() };
            let mut conv: ConvRef = std::ptr::null_mut();
            let st = (api.new)(&inf, &outf, &mut conv);
            if st != 0 || conv.is_null() {
                return Err(tr!(
                    ja: "CoreAudio AAC を準備できません ({st})",
                    zh_hans: "无法准备 CoreAudio AAC（{st}）",
                    zh_hant: "無法準備 CoreAudio AAC（{st}）",
                    ko: "CoreAudio AAC를 준비할 수 없습니다 ({st})",
                    en: "Could not set up CoreAudio AAC ({st})",
                ));
            }
            let mut enc = Encoder { conv, api, priming: 0 };
            // 符号化の丁寧さ: kAudioConverterCodecQuality = Max
            let quality: u32 = 0x7F;
            (api.set)(conv, fcc(b"cdqu"), 4, &quality as *const _ as _);
            // ビットレートの決め方: kAudioCodecPropertyBitRateControlMode = VBR
            let mode: u32 = 3;
            let st = (api.set)(conv, fcc(b"acbf"), 4, &mode as *const _ as _);
            if st != 0 {
                return Err(tr!(
                    ja: "CoreAudio AAC: VBR は使えません ({st})",
                    zh_hans: "CoreAudio AAC：无法使用 VBR（{st}）",
                    zh_hant: "CoreAudio AAC：無法使用 VBR（{st}）",
                    ko: "CoreAudio AAC: VBR을 사용할 수 없습니다 ({st})",
                    en: "CoreAudio AAC: VBR is not available ({st})",
                ));
            }
            // VBR の品質: kAudioCodecPropertySoundQualityForVBR = 127 (最高)
            let vbr_quality: u32 = 127;
            let st = (api.set)(conv, fcc(b"vbrq"), 4, &vbr_quality as *const _ as _);
            if st != 0 {
                return Err(tr!(
                    ja: "CoreAudio AAC: VBR の品質を設定できません ({st})",
                    zh_hans: "CoreAudio AAC：无法设置 VBR 质量（{st}）",
                    zh_hant: "CoreAudio AAC：無法設定 VBR 品質（{st}）",
                    ko: "CoreAudio AAC: VBR 품질을 설정할 수 없습니다 ({st})",
                    en: "CoreAudio AAC: could not set the VBR quality ({st})",
                ));
            }
            let mut prim = [0u32; 2];
            let mut sz = 8u32;
            enc.priming =
                if (api.get)(conv, fcc(b"prim"), &mut sz, prim.as_mut_ptr() as _) == 0 && prim[0] > 0 { prim[0] } else { DEFAULT_PRIMING };
            Ok(enc)
        }
    }
}

/// 入力 (f32le のインターリーブ) を少しずつ渡す
struct Input<'a> {
    reader: &'a mut dyn Read,
    buf: Vec<f32>,
    bytes: Vec<u8>,
    eof: bool,
    frames_in: u64,
    error: Option<String>,
}

/// 一度に渡す最大のフレーム数
const MAX_FRAMES_PER_PULL: u32 = 4096;

unsafe extern "C" fn input_proc(_c: ConvRef, n: *mut u32, data: *mut AudioBufferList, _d: *mut *mut PacketDesc, user: *mut c_void) -> i32 {
    unsafe {
        let inp = &mut *(user as *mut Input);
        let want = (*n).clamp(1, MAX_FRAMES_PER_PULL) as usize;
        if inp.eof {
            *n = 0;
            (*data).buf[0].size = 0;
            return 0;
        }
        let fb = CHANNELS as usize * 4;
        inp.bytes.resize(want * fb, 0);
        // パイプは少しずつ届くので、頼まれた分がそろうか終わるまで読む
        let mut got = 0;
        while got < inp.bytes.len() {
            match inp.reader.read(&mut inp.bytes[got..]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    inp.error = Some(e.to_string());
                    break;
                }
            }
        }
        let frames = got / fb;
        if frames == 0 {
            inp.eof = true;
            *n = 0;
            (*data).buf[0].size = 0;
            return 0;
        }
        if got < inp.bytes.len() {
            inp.eof = true;
        }
        inp.buf.clear();
        inp.buf.extend(inp.bytes[..frames * fb].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        inp.frames_in += frames as u64;
        *n = frames as u32;
        (*data).buf[0].n_ch = CHANNELS;
        (*data).buf[0].size = (frames * fb) as u32;
        (*data).buf[0].data = inp.buf.as_mut_ptr() as *mut c_void;
        0
    }
}

/// 符号化の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoded {
    /// 先頭の遅延 (サンプル)。ffmpeg に入れるときに `-itsoffset` で取り除く
    pub priming: u32,
    /// 受け取った PCM のフレーム (サンプル) 数。末尾の埋め草を除いた本当の長さ
    pub frames: u64,
    pub packets: u64,
}

/// `reader` の f32le (48 kHz・2 チャンネル、インターリーブ) の PCM を、終わるまで AAC (LC・VBR 最高品質) の
/// ADTS にして `writer` に書く。
pub fn encode_stream(reader: &mut dyn Read, writer: &mut dyn Write) -> Result<Encoded, String> {
    let enc = Encoder::new()?;
    let mut inp = Input { reader, buf: Vec::new(), bytes: Vec::new(), eof: false, frames_in: 0, error: None };
    let mut buf = vec![0u8; 32768];
    let mut packet = Vec::with_capacity(4096);
    let mut packets = 0u64;
    loop {
        let mut abl = AudioBufferList { n: 1, buf: [AudioBuffer { n_ch: CHANNELS, size: buf.len() as u32, data: buf.as_mut_ptr() as _ }] };
        let mut np: u32 = 1;
        let mut desc = [PacketDesc::default(); 1];
        let st = unsafe { (enc.api.fill)(enc.conv, input_proc, &mut inp as *mut Input as _, &mut np, &mut abl, desc.as_mut_ptr()) };
        if st != 0 {
            return Err(tr!(
                ja: "CoreAudio AAC の符号化に失敗しました ({st})",
                zh_hans: "CoreAudio AAC 编码失败（{st}）",
                zh_hant: "CoreAudio AAC 編碼失敗（{st}）",
                ko: "CoreAudio AAC 인코딩에 실패했습니다 ({st})",
                en: "CoreAudio AAC encoding failed ({st})",
            ));
        }
        if np == 0 {
            break;
        }
        let (start, len) = (desc[0].start as usize, desc[0].size as usize);
        let Some(header) = adts_header(len, SAMPLE_RATE, CHANNELS) else {
            return Err(tr!(
                ja: "CoreAudio AAC: パケットが大きすぎます ({len} バイト)",
                zh_hans: "CoreAudio AAC：数据包过大（{len} 字节）",
                zh_hant: "CoreAudio AAC：封包過大（{len} 位元組）",
                ko: "CoreAudio AAC: 패킷이 너무 큽니다 ({len}바이트)",
                en: "CoreAudio AAC: packet too large ({len} bytes)",
            ));
        };
        packet.clear();
        packet.extend_from_slice(&header);
        packet.extend_from_slice(&buf[start..start + len]);
        writer.write_all(&packet).map_err(|e| tr!(
            ja: "AAC を書き込めません: {e}",
            zh_hans: "无法写入 AAC：{e}",
            zh_hant: "無法寫入 AAC：{e}",
            ko: "AAC를 쓸 수 없습니다: {e}",
            en: "Could not write AAC: {e}",
        ))?;
        packets += 1;
    }
    writer.flush().map_err(|e| tr!(
        ja: "AAC を書き込めません: {e}",
        zh_hans: "无法写入 AAC：{e}",
        zh_hant: "無法寫入 AAC：{e}",
        ko: "AAC를 쓸 수 없습니다: {e}",
        en: "Could not write AAC: {e}",
    ))?;
    if let Some(error) = inp.error {
        return Err(tr!(
            ja: "音声を読み込めません: {error}",
            zh_hans: "无法读取音频：{error}",
            zh_hant: "無法讀取音訊：{error}",
            ko: "오디오를 읽을 수 없습니다: {error}",
            en: "Could not read audio: {error}",
        ));
    }
    Ok(Encoded { priming: enc.priming, frames: inp.frames_in, packets })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adts_header_fields() {
        let h = adts_header(100, 48000, 2).unwrap();
        assert_eq!(&h[..2], &[0xFF, 0xF1]);
        // 48 kHz は表の 3 番目
        assert_eq!((h[2] >> 2) & 0xF, 3);
        let frame_length = (((h[3] & 3) as usize) << 11) | ((h[4] as usize) << 3) | ((h[5] >> 5) as usize);
        assert_eq!(frame_length, 107);
        assert!(adts_header(9000, 48000, 2).is_none());
        assert!(adts_header(10, 47999, 2).is_none());
    }

    /// 署名を確かめた QTfiles64 から読み込み、VBR の符号化の準備ができる
    #[test]
    #[ignore = "iTunes が必要。ほかのテストが iTunes の DLL を読む前に確かめるため、単独で実行する"]
    fn loads_from_signed_qtfiles64_folder() {
        // iTunes のフォルダから、Apple と Microsoft の署名の DLL だけを QTfiles64 の代わりのフォルダに写す
        let itunes = PathBuf::from(std::env::var_os("ProgramFiles").unwrap()).join("iTunes");
        if !itunes.join(DLL_NAME).is_file() {
            eprintln!("skip: iTunes is not installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("vrc4k-qtfiles64-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for entry in std::fs::read_dir(&itunes).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".dll") && !name.starts_with("gnsdk_") {
                std::fs::copy(&path, dir.join(path.file_name().unwrap())).unwrap();
            }
        }
        let locked = dll_trust::lock_trusted_folder(&dir).expect("Apple and Microsoft signatures only");
        let api: &'static Api = Box::leak(Box::new(load_from(&dir.join(DLL_NAME), Some(locked)).expect("load")));
        let encoder = Encoder::with_api(api);
        assert!(encoder.is_ok(), "{:?}", encoder.err());
    }

    /// 読み取りが途中で失敗したら、成功扱いにせずエラーを返す (録画後の作り直しの対象になる)
    #[test]
    fn read_error_is_reported() {
        if !available() {
            eprintln!("skip: CoreAudio AAC がありません");
            return;
        }
        struct Failing(usize);
        impl Read for Failing {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::Error::other("broken"));
                }
                let n = buf.len().min(self.0);
                buf[..n].fill(0);
                self.0 -= n;
                Ok(n)
            }
        }
        let mut out = Vec::new();
        let error = encode_stream(&mut Failing(48_000 * 8), &mut out).unwrap_err();
        assert!(error.contains("音声を読み込めません"), "{error}");
    }

    /// CoreAudio がある PC でだけ: 1 秒のサイン波を符号化して、長さと遅延を確かめる
    #[test]
    fn encodes_when_available() {
        if !available() {
            eprintln!("skip: CoreAudio AAC がありません");
            return;
        }
        let mut pcm = Vec::new();
        for i in 0..48_000 {
            let v = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
            pcm.extend_from_slice(&v.to_le_bytes());
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        let result = encode_stream(&mut &pcm[..], &mut out).unwrap();
        assert_eq!(result.frames, 48_000);
        assert!(result.priming > 0);
        assert!(result.packets * 1024 >= 48_000 + result.priming as u64);
        assert_eq!(&out[..2], &[0xFF, 0xF1]);
    }
}
