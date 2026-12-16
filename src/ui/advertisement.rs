//! 起動 3 回目以降に表示する 4KVRC の案内ウィンドウ (GPUI)。
//! 「既に参加しています」から合言葉を入力すると、以後は表示しない。

use std::sync::Arc;

use gpui::{
    App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, KeyBinding, SharedString, TitlebarOptions,
    Window, WindowBounds, WindowHandle, WindowKind, WindowOptions, actions, div, prelude::*, px, rgb, size,
};

use crate::constants::{COMMUNITY_URL, PASSPHRASE, PRODUCT_NAME};
use crate::logger::FileLogger;
use crate::settings::SettingsStore;
use crate::ui::password_input::{self, PasswordInput};

actions!(advertisement, [Confirm, Cancel]);

const KEY_CONTEXT: &str = "AdvertisementWindow";
const FONT_FAMILY: &str = "Yu Gothic UI";

pub fn bind_keys(cx: &mut App) {
    password_input::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("enter", Confirm, Some(KEY_CONTEXT)),
        KeyBinding::new("escape", Cancel, Some(KEY_CONTEXT)),
    ]);
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Page {
    Invitation,
    Passphrase { error: Option<SharedString> },
    Confirmed,
}

pub struct AdvertisementView {
    page: Page,
    focus_handle: FocusHandle,
    passphrase: Entity<PasswordInput>,
    settings: Arc<SettingsStore>,
    logger: Arc<FileLogger>,
}

pub fn open(settings: Arc<SettingsStore>, logger: Arc<FileLogger>, cx: &mut App) -> gpui::Task<anyhow::Result<WindowHandle<AdvertisementView>>> {
    let bounds = Bounds::centered(None, size(px(560.), px(300.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions { title: Some(PRODUCT_NAME.into()), ..Default::default() }),
        focus: true,
        show: true,
        kind: WindowKind::Normal,
        is_resizable: false,
        is_minimizable: false,
        ..Default::default()
    };
    cx.open_window(options, move |window, cx| {
        let view = cx.new(|cx| AdvertisementView {
            page: Page::Invitation,
            focus_handle: cx.focus_handle(),
            passphrase: cx.new(|cx| PasswordInput::new("合言葉", cx)),
            settings,
            logger,
        });
        window.focus(&view.focus_handle(cx), cx);
        window.activate_window();
        view
    })
}

impl AdvertisementView {
    fn join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.open_url(COMMUNITY_URL);
        window.remove_window();
    }

    fn show_passphrase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Passphrase { error: None };
        self.passphrase.update(cx, |input, cx| input.clear(window, cx));
        window.focus(&self.passphrase.focus_handle(cx), cx);
        cx.notify();
    }

    fn verify(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entered = self.passphrase.read(cx).text().to_owned();
        if entered == PASSPHRASE {
            let (_, saved) = self.settings.update(|s| s.suppress_advertisement = true);
            if let Err(error) = saved {
                self.logger.error("設定を保存できませんでした。", Some(&error));
            }
            self.page = Page::Confirmed;
            window.focus(&self.focus_handle, cx);
        } else {
            self.page = Page::Passphrase { error: Some("合言葉が正しくありません。".into()) };
            self.passphrase.update(cx, |input, cx| input.clear(window, cx));
            window.focus(&self.passphrase.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Invitation;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn on_confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        match self.page {
            Page::Passphrase { .. } => self.verify(window, cx),
            Page::Confirmed => window.remove_window(),
            Page::Invitation => {}
        }
    }

    fn on_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        match self.page {
            Page::Passphrase { .. } => self.back(window, cx),
            _ => window.remove_window(),
        }
    }
}

impl Focusable for AdvertisementView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn button(id: &'static str, label: &'static str, primary: bool) -> gpui::Stateful<gpui::Div> {
    let (background, hover, text) =
        if primary { (rgb(0x2563eb), rgb(0x1d4ed8), rgb(0xffffff)) } else { (rgb(0xf3f4f6), rgb(0xe5e7eb), rgb(0x111827)) };
    div()
        .id(id)
        .min_w(px(160.))
        .h(px(40.))
        .px(px(18.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .border_1()
        .border_color(if primary { rgb(0x1d4ed8) } else { rgb(0xd1d5db) })
        .bg(background)
        .text_color(text)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label)
}

impl Render for AdvertisementView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.page {
            Page::Invitation => div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .items_center()
                .child(div().child("この録画ソフトは4K Video Recorder Communityの広告ソフトです"))
                .child(div().child("ぜひ4KVRC Discordで録画活動にご参加ください!"))
                .child(
                    div()
                        .flex()
                        .gap(px(16.))
                        .mt(px(16.))
                        .child(button("join", "参加する", true).on_click(cx.listener(|this, _, window, cx| this.join(window, cx))))
                        .child(
                            button("already", "既に参加しています", false)
                                .on_click(cx.listener(|this, _, window, cx| this.show_passphrase(window, cx))),
                        ),
                ),
            Page::Passphrase { error } => div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .w(px(380.))
                .child(div().child("合言葉を入力してください"))
                .child(self.passphrase.clone())
                .child(
                    div()
                        .h(px(20.))
                        .text_size(px(13.))
                        .text_color(rgb(0xb91c1c))
                        .children(error.clone()),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(12.))
                        .child(
                            button("cancel", "キャンセル", false)
                                .min_w(px(110.))
                                .on_click(cx.listener(|this, _, window, cx| this.back(window, cx))),
                        )
                        .child(
                            button("verify", "確認", true)
                                .min_w(px(110.))
                                .on_click(cx.listener(|this, _, window, cx| this.verify(window, cx))),
                        ),
                ),
            Page::Confirmed => div()
                .flex()
                .flex_col()
                .gap(px(20.))
                .items_center()
                .child(div().child("確認できました。今後この案内は表示されません。"))
                .child(
                    button("close", "閉じる", true)
                        .min_w(px(120.))
                        .on_click(cx.listener(|_, _, window, _| window.remove_window())),
                ),
        };

        div()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_confirm))
            .on_action(cx.listener(Self::on_cancel))
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.))
            .bg(rgb(0xffffff))
            .text_color(rgb(0x111827))
            .font_family(FONT_FAMILY)
            .text_size(px(16.))
            .child(body)
    }
}
