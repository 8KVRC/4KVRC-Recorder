//! 4K 録画とプロキシを、どの GPU のどのエンコーダーで作るかを決める。
//!
//! - 4K 録画: VRChat と同じ GPU (Spout を受信している GPU)
//! - プロキシ: 内蔵 GPU やもう 1 枚の GPU があればそちら。無ければ 4K と同じ GPU
//!
//! ffmpeg の 1 回のコマンドで 2 つのエンコーダーをそれぞれ別の GPU に割り当てるには制約がある。
//! ffmpeg はソフトウェアのフレームを受けるエンコーダーに「登録した同じ種類の機器が 1 つだけならそれ」を自動で渡すため:
//! - NVIDIA どうしは `-gpu <CUDA の番号>` で分けられる
//! - メーカーが違えば (NVIDIA + Intel 内蔵 / NVIDIA + AMD 内蔵 / AMD + Intel 内蔵 など) 分けられる
//! - AMD どうし・Intel どうしは確実に分けられないので、プロキシも 4K と同じ GPU にする
//!
//! 決めた組み合わせは、実際に短い試しエンコードをして動くことを確かめてから使う
//! (古い Intel 内蔵 GPU がモニター未接続で初期化できない場合などもここで弾く)。

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::i18n::tr;
use crate::recording::gpu::{self, GpuAdapter, GpuProfile, HardwareEncoder, QsvGeneration, VENDOR_AMD};

/// 1 つのエンコーダーの割り当て。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderAssignment {
    pub encoder: HardwareEncoder,
    pub adapter_name: String,
    pub integrated: bool,
    /// NVENC の CUDA デバイス番号
    pub cuda_ordinal: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodePlan {
    pub main: GpuProfile,
    pub main_assignment: EncoderAssignment,
    /// None ならプロキシを作らない (どの GPU でもプロキシを作れなかったとき)
    pub proxy: Option<EncoderAssignment>,
    /// `-init_hw_device` など、入力より前に置く引数
    pub device_args: Vec<String>,
    /// 試しエンコードに失敗した候補があり、次善の割り当てになっている (次の録画で決め直す)
    pub degraded: bool,
}

impl EncodePlan {
    pub fn proxy_on_separate_gpu(&self) -> bool {
        self.proxy.as_ref().is_some_and(|p| {
            p.adapter_name != self.main_assignment.adapter_name || p.cuda_ordinal != self.main_assignment.cuda_ordinal
        })
    }

    pub fn describe(&self) -> String {
        let main = format!(
            "4K={} ({}, preset {})",
            self.main.encoder_name(),
            self.main_assignment.adapter_name,
            self.main.preset
        );
        match &self.proxy {
            Some(p) => format!("{main}, proxy={} ({}{})", p.encoder.encoder_name(), p.adapter_name, if p.integrated { ", iGPU" } else { "" }),
            None => format!("{main}, proxy=none"),
        }
    }
}

// ------------------------------------------------------------------ エンコーダーの引数

/// 4K 録画の映像エンコーダーの引数 (`-c:v` から)。
pub fn main_encoder_args(plan: &EncodePlan) -> Vec<String> {
    let profile = &plan.main;
    let mut args: Vec<String> = vec!["-c:v".into(), profile.encoder_name().into()];
    match profile.encoder {
        HardwareEncoder::NvidiaNvenc => {
            push_gpu(&mut args, plan, &plan.main_assignment);
            args.extend(["-rc", "constqp", "-qp", "14", "-preset", profile.preset].map(String::from));
            let split = if profile.split_encode_mode > 0 { profile.split_encode_mode } else { 15 };
            args.extend(["-split_encode_mode".into(), split.to_string()]);
            // B フレームがあると hybrid_fragmented の .mov で映像だけ数フレーム遅れて始まるため使わない
            args.extend(["-bf", "0"].map(String::from));
        }
        HardwareEncoder::AmdAmf => {
            args.extend(["-rc", "cqp", "-qp_i", "14", "-qp_p", "14", "-preset", profile.preset].map(String::from));
        }
        HardwareEncoder::IntelQsv => {
            args.extend(
                ["-profile:v", "main", "-preset", profile.preset, "-q:v", "14", "-bf", "0", "-async_depth", "4"]
                    .map(String::from),
            );
        }
    }
    args
}

/// プロキシの映像エンコーダーの引数 (`-c:v` から)。CQP30・高圧縮のプリセット。
pub fn proxy_encoder_args(plan: &EncodePlan, proxy: &EncoderAssignment) -> Vec<String> {
    let mut args: Vec<String> = vec!["-c:v".into(), proxy.encoder.encoder_name().into()];
    match proxy.encoder {
        HardwareEncoder::NvidiaNvenc => {
            push_gpu(&mut args, plan, proxy);
            args.extend(["-rc", "constqp", "-qp", "30", "-preset", "p7", "-bf", "0"].map(String::from));
        }
        HardwareEncoder::AmdAmf => {
            args.extend(["-rc", "cqp", "-qp_i", "30", "-qp_p", "30", "-quality", "quality"].map(String::from));
        }
        HardwareEncoder::IntelQsv => {
            args.extend(
                ["-profile:v", "main", "-preset", gpu::QSV_PROXY_PRESET, "-q:v", "30", "-bf", "0"].map(String::from),
            );
        }
    }
    args
}

