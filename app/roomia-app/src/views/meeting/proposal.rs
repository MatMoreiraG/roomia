//! "Let leader choose" on the Planning setup page (plan row M12).
//!
//! The draft is saved, `roomia meeting request-proposal` stores the request for the running
//! leader (and sends it to a Codex one), the app puts it in the mail of a Claude one (without a
//! mail channel it types it in), and the meeting file is watched until the leader's guests are on
//! it. Nothing here starts a meeting.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use chrono::Utc;
use gpui::{
    AnyElement, Context, Div, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Task, div, prelude::FluentBuilder, px,
};
use roomia_core::{
    adapter::capture,
    leader_input::{self, Store},
    leader_mail,
    meeting::{Meeting, Status, slots::Rooms},
};

use super::{
    super::{
        RoomiaApp, hsla,
        widgets::{button, wrapped_tip},
    },
    setup::{Glyph, glyph, spinner},
};
use crate::state::{leader_chat::CHAT_PROGRAM, meeting::SetupDraft};

/// How often a pending request and its meeting are read.
const POLL: Duration = Duration::from_secs(1);
/// How long `roomia meeting request-proposal` may run.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Where one slot's request stands. A slot with no request, or an answered one, has no [`Run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProposalState {
    Sending,
    Waiting,
    /// The request may have reached the leader, so an answer can still arrive.
    Unconfirmed(String),
    /// The request was not sent.
    Unavailable(String),
    Failed(String),
}

impl ProposalState {
    /// Whether an answer can still replace the guests, so hand edits wait.
    pub(super) fn pending(&self) -> bool {
        matches!(self, Self::Sending | Self::Waiting | Self::Unconfirmed(_))
    }
}

pub(super) struct Run {
    state: ProposalState,
    /// The stored request, once there is one.
    request: Option<String>,
    task: Option<Task<()>>,
}

/// What the meeting and its request say now.
enum Seen {
    Answered(Box<(Meeting, Rooms)>),
    Request(leader_input::State),
}

fn id_prefix(meeting: &str) -> String {
    format!("proposal.{meeting}.")
}

/// Writes `draft` as a draft left to the leader, and returns it with the rooms that hold it.
fn save(room: &Path, slot: &str, draft: &SetupDraft) -> Result<(Meeting, Rooms), String> {
    let now = Utc::now();
    let error = |error: anyhow::Error| format!("{error:#}");
    let title = if draft.title.trim().is_empty() {
        slot
    } else {
        &draft.title
    };
    let (id, created) = match &draft.meeting_id {
        Some(id) => (id.clone(), false),
        None => {
            let meeting = Meeting::create(room, title, &draft.topic, now).map_err(error)?;
            (meeting.id().to_owned(), true)
        }
    };
    let mut setup = draft.to_setup();
    setup.leader_chooses = true;
    let saved = Meeting::update(room, &id, now, |meeting| {
        meeting.reopen()?;
        meeting.set_subject(title, &draft.topic)?;
        meeting.select_slot(slot)?;
        if let Some(leader) = draft.leader.clone() {
            meeting.set_leader(leader)?;
        }
        meeting.set_setup(setup)
    });
    match saved {
        Ok((meeting, ())) => Ok((meeting, Rooms::load(room).map_err(error)?)),
        Err(failed) => {
            if created && let Ok(path) = Meeting::path(room, &id) {
                // A leftover empty draft is harmless; the save error is what matters.
                let _ = std::fs::remove_file(path);
            }
            Err(error(failed))
        }
    }
}

/// Has the CLI store a new request for `meeting` and returns it.
fn ask(roomia: &Path, room: &Path, meeting: &str) -> Result<leader_input::Request, String> {
    let store = Store::new(room);
    let prefix = id_prefix(meeting);
    let requests = || store.requests().map_err(|error| error.to_string());
    // The CLI keeps an open request for an unchanged draft; asking again means a new one.
    for old in requests()? {
        if old.id.starts_with(&prefix)
            && !old.dismissed
            && old.state != leader_input::State::Sending
        {
            store
                .dismiss(&old.id, Utc::now())
                .map_err(|error| error.to_string())?;
        }
    }
    let binary = std::path::absolute(roomia).map_err(|error| error.to_string())?;
    let mut command = Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["meeting", "request-proposal", meeting]);
    capture(command, COMMAND_TIMEOUT)
        .map_err(|error| format!("{error:#}"))?
        .ensure_success("roomia")
        .map_err(|error| error.to_string())?;
    requests()?
        .into_iter()
        .rfind(|request| request.id.starts_with(&prefix) && !request.dismissed)
        .ok_or_else(|| words::request_missing().to_owned())
}

