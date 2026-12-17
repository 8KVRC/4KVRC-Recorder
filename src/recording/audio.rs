//! WASAPI で VRChat.exe の音声 (プロセスループバック) と既定のマイクを取り込み、
//! 名前付きパイプ経由で ffmpeg へ 48kHz/16-bit/2ch の PCM を渡す。

use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eConsole,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_OUTBOUND, WriteFile,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, INFINITE, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, PCWSTR, implement, w};

use crate::i18n::{tr, with_detail};
use crate::recording::ffmpeg::AudioPipeInput;
use crate::win::wide;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const BITS_PER_SAMPLE: u16 = 16;
const BLOCK_ALIGN: u16 = CHANNELS * BITS_PER_SAMPLE / 8;
/// 100ms (NAudio の WithBufferLength(100) と同じ)。単位は 100ns。
const BUFFER_DURATION_HNS: i64 = 1_000_000;
const QUEUE_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug)]
enum AudioSource {
    /// 指定プロセス (とその子プロセス) が再生している音声
    ProcessLoopback(u32),
    /// 既定の録音デバイス
    DefaultMicrophone,
}

pub struct AudioCaptureSession {
    vrchat: AudioTrack,
    microphone: Option<AudioTrack>,
    started: bool,
}

impl AudioCaptureSession {
    pub fn create(process_id: u32, include_microphone: bool) -> Result<Self, String> {
        let vrchat = AudioTrack::create(AudioSource::ProcessLoopback(process_id), "vrchat")?;
        let microphone = if include_microphone {
            match AudioTrack::create(AudioSource::DefaultMicrophone, "microphone") {
                Ok(track) => Some(track),
                Err(error) => {
                    let _ = vrchat.dispose();
                    return Err(error);
                }
            }
        } else {
            None
        };
        Ok(Self { vrchat, microphone, started: false })
    }

    pub fn vrchat_input(&self) -> &AudioPipeInput {
        &self.vrchat.input
    }

    pub fn microphone_input(&self) -> Option<&AudioPipeInput> {
        self.microphone.as_ref().map(|track| &track.input)
    }

    pub fn start(&mut self) -> Result<(), String> {
        if self.started {
            return Err(tr!(
                ja: "音声キャプチャは既に開始されています。",
                zh_hans: "音频捕获已经开始。",
                zh_hant: "音訊擷取已經開始。",
                ko: "오디오 캡처가 이미 시작되었습니다.",
                en: "Audio capture has already started.",
            ));
        }
        self.started = true;
        self.vrchat.start();
        if let Some(microphone) = &self.microphone {
            microphone.start();
        }
        Ok(())
    }

    /// 取り込みを止め、パイプに残ったデータを ffmpeg へ送り切ってから閉じる。
    pub fn dispose(self) -> Result<(), String> {
        let microphone = self.microphone.map(AudioTrack::dispose).unwrap_or(Ok(()));
        let vrchat = self.vrchat.dispose();
        microphone.and(vrchat)
    }
}

struct AudioTrack {
    input: AudioPipeInput,
    pipe_name: Vec<u16>,
    start: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    wake: SendableHandle,
    capture: Option<JoinHandle<()>>,
    capture_done: Receiver<Result<(), String>>,
    writer: Option<JoinHandle<()>>,
    writer_done: Receiver<Result<(), String>>,
}