/// CUDA の機器を登録していないときは `-gpu` で選ぶ (登録していればそれが使われる)。
fn push_gpu(args: &mut Vec<String>, plan: &EncodePlan, assignment: &EncoderAssignment) {
    let registered_cuda = plan.device_args.iter().any(|a| a.starts_with("cuda="));
    if !registered_cuda && let Some(ordinal) = assignment.cuda_ordinal {
        args.extend(["-gpu".into(), ordinal.to_string()]);
    }
}

/// 4K とプロキシの YUV の変換式 (色の行列)。両方を同じにして、編集ソフトでプロキシを切り替えても色が変わらないようにする。
/// - NVENC: BGRA を受け取ると、エンコーダーの中で必ず BT.601 で変換する (v1 から同じ)。プロキシもそれに合わせる
/// - AMF: フレームに付けた色の情報 (BT.709) に従って変換する
/// - QSV: このソフトが CPU で BT.709 の NV12 にしてから渡す
fn color_matrix(plan: &EncodePlan) -> ColorMatrix {
    if plan.main.encoder == HardwareEncoder::NvidiaNvenc { ColorMatrix::Bt601 } else { ColorMatrix::Bt709 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorMatrix {
    Bt601,
    Bt709,
}

impl ColorMatrix {
    /// swscale の out_color_matrix の名前
    fn scale_name(self) -> &'static str {
        match self {
            Self::Bt601 => "bt601",
            Self::Bt709 => "bt709",
        }
    }

    /// フレームに付ける色の情報 (ffmpeg 8 は出力の -colorspace などではなく、フレームの情報を書き込む)。
    /// mov の colr と HEVC の VUI になる。`encoder` はそのフレームを受け取るエンコーダー
    /// (AMF は BT.601 を smpte170m でしか受け付けないので、そちらで書く。変換式は bt470bg と同じ)
    fn tags(self, encoder: HardwareEncoder) -> String {
        let space = match (self, encoder) {
            (Self::Bt601, HardwareEncoder::AmdAmf) => "smpte170m",
            (Self::Bt601, _) => "bt470bg",
            (Self::Bt709, _) => "bt709",
        };
        format!("setparams=color_primaries=bt709:color_trc=bt709:colorspace={space}:range=tv")
    }
}

/// 4K 録画の映像に、エンコーダーへ渡す前にかけるフィルター (上下反転・縦向きの回転の後ろにつなぐ)。
/// QSV には CPU で NV12 (BT.709) にしてから渡す (BGRA をそのまま渡すと 4:4:4 になる・色変換が世代で違うため)。
pub fn main_video_filter(plan: &EncodePlan) -> String {
    let matrix = color_matrix(plan);
    if plan.main.encoder == HardwareEncoder::IntelQsv {
        format!("scale=out_color_matrix={}:out_range=tv,format=nv12,{}", matrix.scale_name(), matrix.tags(plan.main.encoder))
    } else {
        matrix.tags(plan.main.encoder)
    }
}

/// プロキシの縮小: バイキュービックで 640x360、4K と同じ色の行列の NV12 に 1 回の変換でまとめる (縦向きの回転はこの後)。
pub fn proxy_video_filter(plan: &EncodePlan) -> String {
    let matrix = color_matrix(plan);
    let encoder = plan.proxy.as_ref().map_or(plan.main.encoder, |p| p.encoder);
    format!(
        "scale=640:360:flags=bicubic:out_color_matrix={}:out_range=tv,format=nv12,{}",
        matrix.scale_name(),
        matrix.tags(encoder)
    )
}

/// 割り当てに合わせた `-init_hw_device` の引数。
///
/// 4K とプロキシのメーカーが同じ (= 同じ GPU) なら何も登録しない (v1 と同じく、各エンコーダーの既定の GPU を使う)。
/// AMD / Intel の機器は「そのメーカーの最初の GPU」を選ぶので、同じメーカーの GPU が 2 つある PC で
/// 登録すると、4K 録画まで別の GPU (内蔵 GPU など) に回ってしまうことがあるため。
pub fn device_args(main: &EncoderAssignment, proxy: Option<&EncoderAssignment>) -> Vec<String> {
    if proxy.is_none_or(|p| p.encoder == main.encoder) {
        return Vec::new();
    }
    let encoders: Vec<&EncoderAssignment> = std::iter::once(main).chain(proxy).collect();
    let uses = |e: HardwareEncoder| encoders.iter().any(|a| a.encoder == e);
    let mut args = Vec::new();
    if uses(HardwareEncoder::AmdAmf) {
        // AMF は登録した D3D11 の機器から作られる。AMD の最初の GPU を選ぶ
        args.extend(["-init_hw_device".into(), format!("d3d11va=amf:,vendor_id=0x{VENDOR_AMD:04x}")]);
        // NVENC は D3D11 の機器も受け取ってしまうため、CUDA の機器を登録して NVENC にはそちらを使わせる
        for nvenc in encoders.iter().filter(|a| a.encoder == HardwareEncoder::NvidiaNvenc) {
            args.extend(["-init_hw_device".into(), format!("cuda=cu:{}", nvenc.cuda_ordinal.unwrap_or(0))]);
        }
    }
    if uses(HardwareEncoder::IntelQsv) {
        // D3D11 経由で開く (D3D9/DXVA2 はモニター未接続の内蔵 GPU で失敗するため)。Intel の最初の GPU を選ぶ
        args.extend(["-init_hw_device".into(), "qsv=qs:hw_any,child_device_type=d3d11va".into()]);
    }
    args
}

// ------------------------------------------------------------------ GPU の割り当てを決める

/// Spout が受信に使っている GPU (= VRChat の GPU)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpoutGpu {
    pub name: String,
    /// Spout の D3D11 デバイスの GPU の LUID。同じ型番の GPU が 2 枚あっても見分けられる
    pub luid: Option<i64>,
}

