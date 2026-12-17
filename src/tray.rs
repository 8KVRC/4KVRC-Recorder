//! 通知領域 (タスクトレイ) アイコン。専用スレッドで Win32 のメッセージループを回す。
//!
//! - 右クリック (またはキーボードのメニュー操作) でネイティブのポップアップメニューを表示
//! - ダブルクリックで録画フォルダを開く
//! - ツールチップとバルーン通知
//! - エクスプローラー再起動時 (TaskbarCreated) にアイコンを登録し直す

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, EndMenu, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LoadIconW, LoadImageW, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SM_MENUDROPALIGNMENT, SetForegroundWindow, SetWindowLongPtrW,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage,
    WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NCCREATE, WM_NULL, WNDCLASSEXW, WS_POPUP, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, ShowWindow, SW_SHOWNA, SW_HIDE,
    SetLayeredWindowAttributes, LWA_ALPHA,
};
use windows::Win32::Foundation::COLORREF;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::UI::WindowsAndMessaging::{WM_ENDSESSION, WM_QUERYENDSESSION};
use windows::core::{PCWSTR, w};

use crate::win::{copy_to_wide_buffer, wide};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_TRAY_COMMAND: u32 = WM_APP + 2;
const WM_TRAY_DESTROY: u32 = WM_APP + 3;
const ICON_ID: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleOrientation,
    ToggleMicrophone,
    ToggleSeparateMicrophoneTrack,
    OpenVideos,
    OpenLogs,
    Exit,
    DoubleClick,
}

impl TrayEvent {
    const MENU_ITEMS: [TrayEvent; 6] = [
        TrayEvent::ToggleOrientation,
        TrayEvent::ToggleMicrophone,
        TrayEvent::ToggleSeparateMicrophoneTrack,
        TrayEvent::OpenVideos,
        TrayEvent::OpenLogs,
        TrayEvent::Exit,
    ];

    fn command_id(self) -> usize {
        Self::MENU_ITEMS.iter().position(|&e| e == self).map(|i| i + 100).unwrap_or(0)
    }

    fn from_command_id(id: usize) -> Option<Self> {
        id.checked_sub(100).and_then(|i| Self::MENU_ITEMS.get(i).copied())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    Item { event: TrayEvent, text: String, checked: bool, enabled: bool },
    Separator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalloonIcon {
    Info,
    Warning,
}

pub type MenuProvider = Arc<dyn Fn() -> Vec<MenuEntry> + Send + Sync>;

enum Command {
    SetTooltip(String),
    /// 録画中・保存中 (Windows の終了を待ってもらえるよう、透明なウィンドウとして「表示」する)
    SetBusy(bool),
    ShowBalloon { title: String, text: String, icon: BalloonIcon },
    Remove,
}

struct Shared {
    commands: Mutex<VecDeque<Command>>,
    /// 録画中・保存中 (Windows の終了をしばらく待ってもらう)
    busy: std::sync::atomic::AtomicBool,
    /// Windows のサインアウト・シャットダウン・再起動のときに呼ぶ (録画を保存し終えるまで戻らない)
    session_end: Mutex<Option<SessionEndHandler>>,
}

pub type SessionEndHandler = Arc<dyn Fn() + Send + Sync>;

pub struct TrayHandle {
    hwnd: isize,
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl TrayHandle {
    pub fn spawn(tooltip: &str, menu: MenuProvider, events: async_channel::Sender<TrayEvent>) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            commands: Mutex::new(VecDeque::new()),
            busy: std::sync::atomic::AtomicBool::new(false),
            session_end: Mutex::new(None),
        });
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<isize, String>>();
        let thread_shared = shared.clone();
        let tooltip = tooltip.to_owned();
        let thread = std::thread::Builder::new()
            .name("4KVRC Tray".into())
            .spawn(move || run_tray_thread(tooltip, menu, events, thread_shared, ready_tx))
            .map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self { hwnd, shared, thread: Mutex::new(Some(thread)) }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => Err(crate::i18n::tr!(
                ja: "タスクトレイのスレッドが終了しました。",
                zh_hans: "通知区域图标的线程已结束。",
                zh_hant: "系統匣圖示的執行緒已結束。",
                ko: "알림 영역 아이콘의 스레드가 종료되었습니다.",
                en: "The system tray thread has ended.",
            )),
        }
    }

    fn send(&self, command: Command) {
        self.shared.commands.lock().unwrap_or_else(|p| p.into_inner()).push_back(command);
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_TRAY_COMMAND, WPARAM(0), LPARAM(0));
        }
    }

    /// 録画中・保存中か (Windows の終了時に、保存を待ってもらうかどうか)。
    pub fn set_busy(&self, busy: bool) {
        let previous = self.shared.busy.swap(busy, std::sync::atomic::Ordering::SeqCst);
        if previous != busy {
            self.send(Command::SetBusy(busy));
        }
    }

    pub fn set_session_end_handler(&self, handler: SessionEndHandler) {
        *self.shared.session_end.lock().unwrap_or_else(|p| p.into_inner()) = Some(handler);
    }

    pub fn set_tooltip(&self, text: &str) {
        self.send(Command::SetTooltip(text.to_owned()));
    }

    pub fn show_balloon(&self, title: &str, text: &str, icon: BalloonIcon) {
        self.send(Command::ShowBalloon { title: title.to_owned(), text: text.to_owned(), icon });
    }

    /// アイコンを消してトレイのスレッドを終了する。
    pub fn remove(&self) {
        self.send(Command::Remove);
        if let Some(thread) = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.remove();
    }
}

