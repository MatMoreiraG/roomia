//! Guest edits belong to a request, even when several share a discussion turn.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    Context, Div, ListHorizontalSizingBehavior, SharedString, div, prelude::*, px, relative,
    uniform_list,
};
use roomia_core::meeting::{Approval, Meeting, edits::EditRequest};
use roomia_i18n::t;

use super::{RoomiaApp, Tab, conversation::guest_name};
use crate::{
    state::job_read::{self, GuestCommand, GuestDiff},
    views::{hsla, widgets::button},
};

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) struct Key {
    pub(super) room: PathBuf,
    meeting: String,
    request: String,
}

impl Key {
    fn new(room: &Path, meeting: &Meeting, edit: &EditRequest) -> Self {
        Self {
            room: room.to_owned(),
            meeting: meeting.id().to_owned(),
            request: edit.id.clone(),
        }
    }
}

pub(super) enum State {
    Busy,
    Checked,
    Ready(Arc<GuestDiff>),
    Failed(String),
}

impl RoomiaApp {
    /// Reconcile interrupted saves once on returning to a meeting. Never open a
    /// diff (or issue a receipt) just because the meeting is visible.
    pub(super) fn recover_guest_edits(&mut self, room: &Path, cx: &mut Context<Self>) {
        let Some(meeting) = self
            .meetings
            .tab(room)
            .and_then(|tab| tab.selected_meeting())
        else {
            return;
        };
        let pending: Vec<_> = meeting
            .edit_requests()
            .iter()
            .filter(|edit| {
                edit.review
                    .as_ref()
                    .is_some_and(|r| r.approval == Approval::Pending)
            })
            .map(|edit| Key::new(room, meeting, edit))
            .filter(|key| !self.meetings.edits.contains_key(key))
            .collect();
        for key in pending {
            self.run_guest_edit(key, GuestCommand::Recover, cx);
        }
    }