fn look(room: &Path, meeting: &str, request: &str) -> Result<Seen, String> {
    let error = |error: anyhow::Error| format!("{error:#}");
    let store = Store::new(room);
    // A failed expiry is retried at the next poll; reading below reports a broken store.
    let _ = store.expire(Utc::now());
    let loaded = Meeting::load(room, meeting).map_err(error)?;
    match loaded.status() {
        Status::Proposed => {
            let rooms = Rooms::load(room).map_err(error)?;
            Ok(Seen::Answered(Box::new((loaded, rooms))))
        }
        Status::Draft => store
            .requests()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|stored| stored.id == request && !stored.dismissed)
            .map(|stored| Seen::Request(stored.state))
            .ok_or_else(|| words::request_missing().to_owned()),
        _ => Err(words::draft_changed().to_owned()),
    }
}

fn dismiss(room: &Path, request: &str) {
    // A request being sent cannot be withdrawn; its answer only fills the draft.
    let _ = Store::new(room).dismiss(request, Utc::now());
}

impl RoomiaApp {
    fn proposal_run(&self, room: &Path, slot: &str) -> Option<&Run> {
        self.meetings
            .proposals
            .get(&(room.to_owned(), slot.to_owned()))
    }

    pub(super) fn proposal_pending(&self, room: &Path, slot: &str) -> bool {
        self.proposal_run(room, slot)
            .is_some_and(|run| run.state.pending())
    }

    fn set_proposal_state(
        &mut self,
        key: &(PathBuf, String),
        state: ProposalState,
        cx: &mut Context<Self>,
    ) {
        if let Some(run) = self.meetings.proposals.get_mut(key)
            && run.state != state
        {
            run.state = state;
            cx.notify();
        }
    }

    /// The leader program that can be asked, or why none can.
    fn proposal_leader(&self, room: &Path) -> Result<String, String> {
        let pane = self
            .leaders
            .get(room)
            .filter(|pane| pane.live())
            .ok_or_else(|| words::no_leader().to_owned())?;
        match pane.program.as_str() {
            CHAT_PROGRAM if self.claude_target(room).is_none() => {
                Err(words::not_ready().to_owned())
            }
            CHAT_PROGRAM | "codex" => Ok(pane.program.clone()),
            program => Err(words::unsupported(program)),
        }
    }

    fn request_proposal(&mut self, room: &Path, slot: &str, cx: &mut Context<Self>) {
        let key = (room.to_owned(), slot.to_owned());
        if self.proposal_pending(room, slot) {
            return;
        }
        let Some(draft) = self.meetings.tab(room).and_then(|t| t.draft(slot)).cloned() else {
            return;
        };
        if draft.topic.trim().is_empty() {
            return;
        }
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            ui.open_menu = None;
            ui.topic_focused = false;
            ui.instructions = None;
        }
        self.meetings.dismiss_start_error(room);
        let ready = self
            .proposal_leader(room)
            .and_then(|program| Ok((program, self.roomia.clone()?)));
        let (program, roomia) = match ready {
            Ok(ready) => ready,
            Err(reason) => {
                let run = Run {
                    state: ProposalState::Unavailable(reason),
                    request: None,
                    task: None,
                };
                self.meetings.proposals.insert(key, run);
                cx.notify();
                return;
            }
        };
        if let Some(tab) = self.meetings.tab_mut(room) {
            tab.invalidate_refresh();
        }

        let task_key = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let key = task_key;
            let (room, slot) = key.clone();
            let saved = cx
                .background_executor()
                .spawn({
                    let (room, slot) = key.clone();
                    async move { save(&room, &slot, &draft) }
                })
                .await;
            let (meeting, rooms) = match saved {
                Ok(saved) => saved,
                Err(reason) => {
                    let _ = this.update(cx, |app, cx| {
                        app.set_proposal_state(&key, ProposalState::Failed(reason), cx);
                    });
                    return;
                }
            };
            let id = meeting.id().to_owned();
            let updated = this.update(cx, |app, cx| {
                if let Some(tab) = app.meetings.tab_mut(&room) {
                    if let Some(draft) = tab.draft_mut(&slot) {
                        draft.set_leader_chooses(true);
                        draft.mark_saved(&meeting);
                    }
                    if let Some(token) = tab.begin_refresh() {
                        tab.apply_refresh(token, Ok(rooms));
                    }
                }
                cx.notify();
            });
            if updated.is_err() {
                return;
            }