impl AudioTrack {
    fn create(source: AudioSource, label: &str) -> Result<Self, String> {
        let pipe_name = format!(r"\\.\pipe\4kvrc-{label}-{}-{}", std::process::id(), crate::win::unique_token());
        let input = AudioPipeInput {
            path: pipe_name.clone(),
            sample_rate: SAMPLE_RATE,
            bits_per_sample: BITS_PER_SAMPLE,
            channels: CHANNELS,
        };
        let pipe_name = wide(&pipe_name);
        let pipe = create_pipe(&pipe_name)?;

        let start = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let wake = SendableHandle(unsafe { CreateEventW(None, false, false, None) }.map_err(|e| e.to_string())?);
        let (data_tx, data_rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE_CAPACITY);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let (capture_done_tx, capture_done) = mpsc::channel();

        let capture = {
            let start = start.clone();
            let stop = stop.clone();
            let wake = wake.clone_handle();
            std::thread::Builder::new()
                .name(format!("4KVRC Audio Capture ({label})"))
                .spawn(move || {
                    let result = capture_thread(source, &start, &stop, wake, data_tx, ready_tx);
                    let _ = capture_done_tx.send(result);
                })
                .map_err(|e| e.to_string())?
        };

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = capture.join();
                close_handle(pipe.0);
                close_handle(wake.0);
                return Err(error);
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                unsafe {
                    let _ = SetEvent(wake.0);
                }
                close_handle(pipe.0);
                return Err(tr!(
                    ja: "音声デバイスの初期化がタイムアウトしました。",
                    zh_hans: "音频设备初始化超时。",
                    zh_hant: "音訊裝置初始化逾時。",
                    ko: "오디오 장치 초기화 시간이 초과되었습니다.",
                    en: "Initializing the audio device timed out.",
                ));
            }
        }

        let (writer_done_tx, writer_done) = mpsc::channel();
        let writer = std::thread::Builder::new()
            .name(format!("4KVRC Audio Pipe ({label})"))
            .spawn(move || {
                let result = pipe_writer_thread(pipe, data_rx);
                let _ = writer_done_tx.send(result);
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            input,
            pipe_name,
            start,
            stop,
            wake,
            capture: Some(capture),
            capture_done,
            writer: Some(writer),
            writer_done,
        })
    }

    fn start(&self) {
        self.start.store(true, Ordering::SeqCst);
        unsafe {
            let _ = SetEvent(self.wake.0);
        }
    }

    fn dispose(mut self) -> Result<(), String> {
        let mut error: Option<String> = None;

        // 1. 取り込みを止める (最大 5 秒)。
        self.stop.store(true, Ordering::SeqCst);
        unsafe {
            let _ = SetEvent(self.wake.0);
        }
        match self.capture_done.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                if let Some(capture) = self.capture.take() {
                    let _ = capture.join();
                }
            }
            Ok(Err(message)) => {
                error = Some(message);
                if let Some(capture) = self.capture.take() {
                    let _ = capture.join();
                }
            }
            Err(_) => error = Some(tr!(
                ja: "音声キャプチャの停止がタイムアウトしました。",
                zh_hans: "停止音频捕获超时。",
                zh_hant: "停止音訊擷取逾時。",
                ko: "오디오 캡처 중지 시간이 초과되었습니다.",
                en: "Stopping audio capture timed out.",
            )),
        }

        // 2. ffmpeg が接続していないまま待っている場合は、こちらから接続して待機を解く。
        //    (録画を始めた後でも、ffmpeg が音声を開く前に終わっていると接続されないままになる。
        //     ffmpeg が接続済みならパイプは使用中なので、この接続は失敗して何も起きない)
        unblock_pipe_connect(&self.pipe_name);

        // 3. 残りのデータを書き終えるまで待つ (最大 10 秒)。
        match self.writer_done.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => {
                if let Err(message) = result {
                    error.get_or_insert(message);
                }
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(writer) = &self.writer {
                    unsafe {
                        let _ = CancelSynchronousIo(HANDLE(writer.as_raw_handle()));
                    }
                }
                unblock_pipe_connect(&self.pipe_name);
                if self.writer_done.recv_timeout(Duration::from_secs(2)).is_err() {
                    error.get_or_insert(tr!(
                        ja: "音声パイプの書き込みがタイムアウトしました。",
                        zh_hans: "写入音频管道超时。",
                        zh_hant: "寫入音訊管道逾時。",
                        ko: "오디오 파이프 쓰기 시간이 초과되었습니다.",
                        en: "Writing to the audio pipe timed out.",
                    ));
                }
            }
        }
        if let Some(writer) = self.writer.take()
            && writer.is_finished()
        {
            let _ = writer.join();
        }
        if self.capture.as_ref().is_some_and(|c| c.is_finished())
            && let Some(capture) = self.capture.take()
        {
            let _ = capture.join();
        }
        if self.capture.is_none() {
            close_handle(self.wake.0);
        }

        match error {
            Some(message) => Err(with_detail(tr!(
                ja: "音声ストリームの終了に失敗しました。",
                zh_hans: "结束音频流失败。",
                zh_hant: "結束音訊串流失敗。",
                ko: "오디오 스트림 종료에 실패했습니다.",
                en: "Could not finish the audio stream.",
            ), message)),
            None => Ok(()),
        }
    }
}

/// スレッド間で受け渡すための HANDLE ラッパー。
struct SendableHandle(HANDLE);
unsafe impl Send for SendableHandle {}

