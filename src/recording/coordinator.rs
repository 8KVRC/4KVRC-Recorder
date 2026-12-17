//! Spout 送信元を監視し、VRChat のストリームが 3840x2160 で現れたら録画、消えたら保存する。
//! 処理の流れと状態通知は v1 の RecordingCoordinator と同じ。

use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::constants::{self, FRAME_BYTES, FRAMES_PER_SECOND, REQUIRED_HEIGHT, REQUIRED_WIDTH};
use crate::i18n::tr;
use crate::logger::FileLogger;
use crate::recording::audio::AudioCaptureSession;
use crate::recording::cancel::{CancelToken, Cancelled};
use crate::recording::encode_plan::{self, EncodePlan, SpoutGpu};
use crate::recording::ffmpeg::{FfmpegRunner, ProcessKiller, ProxyAudioOutput, RecordingRequest, write_frame};
use crate::recording::proxy::ProxySession;
use crate::recording::pacing::FrameTimer;
use crate::recording::pipeline::FrameWritePipeline;
use crate::recording::spout::{SpoutClient, SpoutSenderInfo, select_vrchat_sender};
use crate::recording::tearing::FrameTearingDetector;
use crate::recording::{coreaudio, naming, process};
use crate::settings::SettingsStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecorderState {
    Waiting,
    Recording,
    Finalizing,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecorderStatus {
    pub state: RecorderState,
    pub message: String,
    pub output_path: Option<PathBuf>,
}

pub type StatusSink = Box<dyn Fn(RecorderStatus) + Send + 'static>;

pub struct RecordingCoordinator {
    cancel: CancelToken,
    worker: Option<JoinHandle<()>>,
}

impl RecordingCoordinator {
    pub fn start(settings: Arc<SettingsStore>, logger: Arc<FileLogger>, sink: StatusSink) -> Self {
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let worker = std::thread::Builder::new()
            .name("4KVRC Spout Receiver".into())
            .spawn(move || {
                let mut worker =
                    Worker {
                    settings,
                    logger,
                    publisher: Publisher::new(sink),
                    cancel: worker_cancel,
                    plan: None,
                    planned_at: None,
                    degraded_replans: 0,
                    proxy_blocked_until: None,
                };
                worker.run();
            })
            .expect("failed to start Spout receiver thread");
        Self { cancel, worker: Some(worker) }
    }

    /// 録画中なら保存を終えてから停止する。
    pub fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 同じ状態・同じメッセージは続けて通知しない。
struct Publisher {
    sink: StatusSink,
    last: Option<(RecorderState, String)>,
}

impl Publisher {
    fn new(sink: StatusSink) -> Self {
        Self { sink, last: None }
    }

    fn publish(&mut self, state: RecorderState, message: &str, output_path: Option<&Path>) {
        if self.last.as_ref().is_some_and(|(s, m)| *s == state && m == message) {
            return;
        }
        self.last = Some((state, message.to_owned()));
        (self.sink)(RecorderStatus {
            state,
            message: message.to_owned(),
            output_path: output_path.map(Path::to_path_buf),
        });
    }
}

enum LoopError {
    Cancelled,
    Failed(String),
}

impl From<Cancelled> for LoopError {
    fn from(_: Cancelled) -> Self {
        LoopError::Cancelled
    }
}

impl From<String> for LoopError {
    fn from(message: String) -> Self {
        LoopError::Failed(message)
    }
}

impl From<&str> for LoopError {
    fn from(message: &str) -> Self {
        LoopError::Failed(message.to_owned())
    }
}

/// Spout が受信に使っている GPU (名前と LUID)。
fn spout_gpu(spout: &SpoutClient) -> SpoutGpu {
    SpoutGpu { name: spout.current_adapter_name(), luid: spout.current_adapter_luid() }
}

struct Worker {
    settings: Arc<SettingsStore>,
    logger: Arc<FileLogger>,
    publisher: Publisher,
    cancel: CancelToken,
    /// 決めた GPU の割り当て (Spout の GPU 名ごと)
    plan: Option<(SpoutGpu, EncodePlan)>,
    planned_at: Option<Instant>,
    /// 次善の割り当てのまま決め直した回数 (決め直す間隔を少しずつ延ばす)
    degraded_replans: u32,
    /// 録画中にプロキシ込みの ffmpeg が失敗したら、しばらく 4K だけで録画する (4K 録画まで止めないため)
    proxy_blocked_until: Option<Instant>,
}

/// 1 回の録画の結果 (次の録画の決め方に使う)。
struct RecordOutcome {
    /// ffmpeg が異常終了した (エンコーダーの初期化失敗など)
    ffmpeg_failed: bool,
    had_proxy: bool,
}

/// 録画に失敗した後、同じ送信元でもう一度試すまで待つ時間 (失敗をすぐに繰り返さない)
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// プロキシ込みで失敗した後、4K だけで録画する時間
const PROXY_BLOCK: Duration = Duration::from_secs(600);
/// 次善の GPU の割り当てを、待機中に決め直す間隔 (決め直しても次善のままなら倍ずつ延ばす)
const REPLAN_INTERVAL: Duration = Duration::from_secs(60);
const REPLAN_INTERVAL_MAX: Duration = Duration::from_secs(30 * 60);

impl Worker {
    fn run(&mut self) {
        let spout_path = constants::tools_directory().join("SpoutLibrary.dll");
        while !self.cancel.is_cancelled() {
            match self.run_receiver(&spout_path) {
                Ok(()) | Err(LoopError::Cancelled) => {}
                Err(LoopError::Failed(message)) => {
                    self.logger.error(format!("Spout monitor error: {message}"), None);
                    self.publisher.publish(RecorderState::Error, &message, None);
                    let _ = self.cancel.sleep(Duration::from_secs(10));
                }
            }
        }
    }

    fn run_receiver(&mut self, spout_path: &Path) -> Result<(), LoopError> {
        let mut spout = SpoutClient::new(spout_path)?;
        spout.enable_logging(&constants::log_directory().join("spout.log"), true);
        spout.open()?;
        spout.set_pixel_buffering(true);
        spout.set_pixel_buffer_count(2);
        self.logger.info(format!(
            "Spout receiver initialized. adapter={}, pixelBuffering={}, pixelBuffers={}, thread={:?}",
            spout.current_adapter_name(),
            spout.pixel_buffering(),
            spout.pixel_buffer_count(),
            std::thread::current().id()
        ));
        // 録画を始めるときに待たないよう、GPU の割り当て (試しエンコードを含む) を先に決めておく
        if let Err(error) = self.encode_plan(&spout_gpu(&spout)) {
            self.logger.warn(format!("Encoder plan failed: {error}"));
        }
        self.monitor_senders(&spout)
    }

    fn monitor_senders(&mut self, spout: &SpoutClient) -> Result<(), LoopError> {
        let mut previous_snapshot: Option<String> = None;
        let mut no_usable_sender_since: Option<Instant> = None;
        loop {
            self.cancel.check()?;
            let vrchat_running = process::is_vrchat_running();
            let senders = spout.get_senders();
            let snapshot = senders.iter().map(ToString::to_string).collect::<Vec<_>>().join(" | ");
            if previous_snapshot.as_deref() != Some(snapshot.as_str()) {
                self.logger.info(if senders.is_empty() {
                    "Spout senders: none".to_owned()
                } else {
                    format!("Spout senders: {snapshot}")
                });
                previous_snapshot = Some(snapshot);
            }

            let sender: Option<SpoutSenderInfo> =
                if vrchat_running { select_vrchat_sender(&senders).cloned() } else { None };
            let Some(sender) = sender else {
                if vrchat_running {
                    let since = *no_usable_sender_since.get_or_insert_with(Instant::now);
                    if !senders.is_empty() && since.elapsed() >= Duration::from_secs(10) {
                        let detail = if senders.is_empty() {
                            tr!(
                                ja: "Spout送信元が見つかりません。VRChatとRecorderが同じGPUで動作していることを確認してください。",
                                zh_hans: "找不到 Spout 发送源。请确认 VRChat 和本录制软件在同一个 GPU 上运行。",
                                zh_hant: "找不到 Spout 傳送來源。請確認 VRChat 和本錄影軟體在同一個 GPU 上執行。",
                                ko: "Spout 송신원을 찾을 수 없습니다. VRChat과 이 녹화 소프트웨어가 같은 GPU에서 실행되고 있는지 확인해 주세요.",
                                en: "No Spout sender was found. Make sure VRChat and this recorder run on the same GPU.",
                            )
                        } else {
                            tr!(
                                ja: "VRChatの送信元を特定できません。ほかのSpout送信アプリを終了して、Spoutを入れ直してください。",
                                zh_hans: "无法确定 VRChat 的发送源。请关闭其他 Spout 发送程序，然后重新安装 Spout。",
                                zh_hant: "無法確定 VRChat 的傳送來源。請關閉其他 Spout 傳送程式，然後重新安裝 Spout。",
                                ko: "VRChat의 송신원을 특정할 수 없습니다. 다른 Spout 송신 앱을 종료하고 Spout를 다시 설치해 주세요.",
                                en: "Could not tell which Spout sender is VRChat. Close other Spout sender apps and reinstall Spout.",
                            )
                        };
                        self.publisher.publish(RecorderState::Error, &detail, None);
                    } else {
                        let message = tr!(
                            ja: "VRChatのSpoutを待機中",
                            zh_hans: "正在等待 VRChat 的 Spout",
                            zh_hant: "正在等待 VRChat 的 Spout",
                            ko: "VRChat의 Spout 대기 중",
                            en: "Waiting for VRChat's Spout output",
                        );
                        self.publisher.publish(RecorderState::Waiting, &message, None);
                    }
                } else {
                    no_usable_sender_since = None;
                    let message = tr!(
                        ja: "VRChatの起動を待機中",
                        zh_hans: "正在等待 VRChat 启动",
                        zh_hant: "正在等待 VRChat 啟動",
                        ko: "VRChat 실행 대기 중",
                        en: "Waiting for VRChat to start",
                    );
                    self.publisher.publish(RecorderState::Waiting, &message, None);
                }
                self.replan_if_degraded(spout);
                self.cancel.sleep(Duration::from_millis(250))?;
                continue;
            };

            no_usable_sender_since = None;
            self.logger.info(format!("Selected Spout sender: {}", sender.name));

            spout.select_sender(&sender.raw_name);
            let mut connected = false;
            for _ in 0..40 {
                if !spout.sender_exists(&sender.raw_name) {
                    break;
                }
                connected = spout.receive_texture();
                if connected {
                    let _ = spout.is_updated();
                    break;
                }
                self.cancel.sleep(Duration::from_millis(50))?;
            }
            if !connected {
                spout.release_receiver();
                self.cancel.sleep(Duration::from_millis(250))?;
                continue;
            }

            if spout.width() != REQUIRED_WIDTH || spout.height() != REQUIRED_HEIGHT {
                let (width, height) = (spout.width(), spout.height());
                let message = tr!(
                    ja: "Spout解像度が{width}x{height}です。3840x2160にしてください。",
                    zh_hans: "Spout 分辨率为 {width}x{height}。请设为 3840x2160。",
                    zh_hant: "Spout 解析度為 {width}x{height}。請設為 3840x2160。",
                    ko: "Spout 해상도가 {width}x{height}입니다. 3840x2160으로 설정해 주세요.",
                    en: "The Spout resolution is {width}x{height}. Set it to 3840x2160.",
                );
                self.logger.warn(&message);
                self.publisher.publish(RecorderState::Error, &message, None);
                while spout.sender_exists(&sender.raw_name) {
                    self.cancel.sleep(Duration::from_millis(250))?;
                }
                spout.release_receiver();
                continue;
            }

            let outcome = self.record_sender(spout, &sender)?;
            spout.release_receiver();
            if outcome.ffmpeg_failed {
                // 試しエンコードは通ったのに本番で失敗した: 割り当てを決め直し、プロキシ込みなら当面 4K だけにする
                self.plan = None;
                encode_plan::forget_probe_results();
                if outcome.had_proxy {
                    self.proxy_blocked_until = Some(Instant::now() + PROXY_BLOCK);
                    self.logger.warn("Recording with proxy failed; recording 4K only for a while.");
                }
                self.cancel.sleep(RETRY_DELAY)?;
            }
        }
    }

    /// 待機中に、次善の割り当て (試しエンコードに失敗した候補があった) を決め直す。録画の開始は待たせない。
    fn replan_if_degraded(&mut self, spout: &SpoutClient) {
        let degraded = self.plan.as_ref().is_some_and(|(_, plan)| plan.degraded);
        if !degraded {
            self.degraded_replans = 0;
            return;
        }
        let interval = REPLAN_INTERVAL.saturating_mul(1 << self.degraded_replans.min(5)).min(REPLAN_INTERVAL_MAX);
        if self.planned_at.is_none_or(|at| at.elapsed() >= interval) {
            self.plan = None;
            match self.encode_plan(&spout_gpu(spout)) {
                Ok(plan) if plan.degraded => self.degraded_replans += 1,
                Ok(_) => self.degraded_replans = 0,
                Err(error) => {
                    self.degraded_replans += 1;
                    self.logger.warn(format!("Encoder plan failed: {error}"));
                }
            }
        }
    }

    /// 録画とプロキシの GPU の割り当て。Spout の GPU が変わらない間は、決めたものを使う
    /// (次善の割り当ては待機中に `replan_if_degraded` が決め直す)。
    fn encode_plan(&mut self, spout_adapter: &SpoutGpu) -> Result<EncodePlan, String> {
        let proxy_blocked = self.proxy_blocked_until.is_some_and(|until| Instant::now() < until);
        if !proxy_blocked && self.proxy_blocked_until.take().is_some() {
            // 4K だけの期間が終わった: その間に決めた (プロキシ無しの) 割り当ては使わない
            self.plan = None;
        }
        if let Some((adapter, plan)) = &self.plan
            && adapter == spout_adapter
            && (!proxy_blocked || plan.proxy.is_none())
        {
            return Ok(plan.clone());
        }
        let ffmpeg = constants::tools_directory().join("ffmpeg.exe");
        let logger = self.logger.clone();
        let mut plan = encode_plan::plan(&ffmpeg, spout_adapter, &mut |line| logger.info(line))?;
        if proxy_blocked && plan.proxy.is_some() {
            plan = encode_plan::main_only(&ffmpeg, &plan)?;
        }
        self.planned_at = Some(Instant::now());
        self.logger.info(format!(
            "Encoder plan: {}{}, spout={} (LUID {:?}), CoreAudio AAC={}",
            plan.describe(),
            if plan.proxy_on_separate_gpu() { " (proxy on a separate GPU)" } else { "" },
            spout_adapter.name,
            spout_adapter.luid,
            coreaudio::available()
        ));
        self.plan = Some((spout_adapter.clone(), plan.clone()));
        Ok(plan)
    }

    fn record_sender(&mut self, spout: &SpoutClient, sender: &SpoutSenderInfo) -> Result<RecordOutcome, LoopError> {
        let plan = self.encode_plan(&spout_gpu(spout))?;
        let profile = plan.main.clone();
        let process_id = process::latest_vrchat_process_id().ok_or_else(|| {
            tr!(
                ja: "VRChat.exeが見つかりませんでした。",
                zh_hans: "找不到 VRChat.exe。",
                zh_hant: "找不到 VRChat.exe。",
                ko: "VRChat.exe를 찾을 수 없습니다.",
                en: "VRChat.exe was not found.",
            )
        })?;
        let ffmpeg = FfmpegRunner::new(constants::tools_directory().join("ffmpeg.exe"), self.logger.clone());

        let settings = self.settings.snapshot();
        let output_path =
            naming::create_path(chrono::Local::now().naive_local(), settings.orientation, constants::video_root())
                .map_err(|e| {
                    tr!(
                        ja: "保存先フォルダを作成できませんでした。{e}",
                        zh_hans: "无法创建保存文件夹。{e}",
                        zh_hant: "無法建立儲存資料夾。{e}",
                        ko: "저장 폴더를 만들 수 없습니다. {e}",
                        en: "Could not create the output folder. {e}",
                    )
                })?;
        let mut audio = AudioCaptureSession::create(process_id, settings.include_microphone)?;
        if self.cancel.is_cancelled() {
            let _ = audio.dispose();
            return Err(LoopError::Cancelled);
        }

        // プロキシ (作れないときも 4K 録画は続ける)
        let track_count = if settings.include_microphone && settings.separate_microphone_track { 2 } else { 1 };
        let mut proxy_error: Option<String> = None;
        let (mut proxy_session, proxy_output) = match plan.proxy.as_ref() {
            None if self.proxy_blocked_until.is_some() => {
                proxy_error = Some(tr!(
                    ja: "前回プロキシ込みの録画に失敗したため、しばらくプロキシは作りません。",
                    zh_hans: "上次连同代理文件一起录制时失败，因此暂时不创建代理文件。",
                    zh_hant: "上次連同代理檔案一起錄影時失敗，因此暫時不建立代理檔案。",
                    ko: "지난번 프록시를 포함한 녹화에 실패했기 때문에 당분간 프록시를 만들지 않습니다.",
                    en: "The last recording with a proxy failed, so proxies are paused for a while.",
                ));
                (None, None)
            }
            None => {
                proxy_error = Some(tr!(
                    ja: "プロキシを作れるGPUが見つかりませんでした。",
                    zh_hans: "找不到可以创建代理文件的 GPU。",
                    zh_hant: "找不到可以建立代理檔案的 GPU。",
                    ko: "프록시를 만들 수 있는 GPU를 찾을 수 없습니다.",
                    en: "No GPU that can make the proxy was found.",
                ));
                (None, None)
            }
            Some(_) => match naming::proxy_path(&output_path)
                .map_err(|e| {
                    tr!(
                        ja: "プロキシの保存先を作成できませんでした。{e}",
                        zh_hans: "无法创建代理文件的保存位置。{e}",
                        zh_hant: "無法建立代理檔案的儲存位置。{e}",
                        ko: "프록시 저장 위치를 만들 수 없습니다. {e}",
                        en: "Could not create the proxy folder. {e}",
                    )
                })
                .and_then(|path| ProxySession::prepare(path, track_count, coreaudio::available()))
            {
                Ok((session, output)) => (Some(session), Some(output)),
                Err(error) => {
                    self.logger.error(format!("Proxy preparation failed: {error}"), None);
                    proxy_error = Some(error);
                    (None, None)
                }
            },
        };

        let had_proxy = proxy_output.is_some();
        let stdin_slot: Arc<Mutex<Option<ChildStdin>>> = Arc::new(Mutex::new(None));
        let mut video = None;
        let mut killer: Option<ProcessKiller> = None;
        let mut video_started: Option<()> = None;
        let mut pipeline: Option<FrameWritePipeline> = None;
        let mut stats = RecordingStatistics::default();
        let mut resolution_changed = false;
        let clock = Instant::now();

        let mut recording_error = (|| -> Result<(), String> {
            let output = output_path.to_string_lossy();
            let mut session = ffmpeg.start_recording(&RecordingRequest {
                output: &output,
                plan: &plan,
                orientation: settings.orientation,
                vrchat_audio: audio.vrchat_input(),
                microphone_audio: audio.microphone_input(),
                separate_microphone_track: settings.separate_microphone_track,
                proxy: proxy_output.as_ref(),
            })?;
            *stdin_slot.lock().unwrap_or_else(|p| p.into_inner()) = session.take_stdin();
            killer = Some(session.killer());
            video = Some(session);
            video_started = Some(());
            audio.start()?;

            let writer_slot = stdin_slot.clone();
            let frames = pipeline.insert(FrameWritePipeline::new(FRAME_BYTES, 3, move |frame| {
                match writer_slot.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                    Some(stdin) => write_frame(stdin, frame),
                    None => Err(super::encoder_exited_message()),
                }
            }));

            let mut warmup = frames.try_rent()?.ok_or_else(|| {
                tr!(
                    ja: "映像フレームバッファを確保できませんでした。",
                    zh_hans: "无法分配视频帧缓冲区。",
                    zh_hant: "無法配置影像畫面緩衝區。",
                    ko: "영상 프레임 버퍼를 확보할 수 없습니다.",
                    en: "Could not allocate a video frame buffer.",
                )
            })?;
            for _ in 0..2 {
                if !unsafe { spout.receive_image_snapshot(warmup.as_mut_ptr()) } {
                    frames.give_back(warmup);
                    return Err(tr!(
                        ja: "Spoutの最初の映像フレームを取得できませんでした。",
                        zh_hans: "无法从 Spout 获取第一帧画面。",
                        zh_hant: "無法從 Spout 取得第一個畫面。",
                        ko: "Spout에서 첫 영상 프레임을 가져올 수 없습니다.",
                        en: "Could not get the first video frame from Spout.",
                    ));
                }
            }
            frames.give_back(warmup);

            self.logger.info(format!(
                "Recording started: sender={}, plan=[{}], proxyAudio={}",
                sender.name,
                plan.describe(),
                if proxy_output.as_ref().is_some_and(|p| matches!(p.audio, ProxyAudioOutput::Pipes(_))) {
                    "CoreAudio AAC"
                } else {
                    "FFmpeg AAC"
                }
            ));
            let _ = &profile;
            let message = tr!(ja: "録画中", zh_hans: "录制中", zh_hant: "錄影中", ko: "녹화 중", en: "Recording");
            self.publisher.publish(RecorderState::Recording, &message, Some(&output_path));

            let mut detector = FrameTearingDetector::new(REQUIRED_WIDTH as usize, REQUIRED_HEIGHT as usize, 8);
            let mut timer = FrameTimer::new(Duration::from_secs_f64(1.0 / FRAMES_PER_SECOND as f64));
            let mut failed_receives = 0;
            loop {
                timer.wait_next_tick();
                if self.cancel.is_cancelled() {
                    break;
                }
                let Some(mut frame) = frames.try_rent()? else {
                    stats.dropped_busy_frames += 1;
                    continue;
                };
                let receive_started = Instant::now();
                let received = unsafe { spout.receive_image_snapshot(frame.as_mut_ptr()) };
                stats.receive_seconds += receive_started.elapsed().as_secs_f64();
                if !received {
                    frames.give_back(frame);
                    failed_receives += 1;
                    if failed_receives >= 3 {
                        break;
                    }
                    continue;
                }
                failed_receives = 0;
                let _ = spout.is_updated();
                if spout.width() != REQUIRED_WIDTH || spout.height() != REQUIRED_HEIGHT {
                    frames.give_back(frame);
                    resolution_changed = true;
                    break;
                }
                if !spout.is_frame_new() {
                    frames.give_back(frame);
                    stats.skipped_old_frames += 1;
                    continue;
                }
                stats.received_frames += 1;
                if let Some(tearing) = detector.try_detect(frame.as_slice()) {
                    frames.give_back(frame);
                    stats.dropped_torn_frames += 1;
                    self.logger.warn(format!(
                        "Dropped torn Spout frame: splitRow={}, staticDifference={:.2}, movingDifference={:.2}, seamRatio={:.2}",
                        tearing.split_row, tearing.static_difference, tearing.moving_difference, tearing.seam_ratio
                    ));
                    continue;
                }
                frames.submit(frame)?;
            }
            Ok(())
        })()
        .err();
        if let Some(error) = &recording_error {
            self.logger.error(format!("Recording failed: {error}"), None);
        }

        // ---- 終了処理 (v1 と同じ順序: 映像キュー → 音声 → ffmpeg) ----
        if let Some(mut frames) = pipeline.take() {
            // ffmpeg が標準入力を読まなくなっていると書き込みが戻らないので、期限を過ぎたら ffmpeg を止める
            let completed = frames.complete_within(Duration::from_secs(60)).unwrap_or_else(|| {
                self.logger.error("Frame writer stalled; terminating FFmpeg.", None);
                if let Some(killer) = killer {
                    killer.kill();
                }
                frames.complete()
            });
            // 書き込みが途中で失敗しても、それまでに書けたフレーム数は残す
            stats.written_frames = frames.written_frames();
            match completed {
                Ok(write) => {
                    stats.written_frames = write.written_frames;
                    stats.write_seconds = write.write_seconds;
                }
                Err(error) => {
                    self.logger.error(format!("Frame writer failed: {error}"), None);
                    recording_error.get_or_insert(error);
                }
            }
        }
        self.logger.info(stats.describe(clock.elapsed()));
        let message = tr!(
            ja: "録画を保存中",
            zh_hans: "正在保存录制内容",
            zh_hant: "正在儲存錄影內容",
            ko: "녹화 저장 중",
            en: "Saving the recording",
        );
        self.publisher.publish(RecorderState::Finalizing, &message, Some(&output_path));
        if let Err(error) = audio.dispose() {
            self.logger.error(format!("Audio finalization failed: {error}"), None);
            recording_error.get_or_insert(error);
        }
        let mut ffmpeg_finished = false;
        if let Some(session) = video.take() {
            let stdin = stdin_slot.lock().unwrap_or_else(|p| p.into_inner()).take();
            match session.finish(stdin) {
                Ok(()) => ffmpeg_finished = true,
                Err(error) => {
                    self.logger.error(format!("Recording finalization failed: {error}"), None);
                    recording_error.get_or_insert(error);
                }
            }
        }

        // プロキシの仕上げ (ffmpeg が終わった後)
        if let Some(session) = proxy_session.take() {
            // ffmpeg が正常に終わっていれば、ほかの所 (音声の後片付けなど) で失敗していてもプロキシは仕上げる
            if !ffmpeg_finished || video_started.is_none() {
                session.abandon();
            } else {
                let proxy_path = session.final_path().to_path_buf();
                match session.finish(&ffmpeg, &output_path) {
                    Ok(report) => {
                        if let Some(note) = &report.note {
                            self.logger.warn(format!("Proxy audio recovery: {note}"));
                        }
                        self.logger.info(format!("Proxy saved: {} (audio: {:?})", proxy_path.display(), report.tracks));
                    }
                    Err(error) => {
                        self.logger.error(format!("Proxy finalization failed: {error}"), None);
                        proxy_error = Some(error);
                    }
                }
            }
        }

        match recording_error {
            None => {
                let message = if resolution_changed {
                    tr!(
                        ja: "解像度変更を検出したため録画を終了/保存しました。",
                        zh_hans: "检测到分辨率变化，已结束并保存录制。",
                        zh_hant: "偵測到解析度變更，已結束並儲存錄影。",
                        ko: "해상도 변경을 감지하여 녹화를 종료하고 저장했습니다.",
                        en: "The resolution changed, so the recording was stopped and saved.",
                    )
                } else {
                    tr!(
                        ja: "録画を保存しました。",
                        zh_hans: "已保存录制内容。",
                        zh_hant: "已儲存錄影內容。",
                        ko: "녹화를 저장했습니다.",
                        en: "The recording was saved.",
                    )
                };
                self.logger.info(format!("Recording saved: {}", output_path.display()));
                match proxy_error {
                    // 4K 録画は保存できたが、プロキシは作れなかった
                    Some(error) => self.publisher.publish(
                        RecorderState::Error,
                        &{
                            let path = output_path.display();
                            tr!(
                                ja: "{message}プロキシは作成できませんでした。\n{path}\n{error}",
                                zh_hans: "{message}但无法创建代理文件。\n{path}\n{error}",
                                zh_hant: "{message}但無法建立代理檔案。\n{path}\n{error}",
                                ko: "{message} 프록시는 만들 수 없었습니다.\n{path}\n{error}",
                                en: "{message} The proxy could not be made.\n{path}\n{error}",
                            )
                        },
                        Some(&output_path),
                    ),
                    None => {
                        let state = if resolution_changed { RecorderState::Error } else { RecorderState::Waiting };
                        self.publisher.publish(state, &message, Some(&output_path));
                    }
                }
            }
            Some(error) => {
                // 1 フレームも書けていない (または ffmpeg が初期化の段階で終わり、ヘッダーしか無い): 再生できないファイルを残さない
                let header_only = std::fs::metadata(&output_path).is_ok_and(|m| m.len() < 8 * 1024);
                if stats.written_frames == 0 || header_only {
                    let _ = std::fs::remove_file(&output_path);
                    let message = tr!(
                        ja: "録画を開始できませんでした。\n{error}",
                        zh_hans: "无法开始录制。\n{error}",
                        zh_hant: "無法開始錄影。\n{error}",
                        ko: "녹화를 시작할 수 없습니다.\n{error}",
                        en: "Could not start recording.\n{error}",
                    );
                    self.publisher.publish(RecorderState::Error, &message, None);
                } else {
                    let directory = output_path.parent().map(|p| p.display().to_string()).unwrap_or_default();
                    self.publisher.publish(
                        RecorderState::Error,
                        &tr!(
                            ja: "録画の保存に失敗しました。途中までの録画ファイルは保存先に保持されています。\n{directory}\n{error}",
                            zh_hans: "保存录制内容失败。已录制的部分保留在保存位置。\n{directory}\n{error}",
                            zh_hant: "儲存錄影內容失敗。已錄製的部分保留在儲存位置。\n{directory}\n{error}",
                            ko: "녹화 저장에 실패했습니다. 도중까지의 녹화 파일은 저장 위치에 남아 있습니다.\n{directory}\n{error}",
                            en: "Saving the recording failed. The part recorded so far is kept in the output folder.\n{directory}\n{error}",
                        ),
                        None,
                    );
                }
            }
        }
        // フレームを渡した後に ffmpeg が失敗したときだけ、エンコーダー (GPU の割り当て) の失敗とみなす。
        // 1 フレームも渡す前に終わった (送信元が消えた・解像度が変わった) ときの ffmpeg の失敗は、音声の入力を
        // 開けなかっただけで、エンコーダーのせいではない
        let ffmpeg_failed = video_started.is_some() && !ffmpeg_finished && stats.received_frames > 0;
        Ok(RecordOutcome { ffmpeg_failed, had_proxy })
    }
}

#[derive(Default)]
struct RecordingStatistics {
    received_frames: u64,
    written_frames: u64,
    dropped_torn_frames: u64,
    skipped_old_frames: u64,
    dropped_busy_frames: u64,
    receive_seconds: f64,
    write_seconds: f64,
}

impl RecordingStatistics {
    fn describe(&self, elapsed: Duration) -> String {
        let average_receive_ms =
            if self.received_frames == 0 { 0.0 } else { self.receive_seconds * 1000.0 / self.received_frames as f64 };
        let average_write_ms =
            if self.written_frames == 0 { 0.0 } else { self.write_seconds * 1000.0 / self.written_frames as f64 };
        let seconds = elapsed.as_secs_f64();
        let effective_fps = if seconds <= 0.0 { 0.0 } else { self.received_frames as f64 / seconds };
        format!(
            "Recording performance: elapsed={seconds:.2}s, frames={}, effectiveFps={effective_fps:.2}, droppedTornFrames={}, skippedOldFrames={}, droppedBusyFrames={}, averageSpoutRead={average_receive_ms:.2}ms, averageFfmpegWrite={average_write_ms:.2}ms",
            self.received_frames, self.dropped_torn_frames, self.skipped_old_frames, self.dropped_busy_frames
        )
    }
}