            let asked = cx
                .background_executor()
                .spawn({
                    let (room, id) = (room.clone(), id.clone());
                    async move { ask(&roomia, &room, &id) }
                })
                .await;
            let request = match asked {
                Ok(request) => request,
                Err(reason) => {
                    let _ = this.update(cx, |app, cx| {
                        app.set_proposal_state(&key, ProposalState::Unavailable(reason), cx);
                    });
                    return;
                }
            };
            let delivery = this.update(cx, |app, cx| {
                if let Some(run) = app.meetings.proposals.get_mut(&key) {
                    run.request = Some(request.id.clone());
                    cx.notify();
                }
                if program != CHAT_PROGRAM || request.state != leader_input::State::Queued {
                    return Ok(None);
                }
                match app.claude_mail_target(&room) {
                    Some(target) => Ok(Some(target)),
                    None => app.deliver_to_claude(&room, &request.id, cx).map(|()| None),
                }
            });
            let delivery = match delivery {
                Ok(Ok(Some(target))) => {
                    let (room, request) = (room.clone(), request.id.clone());
                    let posted = cx
                        .background_executor()
                        .spawn(async move { leader_mail::post_meeting(&room, &request, &target) })
                        .await;
                    Ok(posted.map(drop).map_err(|error| error.to_string()))
                }
                Ok(Ok(None)) => Ok(Ok(())),
                Ok(Err(reason)) => Ok(Err(reason.to_owned())),
                Err(gone) => Err(gone),
            };
            match delivery {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => {
                    cx.background_executor()
                        .spawn({
                            let (room, request) = (room.clone(), request.id.clone());
                            async move { dismiss(&room, &request) }
                        })
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        let state = ProposalState::Unavailable(reason);
                        app.set_proposal_state(&key, state, cx);
                    });
                    return;
                }
                Err(_) => return,
            }

            loop {
                cx.background_executor().timer(POLL).await;
                let seen = cx
                    .background_executor()
                    .spawn({
                        let (room, id, request) = (room.clone(), id.clone(), request.id.clone());
                        async move { look(&room, &id, &request) }
                    })
                    .await;
                let going = this.update(cx, |app, cx| app.apply_proposal_seen(&key, seen, cx));
                if !matches!(going, Ok(true)) {
                    return;
                }
            }
        });
        let run = Run {
            state: ProposalState::Sending,
            request: None,
            task: Some(task),
        };
        self.meetings.proposals.insert(key, run);
        cx.notify();
    }

    /// Returns whether to keep watching.
    fn apply_proposal_seen(
        &mut self,
        key: &(PathBuf, String),
        seen: Result<Seen, String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let (room, slot) = key;
        let state = match seen {
            Ok(Seen::Answered(answer)) => {
                let (meeting, rooms) = *answer;
                if let Some(tab) = self.meetings.tab_mut(room) {
                    tab.invalidate_refresh();
                    if let Some(draft) = tab.draft_mut(slot) {
                        draft.apply_proposal(meeting.id(), meeting.setup().guests.clone());
                    }
                    if let Some(token) = tab.begin_refresh() {
                        tab.apply_refresh(token, Ok(rooms));
                    }
                }
                // This is called by the run's own task, which must not be dropped here.
                if let Some(task) = self.meetings.proposals.remove(key).and_then(|run| run.task) {
                    task.detach();
                }
                cx.notify();
                return false;
            }
            Ok(Seen::Request(state)) => match state {
                leader_input::State::Queued | leader_input::State::Sending => {
                    ProposalState::Sending
                }
                leader_input::State::Acknowledged => ProposalState::Waiting,
                leader_input::State::Ambiguous { reason } => ProposalState::Unconfirmed(reason),
                leader_input::State::Unavailable { reason } => ProposalState::Unavailable(reason),
            },
            Err(reason) => ProposalState::Failed(reason),
        };
        let state = if state.pending() && !self.leaders.get(room).is_some_and(|pane| pane.live()) {
            ProposalState::Failed(words::leader_stopped().to_owned())
        } else {
            state
        };
        let going = state.pending();
        self.set_proposal_state(key, state, cx);
        going
    }

    /// The person stops waiting and goes on by hand.
    fn cancel_proposal(&mut self, room: &Path, slot: &str, cx: &mut Context<Self>) {
        let key = (room.to_owned(), slot.to_owned());
        if let Some(request) = self
            .meetings
            .proposals
            .remove(&key)
            .and_then(|run| run.request)
        {
            let room = room.to_owned();
            cx.background_executor()
                .spawn(async move { dismiss(&room, &request) })
                .detach();
        }
        cx.notify();
    }

    /// The "Let leader choose" button of the guest list header.
    pub(super) fn proposal_button(
        &self,
        room: &Path,
        slot: &str,
        draft: &SetupDraft,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let pending = self.proposal_pending(room, slot);
        let has_topic = !draft.topic.trim().is_empty();
        let enabled = has_topic && !pending;
        let room_ask = room.to_owned();
        let slot_ask = slot.to_owned();
        div()
            .id(SharedString::from(format!(
                "planning-setup-leader-choose-{}",
                room.display()
            )))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .text_size(px(13.0))
            .text_color(hsla(c.muted))
            .when(!enabled, |el| el.opacity(theme.opacity.disabled))
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(hsla(c.quiet)).text_color(hsla(c.ink)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request_proposal(&room_ask, &slot_ask, cx);
                    }))
            })
            .when(!has_topic, |el| {
                el.tooltip(wrapped_tip(
                    words::needs_topic().into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
            })
            .map(|el| {
                if pending {
                    el.child(spinner(theme, self.motion_frame.clone()))
                } else {
                    el.child(glyph(Glyph::Spark, 15.0, c.highlight))
                }
            })
            .child(if pending {
                words::choosing()
            } else {
                words::let_leader_choose()
            })
            .into_any_element()
    }

    /// The line under the guest list header: how the request stands, or that the leader's guests
    /// wait for review.
    pub(super) fn proposal_status(
        &self,
        room: &Path,
        slot: &str,
        draft: &SetupDraft,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let run = self.proposal_run(room, slot);
        let (text, color) = match run.map(|run| &run.state) {
            None => {
                let ready = draft.leader_chooses
                    && draft.status == Some(Status::Proposed)
                    && !draft.guests.is_empty();
                if !ready {
                    return None;
                }
                (words::ready().to_owned(), c.teal)
            }
            Some(ProposalState::Sending) => (words::sending().to_owned(), c.faint),
            Some(ProposalState::Waiting) => (words::waiting().to_owned(), c.faint),
            Some(ProposalState::Unconfirmed(reason)) => (words::unconfirmed(reason), c.warn),
            Some(ProposalState::Unavailable(reason)) => (words::unavailable(reason), c.warn),
            Some(ProposalState::Failed(reason)) => (words::failed(reason), c.bad),
        };
        let cancel = run
            .filter(|run| run.state.pending() && run.request.is_some())
            .map(|_| {
                let room_cancel = room.to_owned();
                let slot_cancel = slot.to_owned();
                button(
                    theme,
                    SharedString::from(format!("planning-setup-leader-cancel-{}", room.display())),
                    words::cancel(),
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.cancel_proposal(&room_cancel, &slot_cancel, cx);
                }))
            });
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(s.pad_small))
                .text_size(px(12.0))
                .when(run.is_none(), |el| {
                    el.child(glyph(Glyph::Check, 14.0, c.teal))
                })
                .child(div().min_w_0().text_color(hsla(color)).child(text))
                .children(cancel),
        )
    }
}

