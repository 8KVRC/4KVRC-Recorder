//! 同梱ツール (ffmpeg.exe / SpoutLibrary.dll) や GPU・音声デバイスを使う結合テスト。
//! GPU や音声デバイスが必要なものは `cargo test -- --ignored` で実行する。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::recording::audio::AudioCaptureSession;
use crate::recording::ffmpeg::{FfmpegRunner, RecordingRequest, write_frame};
use crate::recording::pacing::FrameTimer;
use crate::recording::pipeline::FrameBuffer;
use crate::recording::proxy::{ProxySession, TrackAudio, test_hooks as proxy_hooks};
use crate::recording::{coreaudio, encode_plan, mov, naming};
use crate::recording::spout::SpoutClient;
use crate::settings::RecordingOrientation;

fn tool(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools").join(name)
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("4kvrc-{label}-{}", crate::win::unique_token()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn probe(path: &std::path::Path) -> String {
    let output = Command::new(tool("ffmpeg.exe")).args(["-hide_banner", "-i"]).arg(path).output().unwrap();
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn parse_duration(details: &str) -> Option<f64> {
    let start = details.find("Duration: ")? + "Duration: ".len();
    let text = details[start..].split(',').next()?.trim();
    let mut parts = text.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

/// 読み込み時刻のタイムスタンプ + CFR で、入力の間隔どおりの長さの 60fps 動画になること。
#[test]
fn ffmpeg_wall_clock_cfr_pacing() {
    if !tool("ffmpeg.exe").is_file() {
        eprintln!("skip: tools/ffmpeg.exe がありません");
        return;
    }
    let root = temp_dir("pacing-test");
    let output = root.join("paced.mkv");
    let mut child = Command::new(tool("ffmpeg.exe"))
        .args([
            "-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pixel_format", "bgra", "-video_size",
            "16x16", "-framerate", "60", "-use_wallclock_as_timestamps", "1", "-i", "pipe:0", "-fps_mode", "cfr",
            "-r", "60", "-c:v", "ffv1",
        ])
        .arg(&output)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let frame = vec![0u8; 16 * 16 * 4];
    for _ in 0..30 {
        write_frame(&mut stdin, &frame).unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stdin);
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));

    let details = probe(&output);
    assert!(details.contains(" 60 fps,"), "CFR output is not reported as 60 fps.\n{details}");
    let duration = parse_duration(&details).expect("Could not read pacing output duration.");
    assert!((1.2..=2.2).contains(&duration), "Expected approximately 1.5 seconds, got {duration:.2} seconds.");
    let _ = std::fs::remove_dir_all(&root);
}

/// 4K 録画 + プロキシを 1 つの ffmpeg で同時に作り、マイクを別トラックで保存できること。
/// プロキシは映像のフレーム数が 4K と同じで、音声の長さ (編集リスト) が 4K の PCM のサンプル数とぴったり同じであること。
fn hardware_pipeline_with_proxy(use_coreaudio: bool, frames_to_write: usize) -> PipelineReport {
    let ffmpeg_path = tool("ffmpeg.exe");
    let mut plan = encode_plan::plan(&ffmpeg_path, &encode_plan::SpoutGpu::default(), &mut |line| eprintln!("{line}")).unwrap();
    // 測定用: プロキシ無し (v1 と同じ) と比べる
    let without_proxy = std::env::var_os("VRC4K_TEST_NO_PROXY").is_some();
    if without_proxy {
        plan.proxy = None;
    }
    eprintln!("plan: {}", plan.describe());
    let root = temp_dir("video-pipeline-test");
    let logger = crate::logger::FileLogger::new(&root);
    let ffmpeg = FfmpegRunner::new(ffmpeg_path, logger);
    let output = root.join("video.mov");
    let proxy_path = naming::proxy_path(&output).unwrap();
    let (proxy, proxy_output) = ProxySession::prepare(proxy_path.clone(), 2, use_coreaudio).unwrap();

    let mut frame = FrameBuffer::new(crate::constants::FRAME_BYTES);
    let mut audio = AudioCaptureSession::create(std::process::id(), true).unwrap();
    let output_text = output.to_string_lossy();
    let mut encoder = ffmpeg
        .start_recording(&RecordingRequest {
            output: &output_text,
            plan: &plan,
            orientation: RecordingOrientation::Landscape,
            vrchat_audio: audio.vrchat_input(),
            microphone_audio: audio.microphone_input(),
            separate_microphone_track: true,
            proxy: (!without_proxy).then_some(&proxy_output),
        })
        .unwrap();
    let mut stdin = encoder.take_stdin().unwrap();
    audio.start().unwrap();
    let mut timer = FrameTimer::new(Duration::from_secs_f64(1.0 / 60.0));
    let mut late_writes = 0;
    let mut write_total = Duration::ZERO;
    for index in 0..frames_to_write {
        timer.wait_next_tick();
        frame.as_mut_slice()[..4096].fill(index as u8);
        let started = Instant::now();
        write_frame(&mut stdin, frame.as_slice()).unwrap();
        let elapsed = started.elapsed();
        write_total += elapsed;
        if elapsed > Duration::from_micros(16_667) {
            late_writes += 1;
        }
    }
    // 終了処理は本番と同じ順序 (音声 → ffmpeg → プロキシの仕上げ)
    let dispose_started = Instant::now();
    audio.dispose().unwrap();
    let dispose_elapsed = dispose_started.elapsed();
    assert!(dispose_elapsed < Duration::from_secs(3), "audio dispose took {dispose_elapsed:?}");
    encoder.finish(Some(stdin)).unwrap();
    let finish_started = Instant::now();
    if without_proxy {
        proxy.abandon();
        let report = PipelineReport {
            late_writes,
            average_write_ms: write_total.as_secs_f64() * 1000.0 / frames_to_write as f64,
            proxy_finish: Duration::ZERO,
            frames: video_frames(&output),
            audio: Vec::new(),
        };
        let _ = std::fs::remove_dir_all(&root);
        return report;
    }
    let proxy_report = proxy.finish(&ffmpeg, &output).unwrap();
    let proxy_finish = finish_started.elapsed();
    if let Some(note) = &proxy_report.note {
        eprintln!("proxy note: {note}");
    }

    let main_details = probe(&output);
    let proxy_details = probe(&proxy_path);
    assert_eq!(main_details.matches("Audio: pcm_s16le").count(), 2, "{main_details}");
    assert_eq!(proxy_details.matches("Audio: aac").count(), 2, "{proxy_details}");
    assert!(proxy_details.contains("640x360"), "{proxy_details}");
    assert!(proxy_details.contains("hevc"), "{proxy_details}");
    // 4K とプロキシは同じ色の行列・同じ色の情報 (編集ソフトでプロキシを切り替えても色が変わらない)
    let color = |details: &str| {
        let at = details.find("yuv420p(").expect("pixel format");
        details[at..].split(')').next().unwrap().to_owned()
    };
    assert_eq!(color(&main_details), color(&proxy_details), "main={main_details}\nproxy={proxy_details}");
    assert!(color(&main_details).contains("/bt709/bt709"), "{main_details}");

    let main_frames = video_frames(&output);
    let proxy_frames = video_frames(&proxy_path);
    assert_eq!(main_frames, proxy_frames, "proxy frame count differs");

    let main_samples = mov::audio_sample_counts(&output).unwrap();
    let proxy_edits = mov::audio_edit_durations(&proxy_path).unwrap();
    assert_eq!(main_samples.len(), 2);
    for (samples, (edit, timescale)) in main_samples.iter().zip(&proxy_edits) {
        assert_eq!(*timescale, 48_000, "proxy movie timescale");
        assert_eq!(*edit, *samples, "proxy audio length must equal the 4K PCM samples (main={main_samples:?}, proxy={proxy_edits:?})");
    }
    // トラックの長さ (tkhd) とムービーの長さ (mvhd) も、末尾の埋め草を含まない
    let (movie, tracks) = mov::durations(&proxy_path).unwrap();
    let audio_tracks: Vec<u64> = tracks.iter().filter(|t| t.0).map(|t| t.1).collect();
    assert_eq!(audio_tracks, main_samples, "proxy audio tkhd");
    let video_track = tracks.iter().find(|t| !t.0).map(|t| t.1).unwrap();
    assert_eq!(video_track, main_frames * 800, "proxy video tkhd (60fps at 48 kHz timescale)");
    assert_eq!(movie, video_track.max(*main_samples.iter().max().unwrap()), "proxy mvhd");
    let _ = std::fs::remove_dir_all(&root);
    PipelineReport {
        late_writes,
        average_write_ms: write_total.as_secs_f64() * 1000.0 / frames_to_write as f64,
        proxy_finish,
        frames: main_frames,
        audio: proxy_report.tracks,
    }
}

#[derive(Debug)]
#[allow(dead_code)]
struct PipelineReport {
    late_writes: usize,
    average_write_ms: f64,
    proxy_finish: Duration,
    frames: u64,
    /// プロキシの音声トラックごとの作り方
    audio: Vec<TrackAudio>,
}

/// テスト中だけ CoreAudio AAC の失敗を起こす (終わったら元に戻す)。
struct FaultInjection;

impl FaultInjection {
    fn new(fail_after: Option<(usize, u64)>, recovery_fails: bool) -> Self {
        *proxy_hooks::FAIL_AFTER.lock().unwrap() = fail_after;
        proxy_hooks::RECOVERY_FAILS.store(recovery_fails, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for FaultInjection {
    fn drop(&mut self) {
        *proxy_hooks::FAIL_AFTER.lock().unwrap() = None;
        proxy_hooks::RECOVERY_FAILS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn video_frames(path: &std::path::Path) -> u64 {
    let output = Command::new(tool("ffmpeg.exe"))
        .args(["-hide_banner", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-c", "copy", "-f", "null", "-"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    let at = text.rfind("frame=").expect("frame count");
    text[at + 6..].split_whitespace().next().unwrap().parse().unwrap()
}

#[test]
#[ignore = "GPU と音声デバイスが必要"]
fn hardware_pipeline_with_ffmpeg_aac_proxy() {
    let report = hardware_pipeline_with_proxy(false, 90);
    eprintln!("{report:?}");
    assert_eq!(report.audio, vec![TrackAudio::FfmpegAacLive; 2]);
}

#[test]
#[ignore = "GPU・音声デバイスと CoreAudio AAC が必要"]
fn hardware_pipeline_with_coreaudio_proxy() {
    if !coreaudio::available() {
        eprintln!("skip: CoreAudio AAC がありません");
        return;
    }
    let report = hardware_pipeline_with_proxy(true, 90);
    eprintln!("{report:?}");
    assert_eq!(report.audio, vec![TrackAudio::CoreAudioLive; 2]);
}

/// 録画中にマイクのトラックの CoreAudio AAC が失敗しても、録画後に 4K 録画の PCM から CoreAudio AAC で
/// 作り直し、長さも 4K 録画とぴったり同じになること (VRChat のトラックは録画中のものをそのまま使う)。
#[test]
#[ignore = "GPU・音声デバイスと CoreAudio AAC が必要"]
fn hardware_pipeline_with_coreaudio_proxy_recovers() {
    if !coreaudio::available() {
        eprintln!("skip: CoreAudio AAC がありません");
        return;
    }
    let _fault = FaultInjection::new(Some((1, 50)), false);
    let report = hardware_pipeline_with_proxy(true, 90);
    eprintln!("{report:?}");
    assert_eq!(report.audio, vec![TrackAudio::CoreAudioLive, TrackAudio::CoreAudioRecovered]);
}

/// 作り直しもできないときは、4K 録画の PCM から FFmpeg の AAC で作ること (長さは同じ)。
#[test]
#[ignore = "GPU・音声デバイスと CoreAudio AAC が必要"]
fn hardware_pipeline_with_coreaudio_proxy_falls_back_to_ffmpeg_aac() {
    if !coreaudio::available() {
        eprintln!("skip: CoreAudio AAC がありません");
        return;
    }
    let _fault = FaultInjection::new(Some((0, 30)), true);
    let report = hardware_pipeline_with_proxy(true, 90);
    eprintln!("{report:?}");
    assert_eq!(report.audio, vec![TrackAudio::FfmpegAacFallback; 2]);
}

/// 実時間 (60fps) で 10 秒書き続けて、書き込みが間に合うかを見る。
/// `VRC4K_TEST_AFFINITY` (16 進のマスク) を付けると、このテストのプロセスと ffmpeg をその CPU に限る。
#[test]
#[ignore = "GPU と音声デバイスが必要。CPU 配置の測定用"]
fn realtime_throughput() {
    if let Ok(mask) = std::env::var("VRC4K_TEST_AFFINITY") {
        let mask = usize::from_str_radix(mask.trim_start_matches("0x"), 16).unwrap();
        unsafe {
            windows::Win32::System::Threading::SetProcessAffinityMask(
                windows::Win32::System::Threading::GetCurrentProcess(),
                mask,
            )
            .unwrap();
        }
        eprintln!("affinity=0x{mask:X}");
    }
    let report = hardware_pipeline_with_proxy(coreaudio::available(), 600);
    eprintln!("REPORT {report:?}");
}

/// SpoutLibrary.dll の仮想関数呼び出しが正しく動くこと。
#[test]
#[ignore = "OpenGL が使える GPU 環境が必要"]
fn spout_native_interop() {
    let mut spout = SpoutClient::new(&tool("SpoutLibrary.dll")).unwrap();
    spout.open().unwrap();
    spout.set_pixel_buffering(true);
    spout.set_pixel_buffer_count(2);
    assert!(spout.pixel_buffering(), "Spout pixel buffering was not enabled.");
    assert_eq!(spout.pixel_buffer_count(), 2, "Spout pixel buffer count was not applied.");
    for sender in spout.get_senders() {
        eprintln!("SPOUT sender={sender}");
    }
    let _ = spout.receive_texture();
    eprintln!("SPOUT adapter={} luid={:?}", spout.current_adapter_name(), spout.current_adapter_luid());
    let luid = spout.current_adapter_luid().expect("Spout の D3D11 デバイスの LUID");
    assert!(crate::recording::gpu::adapters().iter().any(|a| a.luid == luid), "LUID が DXGI の GPU と一致する");
}

const SENDER_NAME: &str = "4KVRC Automated Test Sender";
const SENDER_ENV: &str = "VRC4K_SPOUT_TEST_SENDER";

/// 別プロセスの送信元から 4K 画像を受け取り、上下で別フレームが混ざらないこと。
#[test]
#[ignore = "OpenGL が使える GPU 環境が必要"]
fn spout_sender_to_receiver() {
    let stop_file = std::env::temp_dir().join(format!("4kvrc-spout-stop-{}", crate::win::unique_token()));
    let mut sender = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "recording::integration_tests::spout_test_sender_process", "--nocapture"])
        .env(SENDER_ENV, &stop_file)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let result = std::panic::catch_unwind(|| {
        let mut receiver = SpoutClient::new(&tool("SpoutLibrary.dll")).unwrap();
        receiver.open().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let sender_info = loop {
            if let Some(info) = receiver.get_senders().into_iter().find(|s| s.name == SENDER_NAME) {
                break info;
            }
            assert!(Instant::now() < deadline, "Test sender is not visible to the receiver.");
            std::thread::sleep(Duration::from_millis(50));
        };
        receiver.select_sender(&sender_info.raw_name);
        let mut connected = false;
        for _ in 0..100 {
            connected = receiver.receive_texture();
            if connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(connected, "Test receiver did not connect. size={}x{}", receiver.width(), receiver.height());
        let _ = receiver.is_updated();
        assert_eq!((receiver.width(), receiver.height()), (3840, 2160));

        let mut frame = FrameBuffer::new(crate::constants::FRAME_BYTES);
        std::thread::sleep(Duration::from_millis(500));
        for index in 0..600 {
            assert!(unsafe { receiver.receive_image_snapshot(frame.as_mut_ptr()) }, "receive failed on {index}");
            let _ = receiver.is_updated();
            let _ = receiver.is_frame_new();
            let pixels = frame.as_slice();
            let expected = pixels[0];
            for offset in (4096..pixels.len()).step_by(4096) {
                assert_eq!(pixels[offset], expected, "Torn Spout image {index} at byte {offset}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    let _ = std::fs::write(&stop_file, b"stop");
    let deadline = Instant::now() + Duration::from_secs(5);
    while sender.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = sender.kill();
    let _ = std::fs::remove_file(&stop_file);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// `spout_sender_to_receiver` から別プロセスとして起動される送信側。
#[test]
#[ignore = "spout_sender_to_receiver から起動される補助プロセス"]
fn spout_test_sender_process() {
    let Some(stop_file) = std::env::var_os(SENDER_ENV).map(PathBuf::from) else {
        return;
    };
    let mut sender = SpoutClient::new(&tool("SpoutLibrary.dll")).unwrap();
    sender.open().unwrap();
    sender.set_sender_name(SENDER_NAME);
    sender.set_sender_format(28); // DXGI_FORMAT_R8G8B8A8_UNORM (VRChat と同じ)
    let mut pixels = vec![0u8; 3840 * 2160 * 4];
    let mut value = 1u8;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !stop_file.exists() && Instant::now() < deadline {
        pixels.fill(value);
        value = value.wrapping_add(1);
        assert!(sender.send_image(&pixels, 3840, 2160), "Test sender could not send an image.");
        std::thread::sleep(Duration::from_millis(10));
    }
    sender.release_sender();
}
