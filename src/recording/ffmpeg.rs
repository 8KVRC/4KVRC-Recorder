//! 同梱 ffmpeg.exe の起動と、録画用コマンドライン引数の組み立て。
//!
//! 1 つの ffmpeg で 4K 録画とプロキシ (640x360) を同時に書き出す。同じ入力を分岐 (split / asplit) して
//! それぞれ CFR 60fps にするので、フレーム数・長さが一致し、止めるときも同時に止まる。

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::constants::FRAMES_PER_SECOND;
use crate::i18n::{tr, with_detail};
use crate::logger::FileLogger;
use crate::recording::encode_plan::{self, EncodePlan};
use crate::recording::job;
use crate::settings::RecordingOrientation;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// ffmpeg が読み取る音声パイプの情報。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPipeInput {
    pub path: String,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub channels: u16,
}

/// プロキシの音声の作り方。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyAudioOutput {
    /// ffmpeg の AAC で、プロキシのファイルに直接入れる
    FfmpegAac,
    /// 各音声トラックの PCM (f32le) を、このパイプへ書き出す (CoreAudio AAC で符号化して、あとで入れる)
    Pipes(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyOutput {
    /// `FfmpegAac` なら完成したプロキシ、`Pipes` なら映像だけの一時ファイル
    pub path: String,
    pub audio: ProxyAudioOutput,
}

/// 録画 1 回分の指定。
pub struct RecordingRequest<'a> {
    pub output: &'a str,
    pub plan: &'a EncodePlan,
    pub orientation: RecordingOrientation,
    pub vrchat_audio: &'a AudioPipeInput,
    pub microphone_audio: Option<&'a AudioPipeInput>,
    pub separate_microphone_track: bool,
    pub proxy: Option<&'a ProxyOutput>,
}

pub struct FfmpegRunner {
    path: PathBuf,
    logger: Arc<FileLogger>,
}

impl FfmpegRunner {
    pub fn new(path: PathBuf, logger: Arc<FileLogger>) -> Self {
        Self { path, logger }
    }

