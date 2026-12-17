//! GPUI アプリケーション本体。タスクトレイのメニュー操作と録画状態の通知をまとめて扱う。

pub mod advertisement;
pub mod password_input;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::{App, AsyncApp, Global, QuitMode, WindowHandle};

use crate::constants::{self, product_name};
use crate::i18n::tr;
use crate::logger::FileLogger;
use crate::recording::coordinator::{RecorderState, RecorderStatus, RecordingCoordinator};
use crate::settings::{AppSettings, RecordingOrientation, SettingsStore};
use crate::tray::{BalloonIcon, MenuEntry, MenuProvider, TrayEvent, TrayHandle};
use crate::win::{self, MessageKind, SystemSound};

use advertisement::AdvertisementView;

struct Controller {
    logger: Arc<FileLogger>,
    settings: Arc<SettingsStore>,
    tray: Arc<TrayHandle>,
    coordinator: Arc<Mutex<Option<RecordingCoordinator>>>,
    advertisement: Option<WindowHandle<AdvertisementView>>,
    exiting: bool,
}

impl Global for Controller {}

/// アプリを起動し、終了するまで戻らない。
pub fn run(logger: Arc<FileLogger>, settings: Arc<SettingsStore>, launch: AppSettings) {
    // GPUI の処理中にメッセージループを回す API (MessageBox など) を呼ぶと GPUI が二重に
    // 動いてしまうため、起動失敗のメッセージはループを抜けてから表示する。
    let startup_error: Rc<RefCell<Option<String>>> = Rc::default();
    let application = gpui_platform::application();
    let run_logger = logger.clone();
    let run_error = startup_error.clone();
    application.with_quit_mode(QuitMode::Explicit).run(move |cx: &mut App| {
        let logger = run_logger;
        advertisement::bind_keys(cx);

        let (tray_events, tray_receiver) = async_channel::unbounded::<TrayEvent>();
        let tray = match TrayHandle::spawn(&product_name(), menu_provider(settings.clone()), tray_events) {
            Ok(tray) => Arc::new(tray),
            Err(error) => {
                logger.error(format!("Fatal startup error: {error}"), None);
                *run_error.borrow_mut() = Some(error);
                cx.quit();
                return;
            }
        };

        let (status_sender, status_receiver) = async_channel::unbounded::<RecorderStatus>();
        let coordinator = RecordingCoordinator::start(
            settings.clone(),
            logger.clone(),
            Box::new(move |status| {
                let _ = status_sender.try_send(status);
            }),
        );

        let coordinator = Arc::new(Mutex::new(Some(coordinator)));
        // Windows のサインアウト・シャットダウン・再起動: 録画を保存し終えてから終わる。
        // タスクトレイのウィンドウ (WM_ENDSESSION) と GPUI の終了処理の両方から呼ばれるが、保存は 1 回だけ
        {
            let coordinator = coordinator.clone();
            let logger = logger.clone();
            tray.set_session_end_handler(Arc::new(move || {
                finalize_recording(&coordinator, &logger, "Windows session ending");
            }));
        }
        {
            let coordinator = coordinator.clone();
            let logger = logger.clone();
            let tray = tray.clone();
            cx.on_app_quit(move |_| {
                finalize_recording(&coordinator, &logger, "Application quitting");
                tray.remove();
                async {}
            })
            .detach();
        }

        cx.set_global(Controller {
            logger: logger.clone(),
            settings: settings.clone(),
            tray: tray.clone(),
            coordinator,
            advertisement: None,
            exiting: false,
        });

        logger.info(format!("Application started. Launch count={}", launch.launch_count));
        tray.show_balloon(
            &tr!(ja: "起動しました", zh_hans: "已启动", zh_hant: "已啟動", ko: "시작되었습니다", en: "Started"),
            &tr!(
                ja: "VRChatのSpoutを待機しています。",
                zh_hans: "正在等待 VRChat 的 Spout。",
                zh_hant: "正在等待 VRChat 的 Spout。",
                ko: "VRChat의 Spout를 기다리는 중입니다.",
                en: "Waiting for VRChat's Spout output.",
            ),
            BalloonIcon::Info,
        );
        if launch.launch_count >= 3 && !launch.suppress_advertisement {
            show_advertisement(cx);
        }

        let event_logger = logger.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = tray_receiver.recv().await {
                cx.update(|cx| guarded(&event_logger, "tray event", || on_tray_event(event, cx)));
            }
        })
        .detach();
        let status_logger = logger.clone();
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(status) = status_receiver.recv().await {
                cx.update(|cx| guarded(&status_logger, "status", || on_status(status, cx)));
            }
        })
        .detach();
    });

    if let Some(error) = startup_error.borrow_mut().take() {
        let log = logger.log_path().display().to_string();
        win::message_box(
            &tr!(
                ja: "起動できませんでした。\n\n{error}\n\nログ: {log}",
                zh_hans: "无法启动。\n\n{error}\n\n日志：{log}",
                zh_hant: "無法啟動。\n\n{error}\n\n記錄檔：{log}",
                ko: "시작할 수 없습니다.\n\n{error}\n\n로그: {log}",
                en: "Could not start.\n\n{error}\n\nLog: {log}",
            ),
            &product_name(),
            MessageKind::Error,
        );
    }
}

