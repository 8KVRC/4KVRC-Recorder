//! GPU の一覧と、GPU 名から録画プロファイル (エンコーダーとプリセット) を選ぶ処理。

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FEATURE_ARCHITECTURE, D3D12_FEATURE_DATA_ARCHITECTURE, D3D12CreateDevice, ID3D12Device,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory1};

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_AMD_ALT: u32 = 0x1022;
pub const VENDOR_INTEL: u32 = 0x8086;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HardwareEncoder {
    NvidiaNvenc,
    AmdAmf,
    IntelQsv,
}

impl HardwareEncoder {
    pub fn encoder_name(self) -> &'static str {
        match self {
            Self::NvidiaNvenc => "hevc_nvenc",
            Self::AmdAmf => "hevc_amf",
            Self::IntelQsv => "hevc_qsv",
        }
    }

    pub fn for_vendor(vendor_id: u32) -> Option<Self> {
        match vendor_id {
            VENDOR_NVIDIA => Some(Self::NvidiaNvenc),
            VENDOR_AMD | VENDOR_AMD_ALT => Some(Self::AmdAmf),
            VENDOR_INTEL => Some(Self::IntelQsv),
            _ => None,
        }
    }
}

/// 4K 録画 (本編) 用のプロファイル。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuProfile {
    pub adapter_name: String,
    pub encoder: HardwareEncoder,
    pub preset: &'static str,
    pub split_encode_mode: u32,
}

impl GpuProfile {
    pub fn new(adapter_name: &str, encoder: HardwareEncoder, preset: &'static str, split_encode_mode: u32) -> Self {
        Self { adapter_name: adapter_name.to_owned(), encoder, preset, split_encode_mode }
    }

    pub fn encoder_name(&self) -> &'static str {
        self.encoder.encoder_name()
    }
}

/// Windows に見えている GPU 1 つ。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuAdapter {
    /// DXGI の列挙順 (このプロセスから見た順。ffmpeg からは順番が違うことがあるので、ffmpeg へは渡さない)
    pub dxgi_index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    /// 物理 GPU を見分ける ID
    pub luid: i64,
    pub dedicated_video_memory: u64,
    /// CPU 内蔵 GPU (メモリを CPU と共有する)
    pub integrated: bool,
}

impl GpuAdapter {
    pub fn encoder(&self) -> Option<HardwareEncoder> {
        HardwareEncoder::for_vendor(self.vendor_id)
    }
}

/// ソフトウェア描画以外の GPU を、同じ物理 GPU を重ねずに列挙する。
pub fn adapters() -> Vec<GpuAdapter> {
    let mut list: Vec<GpuAdapter> = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return list;
        };
        let mut index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            let dxgi_index = index;
            index += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 || desc.VendorId == 0x1414 {
                continue;
            }
            let luid = ((desc.AdapterLuid.HighPart as i64) << 32) | desc.AdapterLuid.LowPart as i64;
            if list.iter().any(|a| a.luid == luid) {
                continue;
            }
            let length = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..length]);
            let dedicated = desc.DedicatedVideoMemory as u64;
            list.push(GpuAdapter {
                dxgi_index,
                integrated: is_integrated(&adapter).unwrap_or_else(|| guess_integrated(desc.VendorId, dedicated, &name)),
                name,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                luid,
                dedicated_video_memory: dedicated,
            });
        }
    }
    list
}

/// D3D12 の「メモリを CPU と共有するか (UMA)」で内蔵 GPU を見分ける。
fn is_integrated(adapter: &IDXGIAdapter1) -> Option<bool> {
    unsafe {
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut device).ok()?;
        let device = device?;
        let mut data = D3D12_FEATURE_DATA_ARCHITECTURE::default();
        device
            .CheckFeatureSupport(
                D3D12_FEATURE_ARCHITECTURE,
                &mut data as *mut _ as *mut _,
                std::mem::size_of::<D3D12_FEATURE_DATA_ARCHITECTURE>() as u32,
            )
            .ok()?;
        Some(data.UMA.as_bool())
    }
}

/// D3D12 で調べられないときの推測。Intel の Arc 以外と、専用メモリの小さい AMD は内蔵。
fn guess_integrated(vendor_id: u32, dedicated: u64, name: &str) -> bool {
    match vendor_id {
        VENDOR_INTEL => !name.to_ascii_uppercase().contains("ARC(TM) A") && !name.to_ascii_uppercase().contains("ARC(TM) B"),
        VENDOR_AMD | VENDOR_AMD_ALT => dedicated <= 1 << 30,
        _ => false,
    }
}