/// ウィンドウプロシージャから参照する状態。メニュー表示中 (TrackPopupMenuEx のモーダルループ) にも
/// 同じウィンドウへメッセージが届くため、常に共有参照で扱い、変更する項目は Cell/RefCell にする。
struct TrayState {
    tooltip: RefCell<String>,
    /// 表示中のポップアップメニューの入れ子の深さ
    menu_depth: Cell<u32>,
    destroy_pending: Cell<bool>,
    icon: HICON,
    owns_icon: bool,
    menu: MenuProvider,
    events: async_channel::Sender<TrayEvent>,
    shared: Arc<Shared>,
    taskbar_created: u32,
}

fn run_tray_thread(
    tooltip: String,
    menu: MenuProvider,
    events: async_channel::Sender<TrayEvent>,
    shared: Arc<Shared>,
    ready: std::sync::mpsc::Sender<Result<isize, String>>,
) {
    unsafe {
        let instance = match GetModuleHandleW(None) {
            Ok(module) => module,
            Err(error) => {
                let _ = ready.send(Err(error.to_string()));
                return;
            }
        };
        let class_name = w!("4KVRCRecorderTrayWindow");
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&class);

        let (icon, owns_icon) = load_tray_icon();
        // TrayState はメッセージループが終わるまで生かしておき、最後にここで解放する。
        // (メニュー表示中などウィンドウプロシージャの入れ子の途中でウィンドウが破棄されても安全にするため)
        let state = Box::into_raw(Box::new(TrayState {
            tooltip: RefCell::new(tooltip),
            menu_depth: Cell::new(0),
            destroy_pending: Cell::new(false),
            icon,
            owns_icon,
            menu,
            events,
            shared,
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
        }));
        let free_state = || {
            let state = Box::from_raw(state);
            if state.owns_icon {
                let _ = DestroyIcon(state.icon);
            }
        };
        let hwnd = match CreateWindowExW(
            // 見えない (透明・画面外・クリックを通す・タスクバーや Alt+Tab に出ない) ウィンドウ。
            // 録画中だけ「表示」して、Windows の終了時に保存を待ってもらう
            // (表示されているウィンドウが無いアプリは、終了の理由を出せずにすぐ終了させられるため)
            WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class_name,
            w!("4KVRC Recorder"),
            WS_POPUP,
            -32000,
            -32000,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            Some(state as *const _),
        ) {
            Ok(hwnd) => hwnd,
            Err(error) => {
                free_state();
                let _ = ready.send(Err(crate::i18n::tr!(
                    ja: "タスクトレイ用ウィンドウを作成できませんでした。{error}",
                    zh_hans: "无法创建通知区域图标的窗口。{error}",
                    zh_hant: "無法建立系統匣圖示的視窗。{error}",
                    ko: "알림 영역 아이콘용 창을 만들 수 없습니다. {error}",
                    en: "Could not create the system tray window. {error}",
                )));
                return;
            }
        };

        // 失敗してもエクスプローラーの起動前などなので、TaskbarCreated で登録し直す。
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        let _ = add_icon(hwnd, &*state);
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        free_state();
    }
}

