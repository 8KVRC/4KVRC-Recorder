//! GPUI アプリケーション本体。タスクトレイのメニュー操作と録画状態の通知をまとめて扱う。

pub mod advertisement;
pub mod password_input;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::{App, AsyncApp, Global, QuitMode, WindowHandle};

use crate::constants::{self, PRODUCT_NAME};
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
        let tray = match TrayHandle::spawn(PRODUCT_NAME, menu_provider(settings.clone()), tray_events) {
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
        tray.show_balloon("起動しました", "VRChatのSpoutを待機しています。", BalloonIcon::Info);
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
        win::message_box(
            &format!("起動できませんでした。\n\n{error}\n\nログ: {}", logger.log_path().display()),
            PRODUCT_NAME,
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

fn orientation_label(orientation: RecordingOrientation) -> &'static str {
    match orientation {
        RecordingOrientation::Landscape => "横縦切替(現在:横)",
        RecordingOrientation::Portrait => "横縦切替(現在:縦)",
    }
}

/// 右クリックメニューの内容 (v1 と同じ並び)。表示のたびに最新の設定から作る。
fn menu_provider(settings: Arc<SettingsStore>) -> MenuProvider {
    Arc::new(move || {
        let current = settings.snapshot();
        let item = |event, text: &str, checked, enabled| MenuEntry::Item { event, text: text.to_owned(), checked, enabled };
        vec![
            item(TrayEvent::ToggleOrientation, orientation_label(current.orientation), false, true),
            item(TrayEvent::ToggleMicrophone, "自分のマイク音声を含める", current.include_microphone, true),
            item(
                TrayEvent::ToggleSeparateMicrophoneTrack,
                "マイク音声を別トラックに保存",
                current.separate_microphone_track,
                current.include_microphone,
            ),
            MenuEntry::Separator,
            item(TrayEvent::OpenVideos, "録画フォルダを開く", false, true),
            item(TrayEvent::OpenLogs, "ログを開く", false, true),
            MenuEntry::Separator,
            item(TrayEvent::Exit, "終了", false, true),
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
                RecordingOrientation::Landscape => "横(3840x2160)に設定しました。次の録画から反映されます。",
                RecordingOrientation::Portrait => "縦(反時計回り、2160x3840)に設定しました。次の録画から反映されます。",
            };
            controller.tray.show_balloon("録画方向", text, BalloonIcon::Info);
        }
        TrayEvent::ToggleMicrophone => {
            let updated = update_settings(controller, |s| s.include_microphone = !s.include_microphone);
            let text = if updated.include_microphone {
                "既定のマイクを含めます。次の録画から反映されます。"
            } else {
                "マイク音声を含めません。次の録画から反映されます。"
            };
            controller.tray.show_balloon("マイク音声", text, BalloonIcon::Info);
        }
        TrayEvent::ToggleSeparateMicrophoneTrack => {
            let updated = update_settings(controller, |s| s.separate_microphone_track = !s.separate_microphone_track);
            let text = if updated.separate_microphone_track {
                "VRChat音声とマイク音声を別トラックで保存します。次の録画から反映されます。"
            } else {
                "VRChat音声とマイク音声をミックスします。次の録画から反映されます。"
            };
            controller.tray.show_balloon("マイク音声", text, BalloonIcon::Info);
        }
        TrayEvent::OpenVideos | TrayEvent::DoubleClick => open_folder(controller, constants::video_root().clone()),
        TrayEvent::OpenLogs => open_folder(controller, constants::log_directory()),
        TrayEvent::Exit => begin_exit(cx),
    }
}

fn on_status(status: RecorderStatus, cx: &mut App) {
    let controller = cx.global::<Controller>();
    let suffix = match status.state {
        RecorderState::Recording => " - 録画中",
        RecorderState::Finalizing => " - 保存中",
        RecorderState::Error => " - エラー",
        RecorderState::Waiting => "",
    };
    if !controller.exiting {
        controller.tray.set_tooltip(&format!("{PRODUCT_NAME}{suffix}"));
    }
    controller.tray.set_busy(matches!(status.state, RecorderState::Recording | RecorderState::Finalizing));
    let path = status.output_path.as_ref().map(|p| p.display().to_string());
    match status.state {
        RecorderState::Recording => {
            win::play_sound(SystemSound::Asterisk);
            controller.tray.show_balloon("録画を開始しました", path.as_deref().unwrap_or(&status.message), BalloonIcon::Info);
        }
        RecorderState::Error => {
            win::play_sound(SystemSound::Exclamation);
            controller.tray.show_balloon(PRODUCT_NAME, &status.message, BalloonIcon::Warning);
        }
        RecorderState::Waiting => {
            if let Some(path) = path {
                win::play_sound(SystemSound::Beep);
                controller.tray.show_balloon("録画を終了しました", &path, BalloonIcon::Info);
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
    controller.tray.set_tooltip(&format!("{PRODUCT_NAME} - 終了処理中"));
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