/// 録画中なら保存を終えて、録画の処理を止める。保存している間はロックを持ったままにするので、
/// ほかから同時に呼ばれても保存が終わるまで待ち、保存は 1 回だけ行われる。
fn finalize_recording(coordinator: &Mutex<Option<RecordingCoordinator>>, logger: &FileLogger, why: &str) {
    let mut slot = coordinator.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(coordinator) = slot.take() {
        logger.info(format!("{why}: finishing the recording."));
        coordinator.shutdown();
    }
}

/// 1 つのイベント処理で起きたパニックを記録して、アプリは動かし続ける
/// (v1 の Application.ThreadException と同じ扱い)。GPUI のウィンドウプロシージャ内では
/// パニックを巻き戻せずプロセスが落ちるため、ここで止める。
fn guarded(logger: &FileLogger, name: &str, f: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
        logger.error(format!("UI thread error while handling {name}"), None);
    }
}

fn orientation_label(orientation: RecordingOrientation) -> String {
    match orientation {
        RecordingOrientation::Landscape => tr!(
            ja: "横縦切替(現在:横)",
            zh_hans: "切换横竖（当前：横向）",
            zh_hant: "切換橫直（目前：橫向）",
            ko: "가로/세로 전환(현재: 가로)",
            en: "Switch orientation (now: landscape)",
        ),
        RecordingOrientation::Portrait => tr!(
            ja: "横縦切替(現在:縦)",
            zh_hans: "切换横竖（当前：竖向）",
            zh_hant: "切換橫直（目前：直向）",
            ko: "가로/세로 전환(현재: 세로)",
            en: "Switch orientation (now: portrait)",
        ),
    }
}

/// 右クリックメニューの内容 (v1 と同じ並び)。表示のたびに最新の設定から作る。
fn menu_provider(settings: Arc<SettingsStore>) -> MenuProvider {
    Arc::new(move || {
        let current = settings.snapshot();
        let item = |event, text: &str, checked, enabled| MenuEntry::Item { event, text: text.to_owned(), checked, enabled };
        vec![
            item(TrayEvent::ToggleOrientation, &orientation_label(current.orientation), false, true),
            item(
                TrayEvent::ToggleMicrophone,
                &tr!(
                    ja: "自分のマイク音声を含める",
                    zh_hans: "包含自己的麦克风声音",
                    zh_hant: "包含自己的麥克風聲音",
                    ko: "내 마이크 소리 포함",
                    en: "Include my microphone",
                ),
                current.include_microphone,
                true,
            ),
            item(
                TrayEvent::ToggleSeparateMicrophoneTrack,
                &tr!(
                    ja: "マイク音声を別トラックに保存",
                    zh_hans: "将麦克风声音保存到单独音轨",
                    zh_hant: "將麥克風聲音儲存到獨立音軌",
                    ko: "마이크 소리를 별도 트랙에 저장",
                    en: "Save microphone to a separate track",
                ),
                current.separate_microphone_track,
                current.include_microphone,
            ),
            MenuEntry::Separator,
            item(
                TrayEvent::OpenVideos,
                &tr!(
                    ja: "録画フォルダを開く",
                    zh_hans: "打开录制文件夹",
                    zh_hant: "開啟錄影資料夾",
                    ko: "녹화 폴더 열기",
                    en: "Open recordings folder",
                ),
                false,
                true,
            ),
            item(TrayEvent::OpenLogs, &tr!(
                ja: "ログを開く",
                zh_hans: "打开日志",
                zh_hant: "開啟記錄檔",
                ko: "로그 열기",
                en: "Open logs",
            ), false, true),
            MenuEntry::Separator,
            item(TrayEvent::Exit, &tr!(ja: "終了", zh_hans: "退出", zh_hant: "結束", ko: "종료", en: "Exit"), false, true),
        ]
    })
}

fn update_settings(controller: &Controller, change: impl FnOnce(&mut AppSettings)) -> AppSettings {
    let (updated, saved) = controller.settings.update(change);
    if let Err(error) = saved {
        controller.logger.error("設定を保存できませんでした。", Some(&error));
    }
    updated
}