impl SpoutGpu {
    #[cfg(test)]
    pub fn named(name: &str) -> Self {
        Self { name: name.into(), luid: None }
    }
}

/// Spout が受信に使っている GPU をもとに、録画とプロキシの GPU を決めて試す。
pub fn plan(ffmpeg: &Path, spout_adapter: &SpoutGpu, log: &mut dyn FnMut(String)) -> Result<EncodePlan, String> {
    let adapters = gpu::adapters();
    plan_with(spout_adapter, &adapters, &cuda_ordinals(&adapters), log, &mut |args| probe(ffmpeg, args))
}

type Prober<'a> = dyn FnMut(&[String]) -> Result<(), String> + 'a;

pub fn plan_with(
    spout_adapter: &SpoutGpu,
    adapters: &[GpuAdapter],
    cuda: &HashMap<i64, u32>,
    log: &mut dyn FnMut(String),
    prober: &mut Prober<'_>,
) -> Result<EncodePlan, String> {
    // 4K の GPU の候補: Spout の GPU (= VRChat の GPU) → 表にあるほかの GPU (単体 GPU が先)。
    // Spout の GPU で 4K を作れない (HEVC のエンコーダーが無い型番など) ときだけ、次の候補で試す
    let first = choose_main(spout_adapter, adapters)
        .ok_or_else(|| {
            tr!(
                ja: "対応するNVIDIA GeForce、AMD Radeon、Intel GPUが見つかりませんでした。",
                zh_hans: "找不到支持的 NVIDIA GeForce、AMD Radeon 或 Intel GPU。",
                zh_hant: "找不到支援的 NVIDIA GeForce、AMD Radeon 或 Intel GPU。",
                ko: "지원되는 NVIDIA GeForce, AMD Radeon, Intel GPU를 찾을 수 없습니다.",
                en: "No supported NVIDIA GeForce, AMD Radeon or Intel GPU was found.",
            )
        })?;
    let mut mains = vec![first];
    let mut others: Vec<&GpuAdapter> = adapters.iter().filter(|a| a.luid != mains[0].0.luid).collect();
    others.sort_by_key(|a| a.integrated);
    for adapter in others {
        if let Some(profile) = gpu::profile_for(&adapter.name) {
            mains.push((adapter.clone(), profile));
        }
    }
    let mut last_error = String::new();
    for (index, (main_adapter, main_profile)) in mains.into_iter().enumerate() {
        match plan_for_main(&main_adapter, &main_profile, adapters, cuda, log, prober) {
            Ok(mut plan) => {
                plan.degraded |= index > 0;
                return Ok(plan);
            }
            Err(error) => {
                log(format!("4K encoder unavailable on {}: {error}", main_adapter.name));
                last_error = error;
            }
        }
    }
    Err(last_error)
}

