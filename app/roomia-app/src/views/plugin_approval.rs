//! A modal for a single broker approval request.

use std::{sync::Arc, time::Duration};

use gpui::{
    App, Bounds, Context, FocusHandle, FontWeight, KeyDownEvent, TitlebarOptions, Window,
    WindowBounds, WindowHandle, WindowKind, WindowOptions, div, prelude::*, px, size,
};

use super::widgets::{Fonts, button, hsla};
use crate::{
    state::plugin_approval::{Answer, Request},
    theme::Theme,
};

/// Reads a button's text in the current language.
type Label = fn() -> &'static str;

const CHOICES: [(Answer, Label); 3] = [
    (Answer::AllowOnce, text::allow_once),
    (Answer::Deny, text::deny),
    (Answer::AllowForSession, text::allow_for_session),
];

pub(super) struct ApprovalDialog {
    request: Option<Request>,
    theme: Arc<Theme>,
    fonts: Fonts,
    focus: [FocusHandle; 3],
    seconds: u64,
}

impl ApprovalDialog {
    pub(super) fn open(
        request: Request,
        theme: Arc<Theme>,
        fonts: Fonts,
        cx: &mut App,
    ) -> gpui::Task<anyhow::Result<WindowHandle<Self>>> {
        let s = &theme.sizes;
        let bounds = Bounds::centered(None, size(px(s.dialog_width), px(s.dialog_height)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(text::title().into()),
                    ..Default::default()
                }),
                kind: WindowKind::Dialog,
                is_minimizable: false,
                ..Default::default()
            },
            move |window, cx| {
                let dialog = cx.new(|cx| {
                    let focus = std::array::from_fn(|index| {
                        cx.focus_handle().tab_stop(true).tab_index(index as isize)
                    });
                    focus[1].focus(window, cx);
                    let seconds = seconds_left(request.remaining());
                    Self::count_down(window, cx);
                    Self {
                        request: Some(request),
                        theme,
                        fonts,
                        focus,
                        seconds,
                    }
                });
                let weak = dialog.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    let _ = weak.update(cx, |dialog, _| dialog.answer(Answer::Deny));
                    true
                });
                dialog
            },
        )
    }

    fn count_down(window: &Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(Some(delay)) = this.update_in(cx, |dialog, window, cx| {
                    let remaining = dialog.request.as_ref()?.remaining();
                    if remaining.is_zero() {
                        dialog.answer(Answer::Deny);
                        window.remove_window();
                        return None;
                    }
                    let seconds = seconds_left(remaining);
                    if dialog.seconds != seconds {
                        dialog.seconds = seconds;
                        cx.notify();
                    }
                    Some(remaining - Duration::from_secs(seconds - 1))
                }) else {
                    break;
                };
                cx.background_executor().timer(delay).await;
            }
        })
        .detach();
    }

    pub(super) fn dismiss(&mut self, answer: Answer, window: &mut Window) {
        self.answer(answer);
        window.remove_window();
    }

    fn answer(&mut self, answer: Answer) {
        if let Some(request) = self.request.take() {
            request.answer(answer);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => self.dismiss(Answer::Deny, window),
            "tab" if event.keystroke.modifiers.shift => window.focus_prev(cx),
            "tab" => window.focus_next(cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

fn seconds_left(remaining: Duration) -> u64 {
    remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)
}

impl Render for ApprovalDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .id("plugin-approval-dialog")
            .size_full()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .p(px(s.pad))
            .bg(hsla(c.card_base))
            .font(self.fonts.ui.clone())
            .text_size(px(s.text))
            .text_color(hsla(c.text))
            .on_key_down(cx.listener(Self::key_down))
            .when_some(self.request.as_ref(), |root, request| {
                root.child(
                    div()
                        .id("plugin-approval-details")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(s.pad_small))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(s.text_title))
                                        .child(request.plugin_name.clone()),
                                )
                                .child(
                                    div()
                                        .text_color(hsla(c.muted))
                                        .child(request.plugin_id.clone()),
                                )
                                .child(text::permission(&request.permission))
                                .child(request.summary.clone()),
                        ),
                )
                .child(text::seconds_left(self.seconds))
                .child(
                    div().flex().flex_wrap().gap(px(s.small)).children(
                        CHOICES
                            .into_iter()
                            .enumerate()
                            .map(|(index, (answer, label))| {
                                let focus = &self.focus[index];
                                button(theme, ("plugin-approval-answer", index), label(), false)
                                    .track_focus(focus)
                                    .when(focus.is_focused(window), |el| {
                                        el.border_color(hsla(c.accent))
                                    })
                                    .on_click(cx.listener(move |dialog, _, window, _| {
                                        dialog.dismiss(answer, window);
                                    }))
                            }),
                    ),
                )
            })
    }
}

mod text {
    use roomia_i18n::t;

    pub fn allow_once() -> &'static str {
        t("plugin_approval.allow_once", "Allow once")
    }

    pub fn deny() -> &'static str {
        t("plugin_approval.deny", "Deny")
    }

    pub fn allow_for_session() -> &'static str {
        t(
            "plugin_approval.allow_for_session",
            "Allow for this session",
        )
    }

    pub fn title() -> &'static str {
        t("plugin_approval.title", "Plugin approval")
    }

    pub fn permission(permission: &str) -> String {
        t("plugin_approval.permission", "Permission: {permission}")
            .replace("{permission}", permission)
    }

    pub fn seconds_left(seconds: u64) -> String {
        t("plugin_approval.seconds_left", "{seconds} s left")
            .replace("{seconds}", &seconds.to_string())
    }
}