// PCWSTR(1) は MAKEINTRESOURCE(1) (リソース番号 1 のアイコン)
#[allow(clippy::manual_dangling_ptr)]
fn load_tray_icon() -> (HICON, bool) {
    unsafe {
        if let Ok(module) = GetModuleHandleW(None)
            && let Ok(handle) = LoadImageW(
                Some(module.into()),
                PCWSTR(1 as *const u16),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            )
        {
            return (HICON(handle.0), true);
        }
        (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false)
    }
}

unsafe fn state_of<'a>(hwnd: HWND) -> Option<&'a TrayState> {
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
    unsafe { pointer.as_ref() }
}

fn base_icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    }
}

fn add_icon(hwnd: HWND, state: &TrayState) -> bool {
    let mut data = base_icon_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_TRAY_CALLBACK;
    data.hIcon = state.icon;
    copy_to_wide_buffer(&mut data.szTip, &state.tooltip.borrow());
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &base_icon_data(hwnd));
        if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
            return false;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
    }
    true
}

fn update_tooltip(hwnd: HWND, state: &TrayState) {
    let mut data = base_icon_data(hwnd);
    data.uFlags = NIF_TIP | NIF_SHOWTIP;
    copy_to_wide_buffer(&mut data.szTip, &state.tooltip.borrow());
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn show_balloon(hwnd: HWND, title: &str, text: &str, icon: BalloonIcon) {
    let mut data = base_icon_data(hwnd);
    data.uFlags = NIF_INFO;
    copy_to_wide_buffer(&mut data.szInfoTitle, title);
    // v1 と同じく 255 文字を超える本文は末尾を "..." にする。
    copy_to_wide_buffer(&mut data.szInfo, &crate::win::truncate_utf16(text, 255));
    data.dwInfoFlags = match icon {
        BalloonIcon::Info => NIIF_INFO,
        BalloonIcon::Warning => NIIF_WARNING,
    };
    data.Anonymous.uTimeout = 5000;
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn show_menu(hwnd: HWND, state: &TrayState, anchor: POINT) {
    if state.destroy_pending.get() || state.menu_depth.get() > 0 {
        return;
    }
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for entry in (state.menu)() {
            match entry {
                MenuEntry::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                }
                MenuEntry::Item { event, text, checked, enabled } => {
                    let mut flags = MF_STRING;
                    if checked {
                        flags |= MF_CHECKED;
                    }
                    if !enabled {
                        flags |= MF_GRAYED;
                    }
                    let text = wide(&text);
                    let _ = AppendMenuW(menu, flags, event.command_id(), PCWSTR(text.as_ptr()));
                }
            }
        }
        // メニュー外のクリックで閉じるよう、表示前に前面へ出す (Win32 の定石)。
        let _ = SetForegroundWindow(hwnd);
        let alignment = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
        state.menu_depth.set(state.menu_depth.get() + 1);
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | alignment).0,
            anchor.x,
            anchor.y,
            hwnd,
            None,
        );
        state.menu_depth.set(state.menu_depth.get() - 1);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if state.destroy_pending.get() {
            let _ = PostMessageW(Some(hwnd), WM_TRAY_DESTROY, WPARAM(0), LPARAM(0));
            return;
        }
        if let Some(event) = TrayEvent::from_command_id(selected.0 as usize) {
            let _ = state.events.try_send(event);
        }
    }
}