/// ShellExecute はメッセージループを回すことがあり、GPUI の処理中に UI スレッドで呼ぶと
/// GPUI が二重に動いてしまう。GPUI の open_url と同じく専用スレッドで開く。
fn open_folder(controller: &Controller, path: std::path::PathBuf) {
    let logger = controller.logger.clone();
    let spawned = std::thread::Builder::new().name("4KVRC Open Folder".into()).spawn(move || {
        win::with_com(|| {
            if let Err(error) = win::open_folder(&path) {
                logger.warn(format!("フォルダを開けませんでした: {} ({error})", path.display()));
            }
        })
    });
    if let Err(error) = spawned {
        controller.logger.warn(format!("フォルダを開けませんでした: {error}"));
    }
}

fn on_tray_event(event: TrayEvent, cx: &mut App) {
    let controller = cx.global::<Controller>();
    if controller.exiting {
        return;
    }
    match event {
        TrayEvent::ToggleOrientation => {
            let updated = update_settings(controller, |s| s.orientation = s.orientation.toggled());
            let text = match updated.orientation {
                RecordingOrientation::Landscape => tr!(
                    ja: "横(3840x2160)に設定しました。次の録画から反映されます。",
                    zh_hans: "已设为横向（3840x2160）。将从下次录制开始生效。",
                    zh_hant: "已設為橫向（3840x2160）。將從下次錄影開始生效。",
                    ko: "가로(3840x2160)로 설정했습니다. 다음 녹화부터 적용됩니다.",
                    en: "Set to landscape (3840x2160). Takes effect from the next recording.",
                ),
                RecordingOrientation::Portrait => tr!(
                    ja: "縦(反時計回り、2160x3840)に設定しました。次の録画から反映されます。",
                    zh_hans: "已设为竖向（逆时针旋转，2160x3840）。将从下次录制开始生效。",
                    zh_hant: "已設為直向（逆時針旋轉，2160x3840）。將從下次錄影開始生效。",
                    ko: "세로(반시계 방향, 2160x3840)로 설정했습니다. 다음 녹화부터 적용됩니다.",
                    en: "Set to portrait (rotated counterclockwise, 2160x3840). Takes effect from the next recording.",
                ),
            };
            let title = tr!(ja: "録画方向", zh_hans: "录制方向", zh_hant: "錄影方向", ko: "녹화 방향", en: "Orientation");
            controller.tray.show_balloon(&title, &text, BalloonIcon::Info);
        }
        TrayEvent::ToggleMicrophone => {
            let updated = update_settings(controller, |s| s.include_microphone = !s.include_microphone);
            let text = if updated.include_microphone {
                tr!(
                    ja: "既定のマイクを含めます。次の録画から反映されます。",
                    zh_hans: "将包含默认麦克风。将从下次录制开始生效。",
                    zh_hant: "將包含預設麥克風。將從下次錄影開始生效。",
                    ko: "기본 마이크를 포함합니다. 다음 녹화부터 적용됩니다.",
                    en: "The default microphone will be included. Takes effect from the next recording.",
                )
            } else {
                tr!(
                    ja: "マイク音声を含めません。次の録画から反映されます。",
                    zh_hans: "不包含麦克风声音。将从下次录制开始生效。",
                    zh_hant: "不包含麥克風聲音。將從下次錄影開始生效。",
                    ko: "마이크 소리를 포함하지 않습니다. 다음 녹화부터 적용됩니다.",
                    en: "The microphone will not be included. Takes effect from the next recording.",
                )
            };
            controller.tray.show_balloon(&microphone_title(), &text, BalloonIcon::Info);
        }
        TrayEvent::ToggleSeparateMicrophoneTrack => {
            let updated = update_settings(controller, |s| s.separate_microphone_track = !s.separate_microphone_track);
            let text = if updated.separate_microphone_track {
                tr!(
                    ja: "VRChat音声とマイク音声を別トラックで保存します。次の録画から反映されます。",
                    zh_hans: "VRChat 声音和麦克风声音将保存到不同音轨。将从下次录制开始生效。",
                    zh_hant: "VRChat 聲音和麥克風聲音將儲存到不同音軌。將從下次錄影開始生效。",
                    ko: "VRChat 소리와 마이크 소리를 별도 트랙으로 저장합니다. 다음 녹화부터 적용됩니다.",
                    en: "VRChat audio and the microphone will be saved to separate tracks. Takes effect from the next recording.",
                )
            } else {
                tr!(
                    ja: "VRChat音声とマイク音声をミックスします。次の録画から反映されます。",
                    zh_hans: "VRChat 声音和麦克风声音将混合在一起。将从下次录制开始生效。",
                    zh_hant: "VRChat 聲音和麥克風聲音將混合在一起。將從下次錄影開始生效。",
                    ko: "VRChat 소리와 마이크 소리를 믹스합니다. 다음 녹화부터 적용됩니다.",
                    en: "VRChat audio and the microphone will be mixed. Takes effect from the next recording.",
                )
            };
            controller.tray.show_balloon(&microphone_title(), &text, BalloonIcon::Info);
        }
        TrayEvent::OpenVideos | TrayEvent::DoubleClick => open_folder(controller, constants::video_root().clone()),
        TrayEvent::OpenLogs => open_folder(controller, constants::log_directory()),
        TrayEvent::Exit => begin_exit(cx),
    }
}