    pub fn start_recording(&self, request: &RecordingRequest<'_>) -> Result<VideoEncoderSession, String> {
        let arguments = build_recording_arguments(request)?;
        let mut child = self
            .command()
            .args(&arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(super::ffmpeg_start_failed)?;
        job::adopt(&child);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(spawn_reader);
        let stderr = child.stderr.take().map(spawn_reader);
        Ok(VideoEncoderSession { child, stdin, stdout, stderr, logger: self.logger.clone(), stopped: false })
    }

/// ffmpeg を起動して、標準出力を読めるようにする (録画後に 4K 録画の音声を取り出すときなど)。
    /// 標準エラー出力は別のスレッドで集める。
    pub fn spawn_reading(&self, arguments: &[String]) -> Result<(Child, std::process::ChildStdout, JoinHandle<String>), String> {
        let mut child = self
            .command()
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(super::ffmpeg_start_failed)?;
        job::adopt(&child);
        let stdout = child.stdout.take().ok_or_else(ffmpeg_output_unreadable)?;
        let stderr = child.stderr.take().map(spawn_reader).ok_or_else(ffmpeg_output_unreadable)?;
        Ok((child, stdout, stderr))
    }

    /// 短く終わる ffmpeg を実行する (プロキシの仕上げなど)。失敗したら標準エラー出力の最後の行を返す。
    pub fn run(&self, arguments: &[String], timeout: Duration) -> Result<(), String> {
        let mut child = self
            .command()
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(super::ffmpeg_start_failed)?;
        job::adopt(&child);
        let stderr = child.stderr.take().map(spawn_reader);
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let text = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
        match status {
            Some(status) if status.success() => Ok(()),
            Some(_) => Err(text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("FFmpeg failed").trim().to_owned()),
            None => Err(tr!(
                ja: "FFmpegの処理がタイムアウトしました。",
                zh_hans: "FFmpeg 处理超时。",
                zh_hant: "FFmpeg 處理逾時。",
                ko: "FFmpeg 처리 시간이 초과되었습니다.",
                en: "FFmpeg timed out.",
            )),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.path);
        command.creation_flags(CREATE_NO_WINDOW | job::FFMPEG_PRIORITY_CLASS);
        command
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut reader: R) -> JoinHandle<String> {
    std::thread::Builder::new()
        .name("4KVRC FFmpeg Output".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = reader.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
        .expect("failed to start FFmpeg output reader")
}

const AUDIO_RESAMPLE: &str = "aresample=48000:async=1:first_pts=0";

pub fn build_recording_arguments(request: &RecordingRequest<'_>) -> Result<Vec<String>, String> {
    let plan = request.plan;
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-y"].map(String::from).to_vec();
    // GPU の指定 (プロキシを別の GPU で作るときなど)
    args.extend(plan.device_args.iter().cloned());
    args.extend(
        [
            "-f", "rawvideo", "-pixel_format", "bgra", "-video_size", "3840x2160",
            "-framerate", "60", "-use_wallclock_as_timestamps", "1", "-i", "pipe:0",
        ]
        .map(String::from),
    );
    add_audio_input(&mut args, request.vrchat_audio)?;
    if let Some(microphone) = request.microphone_audio {
        add_audio_input(&mut args, microphone)?;
    }

    // ---- 音声: トラックごとのラベル
    let mut graph: Vec<String> = vec![format!("[1:a]{AUDIO_RESAMPLE}[vr]")];
    let mut tracks: Vec<&str> = match (request.microphone_audio, request.separate_microphone_track) {
        (None, _) => vec!["vr"],
        (Some(_), true) => {
            graph.push(format!("[2:a]{AUDIO_RESAMPLE}[mic]"));
            vec!["vr", "mic"]
        }
        (Some(_), false) => {
            graph.push(format!("[2:a]{AUDIO_RESAMPLE}[mic]"));
            graph.push(
                "[vr][mic]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95[aout]".into(),
            );
            vec!["aout"]
        }
    };
    let separate_tracks = tracks.len() == 2;

    // ---- 映像
    let main_pixel = encode_plan::main_video_filter(plan);
    let portrait = request.orientation == RecordingOrientation::Portrait;
    let proxy = request.proxy.filter(|_| plan.proxy.is_some());
    let mut proxy_tracks: Vec<String> = Vec::new();
    // 映像と音声は別々のフィルターグラフにする (同じグラフだと 1 つのスレッドで処理され、
    // 映像の縮小を待つ間に音声が、音声を待つ間に映像が止まり、実時間で処理できなくなる)
    let mut video_graph: Option<String> = None;
    let main_video_map: String;
    let mut main_video_filter: Option<String> = None;
    if proxy.is_some() {
        // 上下反転 (Spout は上下逆) は分岐の前、縦向きの回転はそれぞれ (プロキシは縮小してから回すので軽い)
        let rotate = if portrait { ",transpose=2" } else { "" };
        video_graph = Some(format!(
            "[0:v]vflip,split=2[vm0][vp0];[vm0]null{rotate},{main_pixel}[vm];[vp0]{}{rotate}[vp]",
            encode_plan::proxy_video_filter(plan)
        ));
        main_video_map = "[vm]".into();
        for track in &mut tracks {
            graph.push(format!("[{track}]asplit=2[{track}_m][{track}_p]"));
            proxy_tracks.push(format!("[{track}_p]"));
        }
    } else {
        main_video_map = "0:v:0".into();
        let rotate = if portrait { "vflip,transpose=2" } else { "vflip" };
        main_video_filter = Some(format!("{rotate},{main_pixel}"));
    }
    let main_tracks: Vec<String> =
        tracks.iter().map(|t| if proxy.is_some() { format!("[{t}_m]") } else { format!("[{t}]") }).collect();

    if let Some(video_graph) = video_graph {
        args.extend(["-filter_complex".into(), video_graph]);
    }
    args.extend(["-filter_complex".into(), graph.join(";"), "-map".into(), main_video_map]);
    for track in &main_tracks {
        args.extend(["-map".into(), track.clone()]);
    }
    if separate_tracks {
        add_track_titles(&mut args);
    }

    // ---- 4K 録画の出力
    if let Some(filter) = main_video_filter {
        args.extend(["-vf".into(), filter]);
    }
    args.extend(encode_plan::main_encoder_args(plan));
    let fps = FRAMES_PER_SECOND.to_string();
    args.extend(["-fps_mode", "cfr", "-r", &fps, "-tag:v", "hvc1"].map(String::from));
    args.extend(["-c:a", "pcm_s16le", "-ar", "48000", "-ac", "2", "-movflags", "+hybrid_fragmented"].map(String::from));
    args.push(request.output.to_owned());

    // ---- プロキシの出力
    if let (Some(proxy), Some(assignment)) = (proxy, plan.proxy.as_ref()) {
        args.extend(["-map".into(), "[vp]".into()]);
        if let ProxyAudioOutput::FfmpegAac = proxy.audio {
            for track in &proxy_tracks {
                args.extend(["-map".into(), track.clone()]);
            }
            if separate_tracks {
                add_track_titles(&mut args);
            }
        }
        args.extend(encode_plan::proxy_encoder_args(plan, assignment));
        args.extend(["-fps_mode", "cfr", "-r", &fps, "-tag:v", "hvc1"].map(String::from));
        match &proxy.audio {
            ProxyAudioOutput::FfmpegAac => {
                args.extend(["-c:a", "aac", "-q:a", "0", "-aac_coder", "twoloop", "-ar", "48000", "-ac", "2"].map(String::from));
            }
            ProxyAudioOutput::Pipes(_) => args.push("-an".into()),
        }
        // 通常の .mov (断片化しない): AAC の先頭の遅延と末尾の埋め草を編集リストで正しく除くため。
        // タイムスケールを 48 kHz にして、編集リストの長さをサンプル単位で正確にする。
        args.extend(["-movie_timescale", "48000"].map(String::from));
        args.push(proxy.path.clone());

        if let ProxyAudioOutput::Pipes(pipes) = &proxy.audio {
            if pipes.len() != proxy_tracks.len() {
                return Err(tr!(
                    ja: "プロキシの音声パイプの数が音声トラックの数と合いません。",
                    zh_hans: "代理文件的音频管道数与音轨数不一致。",
                    zh_hant: "代理檔案的音訊管道數與音軌數不一致。",
                    ko: "프록시 오디오 파이프 수가 오디오 트랙 수와 맞지 않습니다.",
                    en: "The number of proxy audio pipes does not match the number of audio tracks.",
                ));
            }
            for (track, pipe) in proxy_tracks.iter().zip(pipes) {
                args.extend(["-map".into(), track.clone()]);
                args.extend(["-c:a", "pcm_f32le", "-ar", "48000", "-ac", "2", "-f", "f32le"].map(String::from));
                args.push(pipe.clone());
            }
        }
    }
    Ok(args)
}

fn add_track_titles(args: &mut Vec<String>) {
    args.extend(
        [
            "-metadata:s:a:0", "title=VRChat", "-metadata:s:a:1", "title=Microphone",
            "-disposition:a:0", "default", "-disposition:a:1", "0",
        ]
        .map(String::from),
    );
}

fn add_audio_input(args: &mut Vec<String>, input: &AudioPipeInput) -> Result<(), String> {
    if input.bits_per_sample != 16 {
        let bits = input.bits_per_sample;
        return Err(tr!(
            ja: "音声形式 {bits}bit はサポートされていません。",
            zh_hans: "不支持 {bits} 位音频格式。",
            zh_hant: "不支援 {bits} 位元音訊格式。",
            ko: "{bits}비트 오디오 형식은 지원되지 않습니다.",
            en: "{bits}-bit audio is not supported.",
        ));
    }
    args.extend(
        [
            "-thread_queue_size", "512", "-probesize", "32", "-analyzeduration", "0", "-f", "s16le",
            "-ar", &input.sample_rate.to_string(), "-ac", &input.channels.to_string(),
            "-i", &input.path,
        ]
        .map(String::from),
    );
    Ok(())
}

/// 録画中の ffmpeg プロセス。標準入力へ BGRA フレームを書き込む。
pub struct VideoEncoderSession {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<JoinHandle<String>>,
    stderr: Option<JoinHandle<String>>,
    logger: Arc<FileLogger>,
    stopped: bool,
}

impl VideoEncoderSession {
    /// フレーム書き込み用の標準入力を取り出す (書き込みスレッドへ渡す)。
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// ほかのスレッドから ffmpeg を強制終了するためのもの (標準入力を読まなくなって書き込みが止まったとき)。
    pub fn killer(&self) -> ProcessKiller {
        ProcessKiller(self.child.id())
    }

    /// 標準入力を閉じて ffmpeg の終了 (ファイルの確定) を待つ。
    pub fn finish(mut self, stdin: Option<ChildStdin>) -> Result<(), String> {
        self.stopped = true;
        if let Some(mut stdin) = stdin.or_else(|| self.stdin.take()) {
            let _ = stdin.flush();
            drop(stdin);
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                Ok(None) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Err(tr!(
                        ja: "FFmpegの終了処理がタイムアウトしました。",
                        zh_hans: "等待 FFmpeg 结束超时。",
                        zh_hant: "等待 FFmpeg 結束逾時。",
                        ko: "FFmpeg 종료 처리 시간이 초과되었습니다.",
                        en: "Waiting for FFmpeg to finish timed out.",
                    ));
                }
                Err(error) => return Err(with_detail(tr!(
                    ja: "FFmpegの終了を確認できませんでした。",
                    zh_hans: "无法确认 FFmpeg 是否已结束。",
                    zh_hant: "無法確認 FFmpeg 是否已結束。",
                    ko: "FFmpeg 종료를 확인할 수 없습니다.",
                    en: "Could not confirm that FFmpeg finished.",
                ), error)),
            }
        };
        let output = self.collect_output();
        if !output.is_empty() {
            self.logger.info(format!("FFmpeg encoder: {output}"));
        }
        if !status.success() {
            let code = status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| tr!(ja: "不明", zh_hans: "未知", zh_hant: "不明", ko: "알 수 없음", en: "unknown"));
            return Err(tr!(
                ja: "映像エンコードに失敗しました(終了コード {code})。\n{output}",
                zh_hans: "视频编码失败（退出代码 {code}）。\n{output}",
                zh_hant: "影像編碼失敗（結束代碼 {code}）。\n{output}",
                ko: "영상 인코딩에 실패했습니다(종료 코드 {code}).\n{output}",
                en: "Video encoding failed (exit code {code}).\n{output}",
            ));
        }
        Ok(())
    }