pub(super) mod words {
    use roomia_i18n::t;

    pub fn cancel() -> &'static str {
        t("meeting.proposal_cancel", "Stop waiting")
    }
    pub fn choosing() -> &'static str {
        t("meeting.proposal_choosing", "Choosing guests…")
    }
    pub fn draft_changed() -> &'static str {
        t(
            "meeting.proposal_draft_changed",
            "The draft changed while the leader was choosing.",
        )
    }
    pub fn failed(reason: &str) -> String {
        t("meeting.proposal_failed", "Leader choice failed: {reason}").replace("{reason}", reason)
    }
    pub fn leader_stopped() -> &'static str {
        t("meeting.proposal_leader_stopped", "The leader stopped.")
    }
    pub fn let_leader_choose() -> &'static str {
        t("meeting.proposal_let_leader_choose", "Let leader choose")
    }
    pub fn needs_topic() -> &'static str {
        t("meeting.proposal_needs_topic", "Enter a topic first.")
    }
    pub fn no_leader() -> &'static str {
        t(
            "meeting.proposal_no_leader",
            "No running leader in this room.",
        )
    }
    pub fn not_ready() -> &'static str {
        t(
            "meeting.proposal_not_ready",
            "The leader session is not ready yet.",
        )
    }
    pub fn ready() -> &'static str {
        t("meeting.proposal_ready", "Ready for review")
    }
    pub fn request_missing() -> &'static str {
        t(
            "meeting.proposal_request_missing",
            "The request to the leader is gone.",
        )
    }
    pub fn sending() -> &'static str {
        t("meeting.proposal_sending", "Sending request to the leader…")
    }
    pub fn start_waits() -> &'static str {
        t(
            "meeting.proposal_start_waits",
            "Waiting for the leader's guests.",
        )
    }
    pub fn unavailable(reason: &str) -> String {
        t(
            "meeting.proposal_unavailable",
            "Leader unavailable: {reason}",
        )
        .replace("{reason}", reason)
    }
    pub fn unconfirmed(reason: &str) -> String {
        t(
            "meeting.proposal_unconfirmed",
            "Delivery unconfirmed, check the leader terminal: {reason}",
        )
        .replace("{reason}", reason)
    }
    pub fn unsupported(program: &str) -> String {
        t(
            "meeting.proposal_unsupported",
            "{program} leaders cannot choose guests yet.",
        )
        .replace("{program}", program)
    }
    pub fn waiting() -> &'static str {
        t(
            "meeting.proposal_waiting",
            "Sent to the leader. Waiting for the guests…",
        )
    }
}