impl SendableHandle {
    fn clone_handle(&self) -> SendableHandle {
        SendableHandle(self.0)
    }
}

fn close_handle(handle: HANDLE) {
    if !handle.is_invalid() {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

fn create_pipe(name: &[u16]) -> Result<SendableHandle, String> {
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_OUTBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64 * 1024,
            0,
            0,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
        return Err(with_detail(tr!(
            ja: "音声パイプを作成できませんでした。",
            zh_hans: "无法创建音频管道。",
            zh_hant: "無法建立音訊管道。",
            ko: "오디오 파이프를 만들 수 없습니다.",
            en: "Could not create the audio pipe.",
        ), windows::core::Error::from_thread()));
    }
    Ok(SendableHandle(handle))
}

/// ConnectNamedPipe で待っている書き込みスレッドを解放するため、自分でクライアントとして接続する。
fn unblock_pipe_connect(name: &[u16]) {
    unsafe {
        if let Ok(handle) = CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        ) {
            let _ = CloseHandle(handle);
        }
    }
}

fn pipe_writer_thread(pipe: SendableHandle, data: Receiver<Vec<u8>>) -> Result<(), String> {
    let pipe = pipe.0;
    let result = (|| {
        unsafe {
            // ERROR_PIPE_CONNECTED: 呼び出し前に接続済み。
            // ERROR_NO_DATA: 接続後すでに切断された (待機解除のための自己接続など)。
            //   送るデータがあれば、この後の WriteFile が失敗として報告する。
            if let Err(error) = ConnectNamedPipe(pipe, None)
                && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
                && error.code() != ERROR_NO_DATA.to_hresult()
            {
                return Err(with_detail(tr!(
                    ja: "音声パイプへの接続を待てませんでした。",
                    zh_hans: "等待音频管道连接失败。",
                    zh_hant: "等待音訊管道連線失敗。",
                    ko: "오디오 파이프 연결을 기다릴 수 없습니다.",
                    en: "Could not wait for the audio pipe to connect.",
                ), error));
            }
        }
        for chunk in data {
            let mut offset = 0;
            while offset < chunk.len() {
                let mut written = 0u32;
                unsafe { WriteFile(pipe, Some(&chunk[offset..]), Some(&mut written), None) }
                    .map_err(write_failed)?;
                if written == 0 {
                    return Err(write_failed(""));
                }
                offset += written as usize;
            }
        }
        // FlushFileBuffers で ffmpeg の読み取り完了を待ってはいけない。終了処理中の ffmpeg は
        // 映像入力 (標準入力) が閉じるまで音声入力の読み取りを止めることがあり、お互いを待って止まる。
        // DisconnectNamedPipe せずにハンドルを閉じれば、バッファに残ったデータは ffmpeg が読み切れる。
        Ok(())
    })();
    close_handle(pipe);
    result
}

fn capture_thread(
    source: AudioSource,
    start: &AtomicBool,
    stop: &AtomicBool,
    wake: SendableHandle,
    data: SyncSender<Vec<u8>>,
    ready: mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let result = (|| {
        let prepared = prepare_client(source);
        let (client, capture, event) = match prepared {
            Ok(value) => {
                let _ = ready.send(Ok(()));
                value
            }
            Err(error) => {
                let _ = ready.send(Err(error.clone()));
                return Ok(());
            }
        };
        let result = run_capture(&client, &capture, event, start, stop, wake.0, &data);
        close_handle(event);
        result
    })();
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
    result
}

fn capture_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * BLOCK_ALIGN as u32,
        nBlockAlign: BLOCK_ALIGN,
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    }
}

fn prepare_client(source: AudioSource) -> Result<(IAudioClient, IAudioCaptureClient, HANDLE), String> {
    let format = capture_format();
    let (client, flags) = match source {
        AudioSource::ProcessLoopback(process_id) => (
            activate_process_loopback(process_id)?,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        ),
        AudioSource::DefaultMicrophone => (
            activate_default_microphone()?,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        ),
    };
    unsafe {
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_DURATION_HNS, 0, &format, None)
            .map_err(device_init_failed)?;
        let event = CreateEventW(None, false, false, None).map_err(|e| e.to_string())?;
        if let Err(error) = client.SetEventHandle(event) {
            close_handle(event);
            return Err(device_init_failed(error));
        }
        let capture: IAudioCaptureClient = match client.GetService() {
            Ok(capture) => capture,
            Err(error) => {
                close_handle(event);
                return Err(device_init_failed(error));
            }
        };
        Ok((client, capture, event))
    }
}