fn microphone_title() -> String {
    tr!(ja: "マイク音声", zh_hans: "麦克风声音", zh_hant: "麥克風聲音", ko: "마이크 소리", en: "Microphone")
}

fn on_status(status: RecorderStatus, cx: &mut App) {
    let controller = cx.global::<Controller>();
    let suffix = match status.state {
        RecorderState::Recording => tr!(
            ja: " - 録画中",
            zh_hans: " - 录制中",
            zh_hant: " - 錄影中",
            ko: " - 녹화 중",
            en: " - Recording",
        ),
        RecorderState::Finalizing => tr!(
            ja: " - 保存中",
            zh_hans: " - 保存中",
            zh_hant: " - 儲存中",
            ko: " - 저장 중",
            en: " - Saving",
        ),
        RecorderState::Error => tr!(ja: " - エラー", zh_hans: " - 错误", zh_hant: " - 錯誤", ko: " - 오류", en: " - Error"),
        RecorderState::Waiting => String::new(),
    };
    if !controller.exiting {
        controller.tray.set_tooltip(&format!("{}{suffix}", product_name()));
    }
    controller.tray.set_busy(matches!(status.state, RecorderState::Recording | RecorderState::Finalizing));
    let path = status.output_path.as_ref().map(|p| p.display().to_string());
    match status.state {
        RecorderState::Recording => {
            win::play_sound(SystemSound::Asterisk);
            controller.tray.show_balloon(
                &tr!(ja: "録画を開始しました", zh_hans: "已开始录制", zh_hant: "已開始錄影", ko: "녹화를 시작했습니다", en: "Recording started"),
                path.as_deref().unwrap_or(&status.message),
                BalloonIcon::Info,
            );
        }
        RecorderState::Error => {
            win::play_sound(SystemSound::Exclamation);
            controller.tray.show_balloon(&product_name(), &status.message, BalloonIcon::Warning);
        }
        RecorderState::Waiting => {
            if let Some(path) = path {
                win::play_sound(SystemSound::Beep);
                controller.tray.show_balloon(
                    &tr!(
                        ja: "録画を終了しました",
                        zh_hans: "已结束录制",
                        zh_hant: "已結束錄影",
                        ko: "녹화를 종료했습니다",
                        en: "Recording finished",
                    ),
                    &path,
                    BalloonIcon::Info,
                );
            }
        }
        RecorderState::Finalizing => {}
    }
}

fn show_advertisement(cx: &mut App) {
    let controller = cx.global::<Controller>();
    let existing = controller.advertisement;
    let settings = controller.settings.clone();
    let logger = controller.logger.clone();
    if let Some(existing) = existing
        && existing.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        return;
    }
    let task = advertisement::open(settings, logger.clone(), cx);
    cx.spawn(async move |cx: &mut AsyncApp| match task.await {
        Ok(handle) => cx.update(|cx| cx.global_mut::<Controller>().advertisement = Some(handle)),
        Err(error) => logger.error("案内ウィンドウを開けませんでした。", Some(&error)),
    })
    .detach();
}

/// 録画中なら保存を終えてから、アイコンを消して終了する。
fn begin_exit(cx: &mut App) {
    let controller = cx.global_mut::<Controller>();
    if controller.exiting {
        return;
    }
    controller.exiting = true;
    let suffix = tr!(ja: " - 終了処理中", zh_hans: " - 正在退出", zh_hant: " - 正在結束", ko: " - 종료 중", en: " - Exiting");
    controller.tray.set_tooltip(&format!("{}{suffix}", product_name()));
    controller.logger.info("Application exit requested.");

    let coordinator = controller.coordinator.clone();
    let exit_logger = controller.logger.clone();
    let tray = controller.tray.clone();
    let logger = controller.logger.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        cx.background_executor()
            .spawn(async move {
                finalize_recording(&coordinator, &exit_logger, "Exit requested");
            })
            .await;
        tray.remove();
        logger.info("Application exited.");
        cx.update(|cx| {
            for window in cx.windows() {
                let _ = window.update(cx, |_, window, _| window.remove_window());
            }
            cx.quit();
        });
    })
    .detach();
}