#[cfg(test)]
pub fn from_adapter_names<I, S>(names: I) -> Option<GpuProfile>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for name in names {
        let name = name.as_ref();
        if let Some(profile) = profile_for(name) {
            return Some(profile);
        }
    }
    None
}

/// 4K 録画用のプロファイル。NVIDIA と AMD は v1 の表と同じ。
pub fn profile_for(name: &str) -> Option<GpuProfile> {
    if let Some((model, suffix)) = find_model(name, "RTX", 4, 4) {
        let ti = suffix.to_ascii_uppercase().contains("TI");
        if model >= 5090 {
            return Some(GpuProfile::new(name, HardwareEncoder::NvidiaNvenc, "p7", 3));
        }
        if (4080..5000).contains(&model) || model >= 5080 || ((model == 4070 || model == 5070) && ti) {
            return Some(GpuProfile::new(name, HardwareEncoder::NvidiaNvenc, "p5", 2));
        }
        if (2000..4000).contains(&model) || (4060..=4070).contains(&model) || (5050..=5070).contains(&model) {
            return Some(GpuProfile::new(name, HardwareEncoder::NvidiaNvenc, "p3", 0));
        }
    }

    if let Some((model, _)) = find_model(name, "GTX", 3, 4)
        && (900..1100).contains(&model)
    {
        return Some(GpuProfile::new(name, HardwareEncoder::NvidiaNvenc, "p2", 0));
    }

    if let Some((model, _)) = find_model(name, "RX", 4, 4) {
        if (5000..7000).contains(&model) {
            return Some(GpuProfile::new(name, HardwareEncoder::AmdAmf, "speed", 0));
        }
        if (7000..10000).contains(&model) {
            return Some(GpuProfile::new(name, HardwareEncoder::AmdAmf, "balanced", 0));
        }
    }

    // Intel QSV: 世代によらず「CQP14・速度優先 (veryfast)」で統一する (世代ごとの性能は QsvGeneration を参照)。
    if let Some(generation) = QsvGeneration::from_name(name)
        && generation.encodes_hevc()
    {
        return Some(GpuProfile::new(name, HardwareEncoder::IntelQsv, QSV_MAIN_PRESET, 0));
    }
    None
}

/// QSV の 4K 録画のプリセット (TargetUsage 7: いちばん軽い)。
pub const QSV_MAIN_PRESET: &str = "veryfast";
/// QSV のプロキシのプリセット (TargetUsage 1: いちばん高圧縮。640x360 なので負荷は小さい)。
pub const QSV_PROXY_PRESET: &str = "veryslow";

/// Intel GPU の世代 (HEVC 8bit 4:2:0 のハードウェアエンコードの能力)。
///
/// | 世代 | 例 | HEVC エンコード | 4K60 CQP14 の実時間 |
/// |---|---|---|---|
/// | Gen9 / 9.5 | HD 5xx, UHD 6xx, Iris 5xx/6xx (Skylake〜Comet Lake) | PAK + シェーダー (EU を使う) | 厳しい。iGPU が描画で忙しいと落ちる |
/// | Gen11 | Iris Plus (Ice Lake) | VDENC / PAK | 余裕は少ない |
/// | Gen12 Xe-LP | Iris Xe, UHD 7xx (Tiger〜Raptor Lake) | VDENC / PAK | おおむね可能 |
/// | Xe-HPG 以降 | Arc A/B, Core Ultra の Arc Graphics, Lunar Lake | VDENC のみ | 余裕あり |
/// | それより前 | HD 4xxx/5xxx/6000 (Haswell, Broadwell) | なし | 使えない |
///
/// どの世代も、古いドライバーや D3D9 の経路ではモニターを接続していない iGPU で初期化に失敗することがある。
/// ffmpeg 8 は D3D11 経由で開くので多くの場合は問題ないが、実際に動くかは起動時の試しエンコードで確かめる。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QsvGeneration {
    Legacy,
    Gen9,
    Gen11,
    Gen12,
    XeHpg,
    Unknown,
}

