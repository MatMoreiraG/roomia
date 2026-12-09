//! The call approval dialog (#94). A leader's call at a quota ask level waits up to 60 s for the
//! user's answer; this window is the only place it is given. One request at a time, oldest
//! first, with "apply to all pending" when more wait. The queue lives in `state::approvals`.

use std::{path::PathBuf, time::Duration};

use chrono::Utc;
use gpui::{
    AnyElement, Context, FontWeight, ParentElement, SharedString, Styled, Task, div, prelude::*, px,
};
use roomia_core::call_approval::{Answer, Kind};

use super::{
    RoomiaApp,
    widgets::{button, hsla, toggle},
};
use crate::state::approvals;

/// A request waits 60 s, so the dialog reads every second and counts down.
const READ_EVERY: Duration = Duration::from_secs(1);

impl RoomiaApp {
    /// Reads the pending requests of every room in the registry, every second.
    pub(super) fn watch_approvals(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(rooms) = this.read_with(cx, |app, _| app.approval_rooms()) else {
                    break;
                };
                let found = cx
                    .background_executor()
                    .spawn(async move { approvals::read(&rooms, Utc::now()) })
                    .await;
                let alive = this.update(cx, |app, cx| {
                    // A shown request redraws every second for its countdown.
                    let shown = app.approvals.current().is_some();
                    let expired = app.approvals.expire(Utc::now());
                    if app.approvals.set(found) || shown || expired {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(READ_EVERY).await;
            }
        })
    }

    fn approval_rooms(&self) -> Vec<PathBuf> {
        self.shell
            .entries()
            .iter()
            .filter(|entry| entry.exists)
            .map(|entry| entry.room.clone())
            .collect()
    }

    /// Sends the answer to the shown request, or to all pending ones, off the UI thread.
    fn answer_approval(&mut self, answer: Answer, cx: &mut Context<Self>) {
        let targets = self.approvals.targets();
        if targets.is_empty() {
            return;
        }
        self.approvals.answered(&targets);
        cx.notify();
        cx.background_executor()
            .spawn(async move {
                for problem in approvals::answer(&targets, answer) {
                    eprintln!("call approval: {problem}");
                }
            })
            .detach();
    }

    fn toggle_apply_to_all(&mut self, cx: &mut Context<Self>) {
        self.approvals.apply_to_all = !self.approvals.apply_to_all;
        cx.notify();
    }

    /// The dialog, drawn over the window while a request waits.
    pub(super) fn approval_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.approvals.current()?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let request = &pending.request;
        let left = request.seconds_left(Utc::now());
        let who = format!(
            "The leader in {} wants to launch agent {}.",
            self.room_name(&pending.room),
            pending.agent
        );
        let why = match (request.kind, pending.percent()) {
            (Kind::QuotaAsk, Some(percent)) => format!(
                "This uses account {} at {percent}, past its quota ask level.",
                pending.account
            ),
            (Kind::QuotaAsk, None) => format!(
                "This uses account {} past its quota ask level.",
                pending.account
            ),
            (Kind::Role, _) => format!(
                "It asks for the {} role, above this agent's highest role.",
                request.role.as_deref().unwrap_or("unknown")
            ),
            (Kind::CallDefault, _) => format!(
                "This overrides account {}'s default model or effort.",
                pending.account
            ),
            (Kind::Other, _) => format!("This uses account {}.", pending.account),
        };
        let others = self.approvals.count().saturating_sub(1);
        let mono = |text: String| {
            div()
                .font(self.fonts.mono.clone())
                .text_size(px(s.text_small))
                .text_color(hsla(c.text))
                .child(text)
        };
        let all_label: SharedString =
            format!("Apply to all pending ({})", self.approvals.count()).into();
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
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child("Approve this call?"),
            )
            .child(who)
            .child(why)
            .child(mono(request.detail.clone()))
            .when_some(request.reason.clone(), |el, reason| {
                el.child(
                    div()
                        .text_size(px(s.text_label))
                        .text_color(hsla(c.text))
                        .child(reason),
                )
            })
            .when(!request.task.is_empty(), |el| {
                el.child(mono(request.task.clone()))
            })
            .child(if request.kind == Kind::CallDefault {
                format!("{left} s left. With no answer the call is approved automatically.")
            } else {
                format!("{left} s left. With no answer the call is refused.")
            })
            .when(others > 0, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .child(
                            toggle(theme, "approval-apply-all", self.approvals.apply_to_all)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.toggle_apply_to_all(cx)),
                                ),
                        )
                        .child(all_label),
                )
            })
            .child(
                div()
                    .pt(px(s.small))
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap(px(s.pad_small))
                    .child(button(theme, "approval-deny", "Deny", false).on_click(
                        cx.listener(|this, _, _, cx| this.answer_approval(Answer::Deny, cx)),
                    ))
                    .child(button(theme, "approval-approve", "Approve", true).on_click(
                        cx.listener(|this, _, _, cx| this.answer_approval(Answer::Approve, cx)),
                    )),
            );
        Some(
            div()
                .id("call-approval")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(c.shadow))
                // Keep clicks and scrolls from reaching the window under the dialog.
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }
}