    fn collect_output(&mut self) -> String {
        let stdout = self.stdout.take().and_then(|h| h.join().ok()).unwrap_or_default();
        let stderr = self.stderr.take().and_then(|h| h.join().ok()).unwrap_or_default();
        (stdout + &stderr).trim().to_owned()
    }
}

impl Drop for VideoEncoderSession {
    fn drop(&mut self) {
        if !self.stopped {
            // finish されずに破棄された場合でも ffmpeg を残さない。
            self.stdin.take();
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }
    }
}

/// ffmpeg の強制終了。`VideoEncoderSession` (= プロセスのハンドル) が生きている間だけ使う
/// (ハンドルが開いている間は PID が別のプロセスに使い回されない)。
#[derive(Clone, Copy, Debug)]
pub struct ProcessKiller(u32);

impl ProcessKiller {
    pub fn kill(self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
        unsafe {
            if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, self.0) {
                let _ = TerminateProcess(process, 1);
                let _ = CloseHandle(process);
            }
        }
    }
}

/// 書き込みスレッド側でフレームを ffmpeg の標準入力へ送る。
pub fn write_frame(stdin: &mut ChildStdin, frame: &[u8]) -> Result<(), String> {
    stdin.write_all(frame).map_err(|e| {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            super::encoder_exited_message()
        } else {
            with_detail(tr!(
                ja: "映像フレームを書き込めませんでした。",
                zh_hans: "无法写入视频帧。",
                zh_hant: "無法寫入影像畫面。",
                ko: "영상 프레임을 쓸 수 없습니다.",
                en: "Could not write a video frame.",
            ), e)
        }
    })
}