impl QsvGeneration {
    pub fn from_name(name: &str) -> Option<Self> {
        let upper = name.to_ascii_uppercase().replace("(R)", "").replace("(TM)", "");
        let intel_graphics = upper.contains("INTEL")
            || upper.contains("ARC ")
            || upper.contains("IRIS")
            || upper.contains("HD GRAPHICS")
            || upper.contains("UHD GRAPHICS");
        if !intel_graphics || upper.contains("NVIDIA") || upper.contains("RADEON") {
            return None;
        }
        if upper.contains("ARC") {
            return Some(Self::XeHpg);
        }
        if upper.contains("IRIS XE") {
            return Some(Self::Gen12);
        }
        let number = graphics_number(&upper);
        if upper.contains("UHD GRAPHICS") {
            return Some(match number {
                Some(n) if (700..800).contains(&n) => Self::Gen12,
                Some(n) if (600..700).contains(&n) => Self::Gen9,
                _ => Self::Unknown,
            });
        }
        if upper.contains("IRIS PLUS") {
            return Some(match number {
                Some(n) if (600..700).contains(&n) => Self::Gen9,
                _ => Self::Gen11,
            });
        }
        if upper.contains("IRIS") || upper.contains("HD GRAPHICS") {
            return Some(match number {
                Some(n) if n >= 1000 => Self::Legacy,
                Some(n) if (500..700).contains(&n) => Self::Gen9,
                Some(_) => Self::Legacy,
                None => Self::Unknown,
            });
        }
        Some(Self::Unknown)
    }

    pub fn encodes_hevc(self) -> bool {
        self != Self::Legacy
    }

    /// 4K60 の実時間エンコードに余裕が無いかもしれない世代。
    pub fn may_struggle_at_4k60(self) -> bool {
        matches!(self, Self::Gen9 | Self::Gen11 | Self::Unknown)
    }
}