fn activate_default_microphone() -> Result<IAudioClient, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| with_detail(tr!(
                ja: "音声デバイスを列挙できませんでした。",
                zh_hans: "无法列出音频设备。",
                zh_hant: "無法列出音訊裝置。",
                ko: "오디오 장치 목록을 가져올 수 없습니다.",
                en: "Could not list the audio devices.",
            ), e))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .map_err(|e| with_detail(tr!(
                ja: "既定のマイクが見つかりませんでした。",
                zh_hans: "找不到默认麦克风。",
                zh_hant: "找不到預設麥克風。",
                ko: "기본 마이크를 찾을 수 없습니다.",
                en: "The default microphone was not found.",
            ), e))?;
        device.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| with_detail(tr!(
            ja: "マイクを開けませんでした。",
            zh_hans: "无法打开麦克风。",
            zh_hant: "無法開啟麥克風。",
            ko: "마이크를 열 수 없습니다.",
            en: "Could not open the microphone.",
        ), e))
    }
}

/// 完了通知用のイベント。ハンドラー (COM オブジェクト) と待機側の両方が手放したときに閉じる。
/// タイムアウト後に遅れて完了通知が来ても、閉じた (別用途に再利用された) ハンドルを触らないようにする。
struct OwnedEvent(HANDLE);
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        close_handle(self.0);
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    completed: Arc<OwnedEvent>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _operation: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        unsafe { SetEvent(self.completed.0) }
    }
}

fn activate_process_loopback(process_id: u32) -> Result<IAudioClient, String> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: process_id,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // PROPVARIANT の Drop は PropVariantClear を呼び、VT_BLOB のポインタを CoTaskMemFree で解放しようとする。
    // ここの blob はスタック上の params を指しているので、絶対に Drop させない。
    let variant = std::mem::ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: &params as *const _ as *mut u8,
                    },
                },
            }),
        },
    });

    unsafe {
        let completed = Arc::new(OwnedEvent(CreateEventW(None, true, false, None).map_err(|e| e.to_string())?));
        let handler: IActivateAudioInterfaceCompletionHandler =
            ActivationHandler { completed: completed.clone() }.into();
        let result = (|| {
            let operation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*variant as *const PROPVARIANT),
                &handler,
            )
            .map_err(vrchat_audio_failed)?;
            if WaitForSingleObject(completed.0, 10_000) != WAIT_OBJECT_0 {
                return Err(tr!(
                    ja: "VRChatの音声取得の開始がタイムアウトしました。",
                    zh_hans: "开始获取 VRChat 音频超时。",
                    zh_hant: "開始取得 VRChat 音訊逾時。",
                    ko: "VRChat 오디오 가져오기 시작 시간이 초과되었습니다.",
                    en: "Starting to capture VRChat's audio timed out.",
                ));
            }
            let mut activate_result = windows_core::HRESULT(0);
            let mut interface = None;
            operation
                .GetActivateResult(&mut activate_result, &mut interface)
                .map_err(vrchat_audio_failed)?;
            activate_result.ok().map_err(vrchat_audio_failed)?;
            interface
                .ok_or_else(|| vrchat_audio_failed(""))?
                .cast::<IAudioClient>()
                .map_err(vrchat_audio_failed)
        })();
        drop(handler);
        drop(completed);
        result
    }
}