fn ffmpeg_output_unreadable() -> String {
    tr!(
        ja: "FFmpegの出力を読めませんでした。",
        zh_hans: "无法读取 FFmpeg 的输出。",
        zh_hant: "無法讀取 FFmpeg 的輸出。",
        ko: "FFmpeg의 출력을 읽을 수 없습니다.",
        en: "Could not read FFmpeg's output.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::encode_plan::{EncoderAssignment, device_args};
    use crate::recording::gpu::{GpuProfile, HardwareEncoder};

    fn audio(path: &str) -> AudioPipeInput {
        AudioPipeInput { path: path.into(), sample_rate: 48000, bits_per_sample: 16, channels: 2 }
    }

    fn assignment(encoder: HardwareEncoder, name: &str, cuda: Option<u32>, integrated: bool) -> EncoderAssignment {
        EncoderAssignment { encoder, adapter_name: name.into(), integrated, cuda_ordinal: cuda }
    }

    fn plan(profile: GpuProfile, proxy: Option<EncoderAssignment>) -> EncodePlan {
        let main_assignment = assignment(
            profile.encoder,
            &profile.adapter_name,
            (profile.encoder == HardwareEncoder::NvidiaNvenc).then_some(0),
            false,
        );
        EncodePlan {
            device_args: device_args(&main_assignment, proxy.as_ref()),
            main: profile,
            main_assignment,
            proxy,
            degraded: false,
        }
    }

    fn nvidia(preset: &'static str, split: u32) -> GpuProfile {
        GpuProfile::new("RTX", HardwareEncoder::NvidiaNvenc, preset, split)
    }

    fn amd() -> GpuProfile {
        GpuProfile::new("RX 7900", HardwareEncoder::AmdAmf, "balanced", 0)
    }

    fn args_for(
        plan: &EncodePlan,
        orientation: RecordingOrientation,
        mic: Option<&AudioPipeInput>,
        separate: bool,
        proxy: Option<&ProxyOutput>,
    ) -> Vec<String> {
        let vr = audio(r"\\.\pipe\vrchat-test");
        build_recording_arguments(&RecordingRequest {
            output: "out.mov",
            plan,
            orientation,
            vrchat_audio: &vr,
            microphone_audio: mic,
            separate_microphone_track: separate,
            proxy,
        })
        .unwrap()
    }

    fn option_value<'a>(args: &'a [String], option: &str) -> Option<&'a str> {
        args.iter().position(|a| a == option).and_then(|i| args.get(i + 1)).map(String::as_str)
    }

    fn all_graphs(args: &[String]) -> String {
        args.windows(2).filter(|w| w[0] == "-filter_complex").map(|w| w[1].clone()).collect::<Vec<_>>().join(" | ")
    }

    /// `output` の直前までの、その出力に対する引数
    fn output_section<'a>(args: &'a [String], output: &str) -> &'a [String] {
        let end = args.iter().position(|a| a == output).expect("output");
        let start = args[..end]
            .iter()
            .rposition(|a| a.ends_with(".mov") || a.starts_with(r"\\.\pipe\4kvrc-proxy") || a == "-filter_complex")
            .map(|i| i + 1)
            .unwrap_or(0);
        &args[start..end]
    }

    #[test]
    fn nvenc_portrait_without_proxy_matches_v1() {
        let plan = plan(nvidia("p5", 2), None);
        let args = args_for(&plan, RecordingOrientation::Portrait, None, false, None);
        assert!(option_value(&args, "-vf").unwrap().starts_with("vflip,transpose=2,setparams="));
        for expected in ["hevc_nvenc", "+hybrid_fragmented", "-use_wallclock_as_timestamps", r"\\.\pipe\vrchat-test", "[1:a]aresample=48000:async=1:first_pts=0[vr]"] {
            assert!(args.iter().any(|a| a == expected), "Missing argument: {expected}");
        }
        assert_eq!(option_value(&args, "-fps_mode"), Some("cfr"));
        assert_eq!(option_value(&args, "-r"), Some("60"));
        assert_eq!(option_value(&args, "-qp"), Some("14"));
        assert_eq!(option_value(&args, "-split_encode_mode"), Some("2"));
        assert_eq!(option_value(&args, "-bf"), Some("0"));
        assert_eq!(args.iter().filter(|a| *a == "-use_wallclock_as_timestamps").count(), 1);
        assert!(!args.iter().any(|a| a.contains("nv12")), "NVENC must receive BGRA directly.");
        assert_eq!(args.last().map(String::as_str), Some("out.mov"));
    }

    #[test]
    fn single_encoder_nvenc_uses_auto_split() {
        let plan = plan(nvidia("p3", 0), None);
        let args = args_for(&plan, RecordingOrientation::Landscape, None, false, None);
        assert_eq!(option_value(&args, "-split_encode_mode"), Some("15"));
        assert_eq!(
            option_value(&args, "-vf"),
            Some("vflip,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt470bg:range=tv"),
            "NVENC は BGRA を BT.601 で変換するので、そのとおりに印を付ける"
        );
    }

    #[test]
    fn amf_with_mixed_microphone() {
        let plan = plan(amd(), None);
        let mic = audio("mic");
        let args = args_for(&plan, RecordingOrientation::Landscape, Some(&mic), false, None);
        assert_eq!(option_value(&args, "-c:v"), Some("hevc_amf"));
        assert_eq!(option_value(&args, "-qp_i"), Some("14"));
        assert_eq!(option_value(&args, "-preset"), Some("balanced"));
        assert!(args.iter().any(|a| a.contains(
            "[vr][mic]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95[aout]"
        )));
    }

    #[test]
    fn amf_with_separate_microphone_track() {
        let plan = plan(amd(), None);
        let mic = audio("mic");
        let args = args_for(&plan, RecordingOrientation::Landscape, Some(&mic), true, None);
        assert!(args.iter().any(|a| a == "title=VRChat"));
        assert!(args.iter().any(|a| a == "title=Microphone"));
        assert!(args.iter().any(|a| a == "[mic]"));
        assert!(!args.iter().any(|a| a.contains("amix")));
    }

    #[test]
    fn rejects_non_16bit_audio() {
        let plan = plan(nvidia("p5", 2), None);
        let mut bad = audio("vr");
        bad.bits_per_sample = 32;
        let request = RecordingRequest {
            output: "o.mov",
            plan: &plan,
            orientation: RecordingOrientation::Landscape,
            vrchat_audio: &bad,
            microphone_audio: None,
            separate_microphone_track: false,
            proxy: None,
        };
        assert!(build_recording_arguments(&request).is_err());
    }

    #[test]
    fn proxy_with_ffmpeg_aac_on_intel_igpu() {
        let proxy_assignment = assignment(HardwareEncoder::IntelQsv, "Intel(R) UHD Graphics 770", None, true);
        let plan = plan(nvidia("p5", 2), Some(proxy_assignment));
        let proxy = ProxyOutput { path: r"C:\v\Proxies\out_Proxy.mov".into(), audio: ProxyAudioOutput::FfmpegAac };
        let args = args_for(&plan, RecordingOrientation::Landscape, None, false, Some(&proxy));
        let graph = all_graphs(&args);
        assert!(graph.contains("[0:v]vflip,split=2[vm0][vp0]"), "{graph}");
        assert!(graph.contains("scale=640:360:flags=bicubic"), "{graph}");
        assert!(graph.contains("[vr]asplit=2[vr_m][vr_p]"), "{graph}");
        assert!(args.windows(2).any(|w| w == ["-init_hw_device", "qsv=qs:hw_any,child_device_type=d3d11va"]));

        let main = output_section(&args, "out.mov");
        assert!(main.windows(2).any(|w| w == ["-map", "[vm]"]));
        assert!(main.windows(2).any(|w| w == ["-map", "[vr_m]"]));
        assert!(main.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));
        assert!(main.windows(2).any(|w| w == ["-movflags", "+hybrid_fragmented"]));
        assert!(!main.iter().any(|a| a == "-vf"));

        let proxy_args = output_section(&args, &proxy.path);
        assert!(proxy_args.windows(2).any(|w| w == ["-map", "[vp]"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-map", "[vr_p]"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-c:v", "hevc_qsv"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-q:v", "30"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-preset", "veryslow"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-fps_mode", "cfr"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-r", "60"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-c:a", "aac"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-q:a", "0"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-aac_coder", "twoloop"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-movie_timescale", "48000"]));
        assert!(!proxy_args.iter().any(|a| a == "-movflags"), "AAC の編集リストを残すため断片化しない");
        assert_eq!(args.last(), Some(&proxy.path));
    }

    #[test]
    fn portrait_proxy_rotates_after_scaling() {
        let plan = plan(nvidia("p3", 0), Some(assignment(HardwareEncoder::NvidiaNvenc, "RTX", Some(0), false)));
        let proxy = ProxyOutput { path: "p.mov".into(), audio: ProxyAudioOutput::FfmpegAac };
        let args = args_for(&plan, RecordingOrientation::Portrait, None, false, Some(&proxy));
        let graph = all_graphs(&args);
        assert!(graph.contains("[vm0]null,transpose=2,setparams="), "{graph}");
        assert!(graph.contains(",transpose=2[vp]"), "{graph}");
        // NVENC の 4K は BT.601 なので、プロキシも BT.601 で変換して同じ印を付ける
        assert!(graph.contains("out_color_matrix=bt601"), "{graph}");
        assert_eq!(graph.matches("colorspace=bt470bg").count(), 2, "{graph}");
        let proxy_args = output_section(&args, "p.mov");
        assert!(proxy_args.windows(2).any(|w| w == ["-preset", "p7"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-qp", "30"]));
    }

    #[test]
    fn separate_microphone_track_is_mirrored_in_proxy() {
        let plan = plan(amd(), Some(assignment(HardwareEncoder::IntelQsv, "Intel", None, true)));
        let mic = audio("mic");
        let proxy = ProxyOutput { path: "p.mov".into(), audio: ProxyAudioOutput::FfmpegAac };
        let args = args_for(&plan, RecordingOrientation::Landscape, Some(&mic), true, Some(&proxy));
        let proxy_args = output_section(&args, "p.mov");
        assert!(proxy_args.windows(2).any(|w| w == ["-map", "[vr_p]"]));
        assert!(proxy_args.windows(2).any(|w| w == ["-map", "[mic_p]"]));
        assert!(proxy_args.iter().any(|a| a == "title=Microphone"));
        assert!(proxy_args.windows(2).any(|w| w == ["-quality", "quality"]) || proxy_args.windows(2).any(|w| w == ["-c:v", "hevc_qsv"]));
        // AMD の 4K + Intel のプロキシ: D3D11 (AMD) と QSV の機器を両方登録する
        assert!(args.iter().any(|a| a == "d3d11va=amf:,vendor_id=0x1002"));
    }

    #[test]
    fn coreaudio_mode_writes_pcm_pipes() {
        let plan = plan(nvidia("p3", 0), Some(assignment(HardwareEncoder::NvidiaNvenc, "RTX", Some(0), false)));
        let mic = audio("mic");
        let pipes = vec![r"\\.\pipe\4kvrc-proxy-a0".to_owned(), r"\\.\pipe\4kvrc-proxy-a1".to_owned()];
        let proxy = ProxyOutput { path: "p.video.tmp.mov".into(), audio: ProxyAudioOutput::Pipes(pipes.clone()) };
        let args = args_for(&plan, RecordingOrientation::Landscape, Some(&mic), true, Some(&proxy));
        let proxy_args = output_section(&args, "p.video.tmp.mov");
        assert!(proxy_args.iter().any(|a| a == "-an"));
        assert!(!proxy_args.iter().any(|a| a == "[vr_p]"));
        let first = output_section(&args, &pipes[0]);
        assert!(first.windows(2).any(|w| w == ["-map", "[vr_p]"]));
        assert!(first.windows(2).any(|w| w == ["-f", "f32le"]));
        let second = output_section(&args, &pipes[1]);
        assert!(second.windows(2).any(|w| w == ["-map", "[mic_p]"]));
        assert_eq!(args.last(), Some(&pipes[1]));
    }

    #[test]
    fn qsv_main_converts_to_nv12() {
        let plan = plan(GpuProfile::new("Intel(R) Arc(TM) A770", HardwareEncoder::IntelQsv, "veryfast", 0), None);
        let args = args_for(&plan, RecordingOrientation::Landscape, None, false, None);
        assert_eq!(
            option_value(&args, "-vf"),
            Some("vflip,scale=out_color_matrix=bt709:out_range=tv,format=nv12,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv")
        );
        assert_eq!(option_value(&args, "-q:v"), Some("14"));
        assert_eq!(option_value(&args, "-profile:v"), Some("main"));
    }
}