fn plan_for_main(
    main_adapter: &GpuAdapter,
    main_profile: &GpuProfile,
    adapters: &[GpuAdapter],
    cuda: &HashMap<i64, u32>,
    log: &mut dyn FnMut(String),
    prober: &mut Prober<'_>,
) -> Result<EncodePlan, String> {
    let main_profile = main_profile.clone();
    let main_assignment = assignment(main_adapter, main_profile.encoder, cuda);
    if main_profile.encoder == HardwareEncoder::IntelQsv
        && QsvGeneration::from_name(&main_adapter.name).is_some_and(|g| g.may_struggle_at_4k60())
    {
        log(format!("{} は4K60fpsの実時間エンコードに余裕が無い可能性があります。", main_adapter.name));
    }

    // プロキシの候補: 内蔵 GPU → ほかの GPU → 4K と同じ GPU
    let mut candidates: Vec<EncoderAssignment> = adapters
        .iter()
        .filter(|a| a.luid != main_adapter.luid)
        .filter_map(|a| {
            let encoder = a.encoder()?;
            if encoder == HardwareEncoder::IntelQsv && !QsvGeneration::from_name(&a.name).is_none_or(|g| g.encodes_hevc()) {
                return None;
            }
            // VR の仮想ディスプレイなどが同じ名前の別アダプターとして見えることがある。CUDA の機器でない NVIDIA は除く
            if encoder == HardwareEncoder::NvidiaNvenc && !cuda.is_empty() && !cuda.contains_key(&a.luid) {
                return None;
            }
            let routable = encoder != main_profile.encoder || encoder == HardwareEncoder::NvidiaNvenc;
            routable.then(|| assignment(a, encoder, cuda))
        })
        .collect();
    candidates.sort_by_key(|a| !a.integrated);
    candidates.push(main_assignment.clone());

    let mut degraded = false;
    for proxy in candidates {
        let mut candidate = build(&main_profile, &main_assignment, Some(proxy));
        match prober(&probe_args(&candidate)) {
            Ok(()) => {
                candidate.degraded = degraded;
                return Ok(candidate);
            }
            Err(error) => {
                log(format!("Proxy encoder unavailable: {} ({error})", candidate.describe()));
                degraded = true;
            }
        }
    }

    // プロキシをどこでも作れないときは、4K 録画だけにする
    let mut main_only = build(&main_profile, &main_assignment, None);
    main_only.degraded = true;
    prober(&probe_args(&main_only)).map_err(|error| {
        {
            let encoder = main_profile.encoder_name();
            tr!(
                ja: "{encoder}で4K録画を開始できませんでした。{error}",
                zh_hans: "无法用 {encoder} 开始 4K 录制。{error}",
                zh_hant: "無法用 {encoder} 開始 4K 錄影。{error}",
                ko: "{encoder}(으)로 4K 녹화를 시작할 수 없습니다. {error}",
                en: "Could not start 4K recording with {encoder}. {error}",
            )
        }
    })?;
    Ok(main_only)
}

fn build(main: &GpuProfile, main_assignment: &EncoderAssignment, proxy: Option<EncoderAssignment>) -> EncodePlan {
    EncodePlan {
        device_args: device_args(main_assignment, proxy.as_ref()),
        main: main.clone(),
        main_assignment: main_assignment.clone(),
        proxy,
        degraded: false,
    }
}

fn assignment(adapter: &GpuAdapter, encoder: HardwareEncoder, cuda: &HashMap<i64, u32>) -> EncoderAssignment {
    EncoderAssignment {
        encoder,
        adapter_name: adapter.name.clone(),
        integrated: adapter.integrated,
        cuda_ordinal: (encoder == HardwareEncoder::NvidiaNvenc).then(|| cuda.get(&adapter.luid).copied().unwrap_or(0)),
    }
}

/// 4K 録画の GPU: Spout を受信している GPU (= VRChat と同じ高性能 GPU) を優先する。
/// LUID で特定できればそれ (同じ型番の 2 枚でも取り違えない)、できなければ名前で探す。
/// どちらでも分からなければ、単体 GPU を内蔵 GPU より優先して最初に見つかった対応 GPU。
///
/// Spout の GPU が v1 の表に無い型番 (RTX 4050 Laptop・GTX 1660 など) でも、ほかの GPU (内蔵 GPU など) に
/// 4K を回さず、そのメーカーの標準の設定で試す (動くかは試しエンコードで確かめる)。
fn choose_main(spout_adapter: &SpoutGpu, adapters: &[GpuAdapter]) -> Option<(GpuAdapter, GpuProfile)> {
    let with_profile = |a: &GpuAdapter| gpu::profile_for(&a.name).map(|p| (a.clone(), p));
    let with_any_profile = |a: &GpuAdapter| {
        gpu::profile_for(&a.name).or_else(|| default_profile(a)).map(|p| (a.clone(), p))
    };
    if let Some(luid) = spout_adapter.luid
        && let Some(found) = adapters.iter().filter(|a| a.luid == luid).find_map(with_any_profile)
    {
        return Some(found);
    }
    let spout = spout_adapter.name.trim().to_ascii_lowercase();
    let matches_spout = |a: &GpuAdapter| {
        let name = a.name.to_ascii_lowercase();
        !spout.is_empty() && (name == spout || spout.contains(&name) || name.contains(&spout))
    };
    adapters
        .iter()
        .filter(|a| matches_spout(a))
        .find_map(with_any_profile)
        .or_else(|| adapters.iter().filter(|a| !a.integrated).find_map(with_profile))
        .or_else(|| adapters.iter().find_map(with_profile))
}

/// 表に無い型番の標準の設定 (NVIDIA: p3 = RTX 20/30 系と同じ、AMD: speed、Intel: QSV の 4K 用)。
fn default_profile(adapter: &GpuAdapter) -> Option<GpuProfile> {
    match adapter.encoder()? {
        HardwareEncoder::NvidiaNvenc => Some(GpuProfile::new(&adapter.name, HardwareEncoder::NvidiaNvenc, "p3", 0)),
        HardwareEncoder::AmdAmf => Some(GpuProfile::new(&adapter.name, HardwareEncoder::AmdAmf, "speed", 0)),
        HardwareEncoder::IntelQsv => QsvGeneration::from_name(&adapter.name)
            .is_none_or(|g| g.encodes_hevc())
            .then(|| GpuProfile::new(&adapter.name, HardwareEncoder::IntelQsv, gpu::QSV_MAIN_PRESET, 0)),
    }
}