    fn run_guest_edit(&mut self, key: Key, command: GuestCommand, cx: &mut Context<Self>) {
        if matches!(self.meetings.edits.get(&key), Some(State::Busy)) {
            return;
        }
        self.meetings.edits.insert(key.clone(), State::Busy);
        let target = key.clone();
        cx.spawn(async move |this, cx| {
            let state = cx.background_executor().spawn(async move {
                let failure = match &command {
                    GuestCommand::Open => t("meeting.edit_unavailable", "Guest diff unavailable."),
                    GuestCommand::Recover => t("meeting.edit_recovery_failed", "Could not restore the guest edit decision."),
                    GuestCommand::Answer { .. } => t("meeting.edit_answer_failed", "Could not confirm the decision. Check the revision and reopen the diff."),
                };
                match job_read::guest_edit(&target.room, &target.meeting, &target.request, command) {
                    Ok(Some(diff)) => State::Ready(Arc::new(diff)),
                    Ok(None) => State::Checked,
                    Err(error) => State::Failed(format!("{failure} {error:#}")),
                }
            }).await;
            let _ = this.update(cx, |this, cx| {
                if this.meetings.is_open(&key.room) {
                    this.meetings.edits.insert(key.clone(), state);
                    this.refresh_planning(&key.room, cx);
                } else {
                    this.meetings.edits.remove(&key);
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    /// Shared by live discussion and saved meetings.
    pub(super) fn guest_edits(
        &self,
        room: &Path,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let tab = self.meetings.tab(room)?;
        let meeting = tab.selected_meeting()?;
        let mut cards = div()
            .id(SharedString::from(format!(
                "meeting-edits-{}-{}",
                room.display(),
                meeting.id()
            )))
            .flex_none()
            .max_h(relative(0.48))
            .overflow_y_scroll()
            .text_size(px(self.theme.sizes.text_small))
            .text_color(hsla(self.theme.colors.text));
        let mut any = false;
        for edit in meeting.edit_requests() {
            let Some(job) = edit.job.clone() else {
                continue;
            };
            any = true;
            let key = Key::new(room, meeting, edit);
            let path = room.to_owned();
            let agent = meeting
                .setup()
                .guests
                .iter()
                .find(|g| g.seat == edit.seat)
                .map(|g| g.runs_on.account.as_str())
                .unwrap_or_default();
            let label = t("meeting.edit_guest", "{guest} · {agent} · Turn {turn}")
                .replace("{turn}", &edit.turn.to_string())
                .replace("{agent}", agent)
                .replace("{guest}", &guest_name(meeting, edit.seat));
            let link = button(
                &self.theme,
                "edit-job",
                t("meeting.edit_job", "Job {id}").replace("{id}", &job),
                false,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.shell.selected() != Some(path.as_path()) {
                    this.select_room(path.clone(), Tab::Jobs, cx);
                }
                if this.shell.selected() == Some(path.as_path()) {
                    this.open_queued_job(&job, cx);
                }
            }));
            let mut card = div()
                .id(SharedString::from(edit.id.clone()))
                .p(px(8.))
                .border_t_1()
                .border_color(hsla(self.theme.colors.line))
                .child(label)
                .child(edit.access.edit.join("\n"));
            if let Some(revision) = &edit.review {
                card = card.child(format!(
                    "{} → {} · {}",
                    revision.base, revision.commit, revision.requested
                ));
            }
            let mut actions = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(link);
            let state = self.meetings.edits.get(&key);
            match edit.review.as_ref().map(|r| r.approval) {
                Some(Approval::Approved) => {
                    actions = actions.child(t("meeting.edit_approved", "Approved"))
                }
                Some(Approval::Rejected) => {
                    actions = actions.child(t("meeting.edit_rejected", "Rejected"))
                }
                _ if matches!(state, Some(State::Busy))
                    || (tab.is_loading()
                        && matches!(state, Some(State::Ready(diff)) if diff.shown.request() != edit)) =>
                {
                    actions = actions.child(t("meeting.edit_busy", "Checking guest edit…"))
                }
                _ => {
                    if let Some(State::Ready(diff)) = state
                        && diff.shown.request() == edit
                    {
                        card = card.child(self.guest_diff(diff.clone()));
                        let close = key.clone();
                        actions = actions.child(
                            button(
                                &self.theme,
                                "edit-close",
                                t("meeting.edit_close", "Close diff"),
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if matches!(
                                        this.meetings.edits.get(&close),
                                        Some(State::Ready(_))
                                    ) {
                                        this.meetings.edits.insert(close.clone(), State::Checked);
                                        cx.notify();
                                    }
                                },
                            )),
                        );
                        for (approve, label) in [
                            (true, t("meeting.edit_approve", "Approve")),
                            (false, t("meeting.edit_reject", "Reject")),
                        ] {
                            let target = key.clone();
                            let diff = diff.clone();
                            actions = actions.child(button(&self.theme, if approve {"edit-approve"} else {"edit-reject"}, label, approve)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if matches!(this.meetings.edits.get(&target), Some(State::Ready(current)) if Arc::ptr_eq(current, &diff)) {
                                        this.run_guest_edit(target.clone(), GuestCommand::Answer {diff: diff.clone(), approve, binary: this.roomia.clone()}, cx);
                                    }
                                })));
                        }
                    } else {
                        let error = match state {
                            Some(State::Failed(error)) => Some(error.as_str()),
                            Some(State::Ready(_)) => Some(t(
                                "meeting.edit_stale",
                                "The guest edit or its revision changed. Read the diff again.",
                            )),
                            _ => None,
                        };
                        if let Some(error) = error {
                            card = card.child(
                                div()
                                    .text_color(hsla(self.theme.colors.bad))
                                    .child(error.to_owned()),
                            );
                            if edit.review.is_some() {
                                let target = key.clone();
                                actions = actions.child(
                                    button(
                                        &self.theme,
                                        "edit-recover",
                                        t("meeting.edit_recover", "Check saved decision"),
                                        false,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.run_guest_edit(
                                                target.clone(),
                                                GuestCommand::Recover,
                                                cx,
                                            )
                                        },
                                    )),
                                );
                            }
                        }
                        actions = actions.child(
                            button(
                                &self.theme,
                                "edit-open",
                                t("meeting.edit_open", "Open diff"),
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.run_guest_edit(key.clone(), GuestCommand::Open, cx)
                                },
                            )),
                        );
                    }
                }
            }
            cards = cards.child(card.child(actions));
        }
        any.then_some(cards)
    }

    fn guest_diff(&self, diff: Arc<GuestDiff>) -> Div {
        let c = self.theme.colors.clone();
        let longest = diff.longest;
        let list = uniform_list("guest-diff", diff.lines.len(), move |range, _, _| {
            range
                .map(|index| {
                    let line = &diff.lines[index];
                    let color = match line.as_bytes().first() {
                        Some(b'+') => c.good,
                        Some(b'-') => c.bad,
                        Some(b'@') => c.accent_2,
                        _ => c.text,
                    };
                    div()
                        .h(px(20.))
                        .whitespace_nowrap()
                        .text_color(hsla(color))
                        .child(line.clone())
                })
                .collect()
        })
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .with_width_from_item(Some(longest))
        .size_full();
        div()
            .h(px(200.))
            .font(self.fonts.mono.clone())
            .line_height(px(20.))
            .child(list)
    }
}
