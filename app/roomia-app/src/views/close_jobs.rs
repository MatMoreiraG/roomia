//! Closing the window while jobs run: a dialog asks whether to cancel them, leave them running or
//! stay. Which rooms count and which jobs get cancelled is decided in `state::closing`.

use gpui::{
    AnyElement, Context, FontWeight, KeyDownEvent, MouseButton, ParentElement, Styled, Window, div,
    prelude::*, px,
};

use super::{
    RoomiaApp,
    terminal::Closing,
    widgets::{button, hsla},
};
use crate::state::{Details, closing, settings::secs};

/// User-facing strings for the Close jobs dialog, routed through `roomia_i18n::t`.
mod text {
    use roomia_i18n::t;

    pub fn title_cancelling() -> &'static str {
        t("close_jobs.title_cancelling", "Cancelling the jobs...")
    }
    pub fn title() -> &'static str {
        t("close_jobs.title", "Jobs are running")
    }
    pub fn prompt() -> &'static str {
        t(
            "close_jobs.prompt",
            "Jobs are running. Cancel them and close, or leave them running and close?",
        )
    }
    pub fn leader_one() -> &'static str {
        t(
            "close_jobs.leader_one",
            "The leader running in this window ends either way.",
        )
    }
    pub fn leader_many(count: usize) -> String {
        t(
            "close_jobs.leader_many",
            "The {count} leaders running in this window end either way.",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn stay() -> &'static str {
        t("close_jobs.stay", "Stay")
    }
    pub fn leave() -> &'static str {
        t("close_jobs.leave", "Leave running and close")
    }
    pub fn cancel() -> &'static str {
        t("close_jobs.cancel", "Cancel jobs and close")
    }
}

impl RoomiaApp {
    /// When any room the app knows has running, waiting or queued jobs, show the dialog and
    /// return true; the window stays open until the user picks.
    pub(super) fn ask_about_jobs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // `close.confirm_running = false`: close without asking; the jobs keep running.
        if !self.settings.close.confirm_running {
            return false;
        }
        let selected = match (self.shell.selected(), self.shell.details()) {
            (Some(room), Some(Details::Ready(details))) => Some((room, details.as_ref())),
            _ => None,
        };
        let rooms = closing::rooms_with_jobs(self.shell.entries(), selected);
        if rooms.is_empty() {
            return false;
        }
        self.close_rooms = rooms;
        self.closing = Closing::AskingJobs;
        self.dropdown.close();
        // Escape reaches the dialog, not a terminal under it.
        self.close_focus.focus(window, cx);
        cx.notify();
        true
    }

    fn stay_open(&mut self, cx: &mut Context<Self>) {
        if self.closing == Closing::AskingJobs {
            self.closing = Closing::Open;
            self.close_rooms.clear();
            self.focus_pending = true;
            cx.notify();
        }
    }

    /// Cancel every running, waiting or queued job of the rooms off the UI thread, wait a short
    /// while for them to stop, then close (ending this window's leaders as a close does).
    fn cancel_jobs_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closing = Closing::CancellingJobs;
        cx.notify();
        let rooms = std::mem::take(&mut self.close_rooms);
        let roomia = self.roomia.clone();
        let wait = secs(self.settings.close.cancel_wait_s);
        let cancel_timeout = secs(self.settings.jobs.cancel_timeout_s);
        cx.spawn_in(window, async move |this, cx| {
            let problems = cx
                .background_executor()
                .spawn(async move { closing::cancel_all(roomia, &rooms, wait, cancel_timeout) })
                .await;
            for problem in problems {
                eprintln!("cancelling jobs at close: {problem}");
            }
            let _ = this.update_in(cx, |this, window, cx| this.end_and_close(window, cx));
        })
        .detach();
    }

    /// Jobs keep running: their runners are not part of any leader's process tree.
    fn leave_jobs_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_rooms.clear();
        self.end_and_close(window, cx);
    }

    /// The jobs dialog, drawn over the window.
    pub(super) fn jobs_closing_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let cancelling = self.closing == Closing::CancellingJobs;
        let leaders = self.live_count();
        let title = if cancelling {
            text::title_cancelling()
        } else {
            text::title()
        };
        let mut rooms: Vec<String> = self
            .close_rooms
            .iter()
            .map(|room| self.room_name(room))
            .collect();
        rooms.sort();
        let card = div()
            .w(px(s.sidebar_width * 1.8))
            .p(px(s.pad + s.small))
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    gpui::BoxShadow::new(px(0.), px(theme.card.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(theme.card.shadow_blur)),
                ])
            })
            .text_size(px(s.text_label))
            .text_color(hsla(c.muted))
            // A click on the card is not a click outside it.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(title),
            )
            .child(text::prompt())
            .children(rooms.into_iter().map(|room| {
                div()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(room)
            }))
            .when(leaders > 0, |el| {
                el.child(if leaders == 1 {
                    text::leader_one().to_owned()
                } else {
                    text::leader_many(leaders)
                })
            })
            .when(!cancelling, |el| {
                el.child(
                    div()
                        .pt(px(s.small))
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .gap(px(s.pad_small))
                        .child(
                            button(theme, "close-jobs-stay", text::stay(), false)
                                .on_click(cx.listener(|this, _, _, cx| this.stay_open(cx))),
                        )
                        .child(
                            button(theme, "close-jobs-leave", text::leave(), false).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.leave_jobs_and_close(window, cx)
                                }),
                            ),
                        )
                        .child(
                            button(theme, "close-jobs-cancel", text::cancel(), true).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.cancel_jobs_and_close(window, cx)
                                }),
                            ),
                        ),
                )
            });
        Some(
            div()
                .id("closing-jobs")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(c.shadow))
                .track_focus(&self.close_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.stay_open(cx);
                    }
                }))
                // A click outside the card means Stay.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.stay_open(cx)),
                )
                // Keep clicks and scrolls from reaching the window under the dialog.
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }
}