fn drain_commands(hwnd: HWND, state: &TrayState) {
    loop {
        let command = state.shared.commands.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
        let Some(command) = command else { break };
        match command {
            Command::SetTooltip(text) => {
                *state.tooltip.borrow_mut() = text;
                update_tooltip(hwnd, state);
            }
            Command::ShowBalloon { title, text, icon } => show_balloon(hwnd, &title, &text, icon),
            Command::SetBusy(busy) => unsafe {
                let _ = ShowWindow(hwnd, if busy { SW_SHOWNA } else { SW_HIDE });
            },
            Command::Remove => {
                // 破棄はメッセージループに戻ってから行う (この関数の呼び出し元が state を参照しているため)。
                state.destroy_pending.set(true);
                unsafe {
                    if state.menu_depth.get() > 0 {
                        let _ = EndMenu();
                    } else {
                        let _ = PostMessageW(Some(hwnd), WM_TRAY_DESTROY, WPARAM(0), LPARAM(0));
                    }
                }
                return;
            }
        }
    }
}

fn signed_low_word(value: usize) -> i32 {
    (value & 0xffff) as u16 as i16 as i32
}

fn signed_high_word(value: usize) -> i32 {
    ((value >> 16) & 0xffff) as u16 as i16 as i32
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        if message == WM_QUERYENDSESSION {
            // 録画中なら、保存し終えるまで Windows に待ってもらう (理由は終了の画面に表示される)
            if let Some(state) = state_of(hwnd)
                && state.shared.busy.load(std::sync::atomic::Ordering::SeqCst)
            {
                let reason = wide(&crate::i18n::tr!(
                    ja: "録画を保存しています。",
                    zh_hans: "正在保存录制内容。",
                    zh_hant: "正在儲存錄影內容。",
                    ko: "녹화를 저장하고 있습니다.",
                    en: "Saving the recording.",
                ));
                let _ = ShutdownBlockReasonCreate(hwnd, PCWSTR(reason.as_ptr()));
            }
            return LRESULT(1);
        }
        if message == WM_ENDSESSION {
            if wparam.0 != 0
                && let Some(state) = state_of(hwnd)
            {
                let handler = state.shared.session_end.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if let Some(handler) = handler {
                    handler();
                }
            }
            let _ = ShutdownBlockReasonDestroy(hwnd);
            return LRESULT(0);
        }
        if message == WM_TRAY_DESTROY {
            // メニュー表示中なら閉じるのを待つ (show_menu が閉じた後に WM_TRAY_DESTROY を送り直す)。
            if let Some(state) = state_of(hwnd)
                && state.menu_depth.get() > 0
            {
                state.destroy_pending.set(true);
                let _ = EndMenu();
                return LRESULT(0);
            }
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        if message == WM_DESTROY {
            // TrayState の解放はメッセージループを抜けた後に run_tray_thread が行う。
            let _ = Shell_NotifyIconW(NIM_DELETE, &base_icon_data(hwnd));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
            return LRESULT(0);
        }
        let Some(state) = state_of(hwnd) else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };

        match message {
            WM_TRAY_CALLBACK => {
                // NOTIFYICON_VERSION_4: LOWORD(lParam) がイベント、wParam がアンカー座標。
                let event = (lparam.0 as usize & 0xffff) as u32;
                match event {
                    WM_CONTEXTMENU => {
                        let mut anchor = POINT { x: signed_low_word(wparam.0), y: signed_high_word(wparam.0) };
                        if anchor.x == 0 && anchor.y == 0 {
                            let _ = GetCursorPos(&mut anchor);
                        }
                        show_menu(hwnd, state, anchor);
                    }
                    WM_LBUTTONDBLCLK => {
                        let _ = state.events.try_send(TrayEvent::DoubleClick);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_TRAY_COMMAND => {
                drain_commands(hwnd, state);
                LRESULT(0)
            }
            _ if message == state.taskbar_created && message != 0 => {
                add_icon(hwnd, state);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_ids_round_trip() {
        for event in TrayEvent::MENU_ITEMS {
            assert_eq!(TrayEvent::from_command_id(event.command_id()), Some(event));
        }
        assert_eq!(TrayEvent::from_command_id(0), None);
        assert_eq!(TrayEvent::from_command_id(99), None);
        assert_eq!(TrayEvent::from_command_id(106), None);
    }

    #[test]
    fn anchor_coordinates_are_signed() {
        // マルチモニターで負の座標になる場合。
        let packed = ((-200i32 as u16 as usize) << 16) | (-1200i32 as u16 as usize);
        assert_eq!(signed_low_word(packed), -1200);
        assert_eq!(signed_high_word(packed), -200);
    }
}