fn run_capture(
    client: &IAudioClient,
    capture: &IAudioCaptureClient,
    event: HANDLE,
    start: &AtomicBool,
    stop: &AtomicBool,
    wake: HANDLE,
    data: &SyncSender<Vec<u8>>,
) -> Result<(), String> {
    // 開始指示 (または停止指示) を待つ。
    while !start.load(Ordering::SeqCst) {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        unsafe { WaitForSingleObject(wake, INFINITE) };
    }
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }

    let mut task_index = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_index) }.ok();
    let result = (|| {
        unsafe { client.Start() }.map_err(|e| with_detail(tr!(
            ja: "音声の取り込みを開始できませんでした。",
            zh_hans: "无法开始捕获音频。",
            zh_hant: "無法開始擷取音訊。",
            ko: "오디오 캡처를 시작할 수 없습니다.",
            en: "Could not start capturing audio.",
        ), e))?;
        let mut discontinuities = 0u64;
        'capture: while !stop.load(Ordering::SeqCst) {
            unsafe { WaitForSingleObject(event, 100) };
            loop {
                let frames_available =
                    unsafe { capture.GetNextPacketSize() }.map_err(capture_failed)?;
                if frames_available == 0 {
                    break;
                }
                let mut buffer = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                unsafe { capture.GetBuffer(&mut buffer, &mut frames, &mut flags, None, None) }
                    .map_err(capture_failed)?;
                let bytes = frames as usize * BLOCK_ALIGN as usize;
                let chunk = if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || buffer.is_null() {
                    vec![0u8; bytes]
                } else {
                    unsafe { std::slice::from_raw_parts(buffer, bytes) }.to_vec()
                };
                if flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0 {
                    discontinuities += 1;
                }
                unsafe { capture.ReleaseBuffer(frames) }.map_err(capture_failed)?;
                if chunk.is_empty() {
                    continue;
                }
                // キューが一杯なら空くまで待つ (停止指示があれば破棄して終わる)。
                let mut pending = chunk;
                loop {
                    match data.try_send(pending) {
                        Ok(()) => break,
                        Err(TrySendError::Full(chunk)) => {
                            if stop.load(Ordering::SeqCst) {
                                break 'capture;
                            }
                            pending = chunk;
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(TrySendError::Disconnected(_)) => break 'capture,
                    }
                }
            }
        }
        let _ = discontinuities;
        Ok(())
    })();
    unsafe {
        let _ = client.Stop();
    }
    if let Some(handle) = mmcss {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(handle);
        }
    }
    result
}

/// テスト用: 自プロセスの音声を取り込み、パイプにデータが流れることを確認する。
fn write_failed(detail: impl std::fmt::Display) -> String {
    with_detail(
        tr!(
            ja: "音声データを書き込めませんでした。",
            zh_hans: "无法写入音频数据。",
            zh_hant: "無法寫入音訊資料。",
            ko: "오디오 데이터를 쓸 수 없습니다.",
            en: "Could not write audio data.",
        ),
        detail,
    )
}

fn device_init_failed(detail: impl std::fmt::Display) -> String {
    with_detail(
        tr!(
            ja: "音声デバイスを初期化できませんでした。",
            zh_hans: "无法初始化音频设备。",
            zh_hant: "無法初始化音訊裝置。",
            ko: "오디오 장치를 초기화할 수 없습니다.",
            en: "Could not initialize the audio device.",
        ),
        detail,
    )
}

fn vrchat_audio_failed(detail: impl std::fmt::Display) -> String {
    with_detail(
        tr!(
            ja: "VRChatの音声を取得できませんでした。",
            zh_hans: "无法获取 VRChat 的音频。",
            zh_hant: "無法取得 VRChat 的音訊。",
            ko: "VRChat의 오디오를 가져올 수 없습니다.",
            en: "Could not capture VRChat's audio.",
        ),
        detail,
    )
}

fn capture_failed(detail: impl std::fmt::Display) -> String {
    with_detail(
        tr!(
            ja: "音声の取り込みに失敗しました。",
            zh_hans: "捕获音频失败。",
            zh_hant: "擷取音訊失敗。",
            ko: "오디오 캡처에 실패했습니다.",
            en: "Audio capture failed.",
        ),
        detail,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    #[ignore = "WASAPI (音声デバイス) が必要"]
    fn process_loopback_streams_audio() {
        let mut session = AudioCaptureSession::create(std::process::id(), false).unwrap();
        let path = session.vrchat_input().path.clone();
        let reader = std::thread::spawn(move || {
            let mut file = loop {
                match std::fs::OpenOptions::new().read(true).open(&path) {
                    Ok(file) => break file,
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            };
            let mut total = 0usize;
            let mut buffer = [0u8; 8192];
            while let Ok(read) = file.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                total += read;
            }
            total
        });
        session.start().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        session.dispose().unwrap();
        let received = reader.join().unwrap();
        assert!(received > 0, "Process loopback produced no streamed audio.");
    }

    #[test]
    #[ignore = "WASAPI (音声デバイス) が必要"]
    fn dispose_without_start_does_not_hang() {
        let session = AudioCaptureSession::create(std::process::id(), false).unwrap();
        let started = std::time::Instant::now();
        session.dispose().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