// ------------------------------------------------------------------ 試しエンコード

/// 本番と同じ機器・エンコーダーの指定で、短い映像を 4K とプロキシの両方で作ってみる引数。
pub fn probe_args(plan: &EncodePlan) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-v", "error"].map(String::from).to_vec();
    args.extend(plan.device_args.iter().cloned());
    args.extend(["-f", "lavfi", "-i", "color=black:s=3840x2160:r=60:d=0.25"].map(String::from));
    let main_filter = main_video_filter(plan);
    let graph = if plan.proxy.is_some() {
        format!("[0:v]format=bgra,split=2[m0][p0];[m0]{main_filter}[vm];[p0]{}[vp]", proxy_video_filter(plan))
    } else {
        format!("[0:v]format=bgra,{main_filter}[vm]")
    };
    args.extend(["-filter_complex".into(), graph, "-map".into(), "[vm]".into()]);
    args.extend(main_encoder_args(plan));
    args.extend(["-f", "null", "-"].map(String::from));
    if let Some(proxy) = &plan.proxy {
        args.extend(["-map".into(), "[vp]".into()]);
        args.extend(proxy_encoder_args(plan, proxy));
        args.extend(["-f", "null", "-"].map(String::from));
    }
    args
}

/// 4K だけの割り当て (プロキシ込みの録画が本番で失敗した後、しばらく使う)。試しエンコードで確かめてから返す。
pub fn main_only(ffmpeg: &Path, plan: &EncodePlan) -> Result<EncodePlan, String> {
    let mut main_only = build(&plan.main, &plan.main_assignment, None);
    main_only.degraded = true;
    probe(ffmpeg, &probe_args(&main_only))
        .map_err(|error| {
            let encoder = plan.main.encoder_name();
            tr!(
                ja: "{encoder}で4K録画を開始できませんでした。{error}",
                zh_hans: "无法用 {encoder} 开始 4K 录制。{error}",
                zh_hant: "無法用 {encoder} 開始 4K 錄影。{error}",
                ko: "{encoder}(으)로 4K 녹화를 시작할 수 없습니다. {error}",
                en: "Could not start 4K recording with {encoder}. {error}",
            )
        })?;
    Ok(main_only)
}

fn passed_probes() -> &'static Mutex<std::collections::HashSet<Vec<String>>> {
    static PASSED: OnceLock<Mutex<std::collections::HashSet<Vec<String>>>> = OnceLock::new();
    PASSED.get_or_init(Default::default)
}

/// 覚えている試しエンコードの成功を忘れる (試しは通ったのに本番の録画で失敗したとき、次は試し直す)。
pub fn forget_probe_results() {
    passed_probes().lock().unwrap_or_else(|p| p.into_inner()).clear();
}

/// 試しエンコードに成功した引数をプロセス内で覚えておく (同じ引数は 2 回試さない)。
/// 失敗は覚えない (一時的な失敗で、アプリを再起動するまで録画できなくならないように)。
fn probe(ffmpeg: &Path, args: &[String]) -> Result<(), String> {
    let passed = passed_probes();
    if passed.lock().unwrap_or_else(|p| p.into_inner()).contains(args) {
        return Ok(());
    }
    run_probe(ffmpeg, args)?;
    passed.lock().unwrap_or_else(|p| p.into_inner()).insert(args.to_vec());
    Ok(())
}

fn run_probe(ffmpeg: &Path, args: &[String]) -> Result<(), String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    if !ffmpeg.is_file() {
        let path = ffmpeg.display();
        return Err(tr!(
            ja: "tools\\ffmpeg.exeがありません。\n{path}",
            zh_hans: "找不到 tools\\ffmpeg.exe。\n{path}",
            zh_hant: "找不到 tools\\ffmpeg.exe。\n{path}",
            ko: "tools\\ffmpeg.exe가 없습니다.\n{path}",
            en: "tools\\ffmpeg.exe is missing.\n{path}",
        ));
    }
    let mut child = Command::new(ffmpeg)
        .args(args)
        .creation_flags(0x0800_0000 | crate::recording::job::FFMPEG_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(super::ffmpeg_start_failed)?;
    // 本番の ffmpeg と同じ CPU の配置・優先度で試す
    crate::recording::job::adopt(&child);
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stderr) = stderr.as_mut() {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let text = reader.join().unwrap_or_default();
    match status {
        Some(status) if status.success() => Ok(()),
        Some(_) => Err(text.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("FFmpeg failed").trim().to_owned()),
        None => Err(tr!(
            ja: "試しエンコードがタイムアウトしました。",
            zh_hans: "测试编码超时。",
            zh_hant: "測試編碼逾時。",
            ko: "테스트 인코딩 시간이 초과되었습니다.",
            en: "The test encode timed out.",
        )),
    }
}

// ------------------------------------------------------------------ CUDA の番号

