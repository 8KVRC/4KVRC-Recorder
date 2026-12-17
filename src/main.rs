//! かんたん VRChat 4K録画ソフト v2 (Rust + GPUI)
//!
//! タスクトレイ常駐。VRChat のストリームカメラの Spout 出力を ON にすると録画開始、
//! OFF にすると保存する。

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod constants;
mod cpu;
mod graphics_preference;
mod i18n;
mod logger;
mod recording;
mod settings;
mod tray;
mod ui;
mod win;

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex};
use windows::core::PCWSTR;

use crate::constants::product_name;
use crate::i18n::tr;
use crate::logger::FileLogger;
use crate::settings::SettingsStore;
use crate::win::{MessageKind, message_box, wide};

/// GPU 優先設定を登録した直後に、設定を反映させるため自分自身を起動し直したことを示す引数。
const RELAUNCHED_ARG: &str = "--relaunched-after-gpu-preference";

/// 多重起動防止のミューテックス (v1 と同じ名前)。
struct SingleInstance(HANDLE);

impl SingleInstance {
    fn try_acquire() -> Option<Self> {
        let name = wide(constants::SINGLE_INSTANCE_MUTEX);
        let handle = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) }.ok()?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Self(handle))
    }

    /// 再起動直後は、終了中の前のプロセスがミューテックスを手放すまで少し待つ。
    fn acquire_waiting(timeout: Duration) -> Option<Self> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(instance) = Self::try_acquire() {
                return Some(instance);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

fn main() {
    let relaunched = std::env::args().any(|arg| arg == RELAUNCHED_ARG);
    let instance =
        if relaunched { SingleInstance::acquire_waiting(Duration::from_secs(10)) } else { SingleInstance::try_acquire() };
    let Some(instance) = instance else {
        let name = product_name();
        let text = tr!(
            ja: "{name}は既に起動しています。",
            zh_hans: "{name}已在运行。",
            zh_hant: "{name}已在執行中。",
            ko: "{name}이(가) 이미 실행 중입니다.",
            en: "{name} is already running.",
        );
        message_box(&text, &name, MessageKind::Information);
        return;
    };

    let logger = FileLogger::new(&constants::log_directory());
    logger::install_log_bridge(logger.clone());
    {
        let logger = logger.clone();
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            logger.error(
                format!("Unhandled error on thread {}: {info}", thread.name().unwrap_or("<unnamed>")),
                Some(&std::backtrace::Backtrace::force_capture()),
            );
            default_hook(info);
        }));
    }

    // 初回起動時: VRChat と同じ高性能 GPU で Spout を受信する設定を登録する。
    // 設定は次に起動したプロセスから反映されるため、メッセージは出さずにそのまま起動し直す。
    // CPU の配置: このソフト (と ffmpeg) を、VRChat などが使う CPU から離れたまとまりに置く。
    // ほかのスレッド (GPUI・タスクトレイ・録画) を作る前に決める。
    if std::env::var_os("VRC4K_CPU").is_none_or(|v| v != "off")
        && let Some(topology) = cpu::detect()
    {
        for line in cpu::place_self(&topology) {
            logger.info(line);
        }
    }
    recording::job::keep_self_full_speed();

    if graphics_preference::ensure_high_performance(&logger) && !relaunched {
        drop(instance);
        match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg(RELAUNCHED_ARG).spawn()) {
            Ok(_) => {
                logger.info("Relaunching to apply the GPU preference.");
                return;
            }
            Err(error) => {
                // 起動し直せなかった場合はこのまま動かす (次回の起動から設定が反映される)。
                logger.warn(format!("Could not relaunch after registering the GPU preference: {error}"));
                match SingleInstance::try_acquire() {
                    Some(instance) => return run_app(logger, instance),
                    None => return,
                }
            }
        }
    }
    run_app(logger, instance);
}

fn run_app(logger: std::sync::Arc<FileLogger>, instance: SingleInstance) {

    let settings = SettingsStore::load(constants::data_directory(), &logger);
    let (launch, saved) = settings.update(|s| s.launch_count = s.launch_count.saturating_add(1));
    if let Err(error) = saved {
        logger.warn(format!("設定を保存できませんでした: {error}"));
    }

    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ui::run(logger.clone(), settings, launch);
    }));
    if run.is_err() {
        let log = logger.log_path().display().to_string();
        message_box(
            &tr!(
                ja: "予期しないエラーで終了しました。\n\nログ: {log}",
                zh_hans: "因意外错误而退出。\n\n日志：{log}",
                zh_hant: "因未預期的錯誤而結束。\n\n記錄檔：{log}",
                ko: "예기치 않은 오류로 종료되었습니다.\n\n로그: {log}",
                en: "Exited because of an unexpected error.\n\nLog: {log}",
            ),
            &product_name(),
            MessageKind::Error,
        );
    }
    drop(instance);
}