/// "GRAPHICS 630" や "GRAPHICS P530" の型番。
fn graphics_number(upper: &str) -> Option<u32> {
    let rest = &upper[upper.find("GRAPHICS")? + "GRAPHICS".len()..];
    let rest = rest.trim_start().trim_start_matches('P');
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// v1 の正規表現 `<prefix>\s*(\d{min,max})\s*(Ti|SUPER)?` と同じ判定 (大文字小文字は無視)。
/// 先頭から順に探し、最初に条件を満たした箇所の (型番, 後続サフィックス) を返す。
fn find_model(name: &str, prefix: &str, min_digits: usize, max_digits: usize) -> Option<(u32, String)> {
    let upper = name.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut start = 0;
    while let Some(found) = upper[start..].find(prefix) {
        let mut index = start + found + prefix.len();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let digit_count = bytes[index..].iter().take_while(|b| b.is_ascii_digit()).count();
        // 正規表現の \d{min,max} は貪欲に最大 max 桁まで読み、後続の桁は無視する。
        if digit_count >= min_digits {
            let digits = digit_count.min(max_digits);
            let model: u32 = upper[index..index + digits].parse().ok()?;
            let mut rest = index + digits;
            while rest < bytes.len() && bytes[rest].is_ascii_whitespace() {
                rest += 1;
            }
            let suffix = if upper[rest..].starts_with("TI") {
                "Ti".to_owned()
            } else if upper[rest..].starts_with("SUPER") {
                "SUPER".to_owned()
            } else {
                String::new()
            };
            return Some((model, suffix));
        }
        start += found + prefix.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_profile(name: &str, preset: &str, split: u32) {
        let profile = from_adapter_names([name]).unwrap_or_else(|| panic!("No profile for {name}"));
        assert_eq!((profile.preset, profile.split_encode_mode), (preset, split), "{name}");
    }

    #[test]
    fn gpu_profiles_match_v1() {
        assert_profile("NVIDIA GeForce GTX 1080 Ti", "p2", 0);
        assert_profile("NVIDIA GeForce GTX 980", "p2", 0);
        assert_profile("NVIDIA GeForce RTX 2060", "p3", 0);
        assert_profile("NVIDIA GeForce RTX 3070", "p3", 0);
        assert_profile("NVIDIA GeForce RTX 4060 Ti", "p3", 0);
        assert_profile("NVIDIA GeForce RTX 4070 SUPER", "p3", 0);
        assert_profile("NVIDIA GeForce RTX 4070 Ti SUPER", "p5", 2);
        assert_profile("NVIDIA GeForce RTX 4070 Ti", "p5", 2);
        assert_profile("NVIDIA GeForce RTX 4080 SUPER", "p5", 2);
        assert_profile("NVIDIA GeForce RTX 4090", "p5", 2);
        assert_profile("NVIDIA GeForce RTX 5060", "p3", 0);
        assert_profile("NVIDIA GeForce RTX 5070", "p3", 0);
        assert_profile("NVIDIA GeForce RTX 5070 Ti", "p5", 2);
        assert_profile("NVIDIA GeForce RTX 5080", "p5", 2);
        assert_profile("NVIDIA GeForce RTX 5090", "p7", 3);
        assert_profile("AMD Radeon RX 5700 XT", "speed", 0);
        assert_profile("AMD Radeon RX 6800 XT", "speed", 0);
        assert_profile("AMD Radeon RX 7900 XTX", "balanced", 0);
        assert_profile("AMD Radeon RX 9070 XT", "balanced", 0);
        assert_eq!(from_adapter_names(["NVIDIA GeForce RTX 5090"]).unwrap().encoder_name(), "hevc_nvenc");
        assert_eq!(from_adapter_names(["AMD Radeon RX 9070 XT"]).unwrap().encoder_name(), "hevc_amf");
    }

    #[test]
    fn unsupported_gpus() {
        assert!(from_adapter_names(["Intel(R) HD Graphics 4600"]).is_none(), "QSV で HEVC を作れない世代");
        assert!(from_adapter_names(["NVIDIA GeForce GTX 1660 SUPER"]).is_none());
        assert!(from_adapter_names(["Microsoft Basic Render Driver"]).is_none());
        assert!(from_adapter_names(Vec::<String>::new()).is_none());
    }

}

#[cfg(test)]
mod intel_tests {
    use super::*;

    #[test]
    fn qsv_generations() {
        let g = |n: &str| QsvGeneration::from_name(n);
        assert_eq!(g("Intel(R) UHD Graphics 770"), Some(QsvGeneration::Gen12));
        assert_eq!(g("Intel(R) Iris(R) Xe Graphics"), Some(QsvGeneration::Gen12));
        assert_eq!(g("Intel(R) UHD Graphics 630"), Some(QsvGeneration::Gen9));
        assert_eq!(g("Intel(R) HD Graphics 530"), Some(QsvGeneration::Gen9));
        assert_eq!(g("Intel(R) HD Graphics P530"), Some(QsvGeneration::Gen9));
        assert_eq!(g("Intel(R) Iris(R) Plus Graphics"), Some(QsvGeneration::Gen11));
        assert_eq!(g("Intel(R) Iris(R) Plus Graphics 655"), Some(QsvGeneration::Gen9));
        assert_eq!(g("Intel(R) Arc(TM) A770 Graphics"), Some(QsvGeneration::XeHpg));
        assert_eq!(g("Intel(R) Arc(TM) Graphics"), Some(QsvGeneration::XeHpg));
        assert_eq!(g("Intel(R) Arc(TM) 140V GPU (16GB)"), Some(QsvGeneration::XeHpg));
        assert_eq!(g("Intel(R) Arc(TM) B580 Graphics"), Some(QsvGeneration::XeHpg));
        assert_eq!(g("Intel(R) HD Graphics 4600"), Some(QsvGeneration::Legacy));
        assert_eq!(g("Intel(R) HD Graphics 6000"), Some(QsvGeneration::Legacy));
        assert_eq!(g("Intel(R) UHD Graphics"), Some(QsvGeneration::Unknown));
        assert_eq!(g("NVIDIA GeForce RTX 4090"), None);
        assert_eq!(g("AMD Radeon(TM) Graphics"), None);
    }

    #[test]
    fn intel_main_profile() {
        let p = from_adapter_names(["Intel(R) Arc(TM) A770 Graphics"]).unwrap();
        assert_eq!((p.encoder, p.preset), (HardwareEncoder::IntelQsv, QSV_MAIN_PRESET));
        assert!(from_adapter_names(["Intel(R) HD Graphics 4600"]).is_none());
        // NVIDIA と Intel が両方あるときは先に見つかったほう (v1 と同じ「最初の対応 GPU」)
        let p = from_adapter_names(["NVIDIA GeForce RTX 3060", "Intel(R) UHD Graphics 770"]).unwrap();
        assert_eq!(p.encoder, HardwareEncoder::NvidiaNvenc);
    }

    #[test]
    #[ignore = "この PC の GPU を表示するだけ"]
    fn list_this_pc() {
        for a in adapters() {
            eprintln!("{a:?}");
        }
    }
}