/// DXGI の LUID → CUDA のデバイス番号 (NVENC の `-gpu` と同じ番号)。nvcuda.dll が無ければ空。
pub fn cuda_ordinals(adapters: &[GpuAdapter]) -> HashMap<i64, u32> {
    let mut map = HashMap::new();
    if !adapters.iter().any(|a| a.vendor_id == gpu::VENDOR_NVIDIA) {
        return map;
    }
    type CuInit = unsafe extern "system" fn(u32) -> i32;
    type CuDeviceGetCount = unsafe extern "system" fn(*mut i32) -> i32;
    type CuDeviceGet = unsafe extern "system" fn(*mut i32, i32) -> i32;
    type CuDeviceGetLuid = unsafe extern "system" fn(*mut u8, *mut u32, i32) -> i32;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{s, w};
    unsafe {
        let Ok(module) = LoadLibraryW(w!("nvcuda.dll")) else { return map };
        let (Some(init), Some(count), Some(get), Some(luid)) = (
            GetProcAddress(module, s!("cuInit")),
            GetProcAddress(module, s!("cuDeviceGetCount")),
            GetProcAddress(module, s!("cuDeviceGet")),
            GetProcAddress(module, s!("cuDeviceGetLuid")),
        ) else {
            return map;
        };
        let init: CuInit = std::mem::transmute(init);
        let count_fn: CuDeviceGetCount = std::mem::transmute(count);
        let get: CuDeviceGet = std::mem::transmute(get);
        let luid_fn: CuDeviceGetLuid = std::mem::transmute(luid);
        if init(0) != 0 {
            return map;
        }
        let mut count = 0;
        if count_fn(&mut count) != 0 {
            return map;
        }
        for ordinal in 0..count {
            let mut device = 0;
            if get(&mut device, ordinal) != 0 {
                continue;
            }
            let mut bytes = [0u8; 8];
            let mut node_mask = 0u32;
            if luid_fn(bytes.as_mut_ptr(), &mut node_mask, device) == 0 {
                // LUID は { LowPart: u32, HighPart: i32 } のリトルエンディアン
                let low = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as i64;
                let high = i32::from_le_bytes(bytes[4..8].try_into().unwrap()) as i64;
                map.insert((high << 32) | low, ordinal as u32);
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::gpu::{VENDOR_INTEL, VENDOR_NVIDIA};

    fn adapter(name: &str, vendor: u32, luid: i64, integrated: bool) -> GpuAdapter {
        GpuAdapter {
            dxgi_index: luid as u32,
            name: name.into(),
            vendor_id: vendor,
            device_id: 0,
            luid,
            dedicated_video_memory: 0,
            integrated,
        }
    }

    fn plan_for(spout: &str, adapters: &[GpuAdapter], fail: &[&str]) -> (EncodePlan, Vec<Vec<String>>) {
        plan_for_gpu(&SpoutGpu::named(spout), adapters, fail)
    }

    fn plan_for_gpu(spout: &SpoutGpu, adapters: &[GpuAdapter], fail: &[&str]) -> (EncodePlan, Vec<Vec<String>>) {
        let mut tried = Vec::new();
        let cuda: HashMap<i64, u32> =
            adapters.iter().filter(|a| a.vendor_id == VENDOR_NVIDIA).enumerate().map(|(i, a)| (a.luid, i as u32)).collect();
        let plan = plan_with(spout, adapters, &cuda, &mut |_| {}, &mut |args: &[String]| {
            tried.push(args.to_vec());
            if fail.iter().any(|f| args.iter().any(|a| a.contains(f))) { Err("fail".into()) } else { Ok(()) }
        })
        .unwrap();
        (plan, tried)
    }

    #[test]
    fn nvidia_with_intel_igpu_uses_qsv_proxy() {
        let adapters = [
            adapter("Intel(R) UHD Graphics 770", VENDOR_INTEL, 1, true),
            adapter("NVIDIA GeForce RTX 4090", VENDOR_NVIDIA, 2, false),
        ];
        let (plan, _) = plan_for("NVIDIA GeForce RTX 4090", &adapters, &[]);
        assert_eq!(plan.main.encoder, HardwareEncoder::NvidiaNvenc);
        assert_eq!(plan.proxy.as_ref().unwrap().encoder, HardwareEncoder::IntelQsv);
        assert!(plan.proxy_on_separate_gpu());
        assert!(plan.device_args.iter().any(|a| a.starts_with("qsv=")));
        assert!(main_encoder_args(&plan).windows(2).any(|w| w == ["-gpu", "0"]));
    }

    #[test]
    fn falls_back_to_same_gpu_when_igpu_probe_fails() {
        // 古い Intel 内蔵 GPU がモニター未接続で初期化できない場合など
        let adapters = [
            adapter("Intel(R) HD Graphics 530", VENDOR_INTEL, 1, true),
            adapter("NVIDIA GeForce GTX 1080", VENDOR_NVIDIA, 2, false),
        ];
        let (plan, tried) = plan_for("NVIDIA GeForce GTX 1080", &adapters, &["hevc_qsv"]);
        assert_eq!(tried.len(), 2);
        assert!(plan.degraded, "次の録画で決め直す");
        let proxy = plan.proxy.unwrap();
        assert_eq!(proxy.encoder, HardwareEncoder::NvidiaNvenc);
        assert_eq!(proxy.adapter_name, "NVIDIA GeForce GTX 1080");
    }

    #[test]
    fn nvidia_with_amd_igpu_registers_cuda_for_nvenc() {
        let adapters = [
            adapter("NVIDIA GeForce RTX 3060", VENDOR_NVIDIA, 1, false),
            adapter("AMD Radeon(TM) Graphics", VENDOR_AMD, 2, true),
        ];
        let (plan, _) = plan_for("NVIDIA GeForce RTX 3060", &adapters, &[]);
        assert_eq!(plan.proxy.as_ref().unwrap().encoder, HardwareEncoder::AmdAmf);
        assert_eq!(
            plan.device_args,
            vec!["-init_hw_device", "d3d11va=amf:,vendor_id=0x1002", "-init_hw_device", "cuda=cu:0"]
        );
        // CUDA を登録したら -gpu は付けない
        assert!(!main_encoder_args(&plan).contains(&"-gpu".to_string()));
    }

    #[test]
    fn amd_dgpu_with_amd_igpu_keeps_proxy_on_main() {
        let adapters = [
            adapter("AMD Radeon(TM) Graphics", VENDOR_AMD, 2, true),
            adapter("AMD Radeon RX 7900 XTX", VENDOR_AMD, 1, false),
        ];
        let (plan, _) = plan_for("AMD Radeon RX 7900 XTX", &adapters, &[]);
        assert_eq!(plan.proxy.as_ref().unwrap().adapter_name, "AMD Radeon RX 7900 XTX");
        assert!(!plan.proxy_on_separate_gpu());
        // 機器を登録しない (登録すると AMD の最初の GPU = 内蔵 GPU に 4K まで回ることがある)
        assert!(plan.device_args.is_empty());
        assert!(!plan.degraded);
    }

    #[test]
    fn two_nvidia_gpus_split_by_ordinal() {
        let adapters = [
            adapter("NVIDIA GeForce RTX 5090", VENDOR_NVIDIA, 1, false),
            adapter("NVIDIA GeForce RTX 3050", VENDOR_NVIDIA, 2, false),
        ];
        let (plan, _) = plan_for("NVIDIA GeForce RTX 5090", &adapters, &[]);
        let proxy = plan.proxy.clone().unwrap();
        assert_eq!(proxy.cuda_ordinal, Some(1));
        assert!(proxy_encoder_args(&plan, &proxy).windows(2).any(|w| w == ["-gpu", "1"]));
        assert!(plan.device_args.is_empty());
    }

    /// 同じ型番の NVIDIA が 2 枚: Spout の GPU (LUID) を 4K に、もう 1 枚をプロキシにする
    #[test]
    fn identical_nvidia_gpus_follow_spout_luid() {
        let adapters = [
            adapter("NVIDIA GeForce RTX 4090", VENDOR_NVIDIA, 10, false),
            adapter("NVIDIA GeForce RTX 4090", VENDOR_NVIDIA, 20, false),
        ];
        for (spout_luid, main_ordinal, proxy_ordinal) in [(20, 1, 0), (10, 0, 1)] {
            let spout = SpoutGpu { name: "NVIDIA GeForce RTX 4090".into(), luid: Some(spout_luid) };
            let (plan, _) = plan_for_gpu(&spout, &adapters, &[]);
            assert_eq!(plan.main_assignment.cuda_ordinal, Some(main_ordinal), "spout={spout_luid}");
            let proxy = plan.proxy.clone().unwrap();
            assert_eq!(proxy.cuda_ordinal, Some(proxy_ordinal), "spout={spout_luid}");
            assert!(plan.proxy_on_separate_gpu());
            assert!(main_encoder_args(&plan).windows(2).any(|w| w == ["-gpu".to_string(), main_ordinal.to_string()]));
            assert!(proxy_encoder_args(&plan, &proxy).windows(2).any(|w| w == ["-gpu".to_string(), proxy_ordinal.to_string()]));
        }
    }

    /// v1 の表に無い型番でも、Spout の GPU (= VRChat の GPU) で 4K を作り、内蔵 GPU はプロキシに使う
    #[test]
    fn unlisted_spout_gpu_keeps_4k_instead_of_moving_to_igpu() {
        let adapters = [
            adapter("Intel(R) Iris(R) Xe Graphics", VENDOR_INTEL, 1, true),
            adapter("NVIDIA GeForce RTX 4050 Laptop GPU", VENDOR_NVIDIA, 2, false),
        ];
        let spout = SpoutGpu { name: "NVIDIA GeForce RTX 4050 Laptop GPU".into(), luid: Some(2) };
        let (plan, _) = plan_for_gpu(&spout, &adapters, &[]);
        assert_eq!(plan.main.encoder, HardwareEncoder::NvidiaNvenc);
        assert_eq!(plan.main.preset, "p3");
        assert_eq!(plan.proxy.unwrap().encoder, HardwareEncoder::IntelQsv);
    }

    /// Spout の GPU で 4K を作れない (HEVC エンコーダーの無い型番など) ときは、表にあるほかの GPU で 4K を作る
    /// NVENC の 4K (BT.601) + AMF のプロキシ: AMF には BT.601 を smpte170m で伝える (bt470bg は AMF が無視する)
    #[test]
    fn amf_proxy_gets_bt601_as_smpte170m() {
        let adapters = [
            adapter("NVIDIA GeForce RTX 3060", VENDOR_NVIDIA, 1, false),
            adapter("AMD Radeon(TM) Graphics", VENDOR_AMD, 2, true),
        ];
        let (plan, _) = plan_for("NVIDIA GeForce RTX 3060", &adapters, &[]);
        assert!(main_video_filter(&plan).contains("colorspace=bt470bg"));
        let proxy = proxy_video_filter(&plan);
        assert!(proxy.contains("out_color_matrix=bt601") && proxy.contains("colorspace=smpte170m"), "{proxy}");
    }

    #[test]
    fn falls_back_to_next_gpu_when_spout_gpu_cannot_encode() {
        let adapters = [
            adapter("Intel(R) UHD Graphics 630", VENDOR_INTEL, 1, true),
            adapter("NVIDIA GeForce GTX 970", VENDOR_NVIDIA, 2, false),
        ];
        let spout = SpoutGpu { name: "NVIDIA GeForce GTX 970".into(), luid: Some(2) };
        let (plan, _) = plan_for_gpu(&spout, &adapters, &["hevc_nvenc"]);
        assert_eq!(plan.main.encoder, HardwareEncoder::IntelQsv);
        assert!(plan.degraded);
    }

    #[test]
    fn intel_igpu_is_not_chosen_for_main_over_dgpu() {
        let adapters = [
            adapter("Intel(R) Iris(R) Xe Graphics", VENDOR_INTEL, 1, true),
            adapter("NVIDIA GeForce RTX 4060 Laptop GPU", VENDOR_NVIDIA, 2, false),
        ];
        // Spout の GPU が分からなくても単体 GPU を優先する
        let (plan, _) = plan_for("", &adapters, &[]);
        assert_eq!(plan.main.encoder, HardwareEncoder::NvidiaNvenc);
        assert_eq!(plan.proxy.unwrap().encoder, HardwareEncoder::IntelQsv);
    }

    #[test]
    fn intel_only_uses_qsv_for_both_with_nv12_main() {
        let adapters = [adapter("Intel(R) Arc(TM) Graphics", VENDOR_INTEL, 1, true)];
        let (plan, _) = plan_for("Intel(R) Arc(TM) Graphics", &adapters, &[]);
        assert_eq!(plan.main.encoder, HardwareEncoder::IntelQsv);
        assert!(main_video_filter(&plan).contains("format=nv12"));
        assert!(main_video_filter(&plan).contains("colorspace=bt709"));
        assert!(proxy_video_filter(&plan).contains("out_color_matrix=bt709"));
        let args = main_encoder_args(&plan);
        assert!(args.windows(2).any(|w| w == ["-q:v", "14"]));
        assert!(args.windows(2).any(|w| w == ["-preset", "veryfast"]));
    }

    #[test]
    fn virtual_nvidia_adapter_without_cuda_is_not_a_proxy_gpu() {
        let adapters = [
            adapter("NVIDIA GeForce RTX 5090", VENDOR_NVIDIA, 1, false),
            adapter("NVIDIA GeForce RTX 5090", VENDOR_NVIDIA, 2, false),
        ];
        let cuda: HashMap<i64, u32> = [(1, 0)].into();
        let mut tried = 0;
        let plan = plan_with(&SpoutGpu::named("NVIDIA GeForce RTX 5090"), &adapters, &cuda, &mut |_| {}, &mut |_: &[String]| {
            tried += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(tried, 1, "同じ GPU のプロキシだけを試す");
        assert!(!plan.proxy_on_separate_gpu());
    }

    #[test]
    fn no_proxy_when_every_proxy_probe_fails() {
        let adapters = [adapter("NVIDIA GeForce RTX 3070", VENDOR_NVIDIA, 1, false)];
        let (plan, _) = plan_for("NVIDIA GeForce RTX 3070", &adapters, &["640:360"]);
        assert!(plan.proxy.is_none());
    }

    /// この PC で実際に試しエンコードして、割り当てを決められる (中身は PC による)
    #[test]
    #[ignore = "GPU と ffmpeg が必要"]
    fn plans_on_this_pc() {
        let ffmpeg = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools").join("ffmpeg.exe");
        let adapters = gpu::adapters();
        eprintln!("{adapters:#?}\ncuda={:?}", cuda_ordinals(&adapters));
        let plan = plan(&ffmpeg, &SpoutGpu::default(), &mut |line| eprintln!("{line}")).unwrap();
        eprintln!("{}", plan.describe());
        assert!(plan.proxy.is_some());
    }
}
