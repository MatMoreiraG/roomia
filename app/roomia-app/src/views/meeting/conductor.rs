//! Conducts running meetings (plan row F08): one task per meeting repeats
//! `roomia meeting conduct-step` and forwards each question to the leader of the room, to its
//! mail when a Claude Code leader has a mail channel.
//!
//! [`Conductors`] lets one task of this app conduct a meeting. Other programs may conduct it
//! too: every step takes the meeting's session lock and claims its question, so no guest speaks
//! twice and no question is sent twice. All progress is in the meeting file, so a conductor that
//! stopped is started again on the same meeting.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use chrono::Utc;
use gpui::{
    AnyElement, AsyncApp, Context, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, div, px,
};
use roomia_core::{
    adapter::capture,
    leader_input::{self, Delivery, Outcome, Store, Target},
    leader_mail,
    meeting::{Actor, Meeting, Status, slots::Rooms},
};
use roomia_platform::lock;
use serde::Deserialize;

use super::{
    super::{RoomiaApp, hsla, widgets::button},
    records::headline,
};
use crate::state::{leader_status::MessageStage, memory_read};

/// How often a waiting conductor looks at the meeting, its question and the leader.
const POLL: Duration = Duration::from_secs(2);
/// How long the leader may take for one decision before the conductor ends the meeting.
const LEADER_WAIT: Duration = Duration::from_secs(30 * 60);
/// How often a running step is checked for its end.
const STEP_TICK: Duration = Duration::from_millis(200);
/// Only a stuck step runs this long. A guest call inside it has its own, shorter limits.
const STEP_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// How often in a row a step may lose the race for the session lock.
const MAX_LOCK_MISSES: u32 = 3;
/// What the CLI says when another conductor has the session lock.
const LOCK_ERROR: &str = "cannot acquire meeting";

/// The workspace room and the meeting id.
type Key = (PathBuf, String);

/// Where the conductor of one meeting stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Conducting,
    /// A question was sent and the leader has not answered yet.
    Waiting,
    /// It goes on by itself once the room has a leader that can be asked.
    NoLeader(String),
    /// The leader may not have this question. An answer can still arrive.
    Unconfirmed(String),
    /// Stopped: another leader session has, or may have, this question.
    Replaced(String),
    /// Stopped: a step could not be launched or failed.
    Failed(String),
}

impl Phase {
    /// Whether a task still conducts the meeting.
    fn active(&self) -> bool {
        !matches!(self, Self::Replaced(_) | Self::Failed(_))
    }
}

/// The conductors of this app by meeting. They outlive the Planning view.
#[derive(Default)]
pub(super) struct Conductors(HashMap<Key, Phase>);

impl Conductors {
    /// Registers a conductor. Returns `false` when the meeting has one, so the caller must not
    /// launch another.
    fn begin(&mut self, key: &Key) -> bool {
        if self.0.get(key).is_some_and(Phase::active) {
            return false;
        }
        self.0.insert(key.clone(), Phase::Conducting);
        true
    }

    /// Returns whether the phase changed.
    fn set(&mut self, key: &Key, phase: Phase) -> bool {
        self.0.insert(key.clone(), phase.clone()) != Some(phase)
    }

    /// The task ended: with the reason it stopped, or `None` when the meeting is over.
    fn finish(&mut self, key: &Key, stopped: Option<Phase>) {
        match stopped {
            Some(phase) => self.0.insert(key.clone(), phase),
            None => self.0.remove(key),
        };
    }

    fn phase(&self, room: &Path, id: &str) -> Option<&Phase> {
        self.0.get(&(room.to_owned(), id.to_owned()))
    }
}

/// What `roomia meeting conduct-step` prints; the fields this app does not need are left out.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Step {
    Progress {},
    Pending {
        request: String,
        /// Present only for the caller that must forward the question.
        text: Option<String>,
    },
    Stopped {},
    Unsupported {
        target: Target,
    },
    Replaced {
        request: String,
    },
}

/// What a wait for the leader's answer sees.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Waiting,
    /// The meeting went on, or the question was withdrawn.
    Moved,
    Unsent,
    Unconfirmed,
}

fn text(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn running(rooms: &Rooms) -> impl Iterator<Item = &Meeting> {
    rooms
        .slots
        .iter()
        .filter_map(|slot| slot.active.as_ref())
        .chain(&rooms.overflow)
        .filter(|meeting| meeting.phase().is_some())
}

/// Whether a wait that began at `since` has reached its limit by `now`.
fn waited_out(since: Instant, now: Instant) -> bool {
    now.duration_since(since) >= LEADER_WAIT
}

/// Ends a running meeting at its current position, as the person's End does.
fn end_incomplete(room: &Path, id: &str) -> Result<(), String> {
    let now = Utc::now();
    Meeting::update(room, id, now, |meeting| {
        if meeting.status() == Status::Running {
            meeting.conclude_rounds(Actor::Person, now)?;
        }
        Ok(())
    })
    .map(drop)
    .map_err(text)
}

/// The last event of a running meeting, 0 without one. `None` when the meeting is over.
fn last_event(room: &Path, id: &str) -> Result<Option<u64>, String> {
    let meeting = Meeting::load(room, id).map_err(text)?;
    Ok(meeting
        .phase()
        .map(|_| meeting.events().last().map_or(0, |event| event.sequence)))
}

/// Whether a step, here or in another program, holds the meeting's session.
fn session_held(room: &Path, id: &str) -> bool {
    Meeting::path(room, id).is_ok_and(|path| lock::is_held(&path.with_extension("session.lock")))
}

/// Takes one step of the meeting. A guest's turn happens inside it, so it can last long.
fn launch_step(roomia: &Path, room: &Path, id: &str, target: &Target) -> Result<Step, String> {
    let binary = std::path::absolute(roomia).map_err(|error| error.to_string())?;
    let mut command = Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["meeting", "conduct-step", id])
        .args(["--target", &target.program])
        .args(["--session", &target.session_id]);
    let output = capture(command, STEP_TIMEOUT).map_err(text)?;
    output.ensure_success("roomia").map_err(text)?;
    serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())
}

/// Gives back the claim that `conduct-step` made on a question, before anything was sent: the
/// senders below claim it themselves, and only one claim succeeds.
fn release(room: &Path, request: &str) -> Result<(), String> {
    let outcome = Outcome::Unavailable("the app has not sent it yet".to_owned());
    Store::new(room)
        .finish(request, outcome, Utc::now())
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The person gives up on a question, so the next step asks the leader of now.
fn withdraw(room: &Path, request: &str) -> Result<(), String> {
    let store = Store::new(room);
    store
        .expire(Utc::now())
        .map_err(|error| error.to_string())?;
    match store.dismiss(request, Utc::now()) {
        Ok(_) | Err(leader_input::Error::Unknown { .. }) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Looks at the question asked when `event` was the meeting's last event.
fn look(room: &Path, id: &str, event: u64, request: &str) -> Result<Seen, String> {
    if last_event(room, id)? != Some(event) {
        return Ok(Seen::Moved);
    }
    let store = Store::new(room);
    // A failed expiry is retried at the next look; reading below reports a broken store.
    let _ = store.expire(Utc::now());
    let stored = store
        .requests()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|stored| stored.id == request && !stored.dismissed);
    Ok(match stored.map(|stored| stored.state) {
        None => Seen::Moved,
        Some(leader_input::State::Queued | leader_input::State::Unavailable { .. }) => Seen::Unsent,
        Some(leader_input::State::Ambiguous { .. }) => Seen::Unconfirmed,
        Some(leader_input::State::Sending | leader_input::State::Acknowledged) => Seen::Waiting,
    })
}

/// Runs blocking work off the main thread.
async fn background<T: Send + 'static>(
    cx: &AsyncApp,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    cx.background_executor().spawn(async move { work() }).await
}

async fn pause(cx: &AsyncApp, time: Duration) {
    cx.background_executor().timer(time).await;
}

/// [`launch_step`] on a thread of its own: a guest's turn would keep a thread of the shared
/// background executor for minutes.
async fn step(
    cx: &AsyncApp,
    roomia: &Path,
    (room, id): &Key,
    target: &Target,
) -> Result<Step, String> {
    let (send, receive) = mpsc::channel();
    let (roomia, room, id, target) = (
        roomia.to_owned(),
        room.clone(),
        id.clone(),
        target.to_owned(),
    );
    thread::Builder::new()
        .name("meeting-step".to_owned())
        .spawn(move || {
            let _ = send.send(launch_step(&roomia, &room, &id, &target));
        })
        .map_err(|error| error.to_string())?;
    loop {
        match receive.try_recv() {
            Ok(result) => return result,
            Err(TryRecvError::Empty) => pause(cx, STEP_TICK).await,
            Err(TryRecvError::Disconnected) => return Err(words::step_lost().to_owned()),
        }
    }
}

/// The leader session that can be asked now, or why there is none. `None` once the app is gone.
async fn leader(
    this: &WeakEntity<RoomiaApp>,
    cx: &mut AsyncApp,
    room: &Path,
) -> Option<Result<Target, String>> {
    let found = this.update(cx, |app, _| app.conducting_leader(room)).ok()?;
    Some(match found {
        Ok(Leader::Session(target)) => Ok(target),
        Ok(Leader::Codex(generation)) => {
            let room = room.to_owned();
            background(cx, move || {
                memory_read::codex_leader_target(&room, generation).map(|(target, _)| target)
            })
            .await
        }
        Err(reason) => Err(reason),
    })
}

/// A leader that the app can ask.
enum Leader {
    Session(Target),
    /// Its session is in the room's registry, under this launch generation.
    Codex(u64),
}

/// Ends the meeting after waiting too long for the leader and shows the short reason.
async fn stop_for_timeout(
    this: &WeakEntity<RoomiaApp>,
    cx: &mut AsyncApp,
    key: &Key,
    reason: &'static str,
) -> Option<Phase> {
    let (room, id) = key.clone();
    match background(cx, move || end_incomplete(&room, &id)).await {
        Ok(()) => {
            let room = key.0.clone();
            this.update(cx, |app, cx| {
                app.show_toast(reason.to_owned(), cx);
                app.refresh_planning(&room, cx);
            })
            .ok()?;
            None
        }
        Err(error) => Some(Phase::Failed(error)),
    }
}

/// Conducts the meeting until it is over (`None`) or cannot go on (the reason).
async fn drive(
    this: &WeakEntity<RoomiaApp>,
    cx: &mut AsyncApp,
    roomia: &Path,
    key: &Key,
) -> Option<Phase> {
    let room = &key.0;
    let read_event = || {
        let (room, id) = key.clone();
        move || last_event(&room, &id)
    };
    let mut misses = 0;
    let mut no_leader_since: Option<Instant> = None;
    // The question this task tried to send. Getting it to send again means that it failed.
    let mut tried: Option<String> = None;
    loop {
        let before = match background(cx, read_event()).await {
            Ok(event) => event?,
            Err(error) => return Some(Phase::Failed(error)),
        };
        let target = match leader(this, cx, room).await? {
            Ok(target) => {
                no_leader_since = None;
                target
            }
            Err(reason) => {
                let since = *no_leader_since.get_or_insert_with(Instant::now);
                if waited_out(since, Instant::now()) {
                    return stop_for_timeout(this, cx, key, words::no_leader_timeout()).await;
                }
                show(this, cx, key, Phase::NoLeader(reason))?;
                pause(cx, POLL).await;
                continue;
            }
        };
        show(this, cx, key, Phase::Conducting)?;
        let held = {
            let (room, id) = key.clone();
            background(cx, move || session_held(&room, &id)).await
        };
        if held {
            misses = 0;
            pause(cx, POLL).await;
            continue;
        }

        let taken = match step(cx, roomia, key, &target).await {
            Ok(taken) => taken,
            Err(error) => {
                pause(cx, POLL).await;
                let same = leader(this, cx, room)
                    .await?
                    .is_ok_and(|now| now.same_session(&target));
                if !same {
                    continue;
                }
                if error.contains(LOCK_ERROR) && misses < MAX_LOCK_MISSES {
                    misses += 1;
                    continue;
                }
                return Some(Phase::Failed(error));
            }
        };
        misses = 0;
        let (request, claimed) = match taken {
            Step::Progress {} => continue,
            Step::Stopped {} => return None,
            Step::Unsupported { target } => {
                return Some(Phase::Failed(words::unsupported(&target.program)));
            }
            Step::Replaced { request } => return Some(Phase::Replaced(request)),
            Step::Pending { request, text } => (request, text.is_some()),
        };
        if claimed {
            let (room, request) = (room.clone(), request.clone());
            if let Err(error) = background(cx, move || release(&room, &request)).await {
                return Some(Phase::Failed(error));
            }
        }
        // An event recorded during the step made the question stale: take the next one.
        match background(cx, read_event()).await {
            Ok(after) if after == Some(before) => {}
            Ok(_) => continue,
            Err(error) => return Some(Phase::Failed(error)),
        }
        if claimed {
            if tried.as_ref() == Some(&request) {
                return Some(Phase::Failed(words::not_sent().to_owned()));
            }
            match send(this, cx, room, &request, &target).await? {
                Sent::Started => tried = Some(request.clone()),
                Sent::Later => {
                    pause(cx, POLL).await;
                    continue;
                }
                Sent::Failed(reason) => return Some(Phase::Failed(reason)),
            }
        }

        let waiting_since = Instant::now();
        show(this, cx, key, Phase::Waiting)?;
        loop {
            pause(cx, POLL).await;
            let same = leader(this, cx, room)
                .await?
                .is_ok_and(|now| now.same_session(&target));
            if !same {
                break;
            }
            let seen = {
                let ((room, id), request) = (key.clone(), request.clone());
                background(cx, move || look(&room, &id, before, &request)).await
            };
            match seen {
                Ok(Seen::Waiting) => {
                    if waited_out(waiting_since, Instant::now()) {
                        return stop_for_timeout(this, cx, key, words::leader_timeout()).await;
                    }
                    show(this, cx, key, Phase::Waiting)?;
                }
                Ok(Seen::Unconfirmed) => {
                    if waited_out(waiting_since, Instant::now()) {
                        return stop_for_timeout(this, cx, key, words::leader_timeout()).await;
                    }
                    show(this, cx, key, Phase::Unconfirmed(request.clone()))?;
                }
                Ok(Seen::Moved) => break,
                Ok(Seen::Unsent) => {
                    let stage = this
                        .update(cx, |app, _| app.question_stage(room, &request))
                        .ok()?;
                    match stage {
                        // The terminal has not claimed it yet.
                        Some(stage) if stage.busy() => {
                            if waited_out(waiting_since, Instant::now()) {
                                return stop_for_timeout(this, cx, key, words::leader_timeout())
                                    .await;
                            }
                        }
                        Some(MessageStage::NotSent(reason)) => {
                            return Some(Phase::Failed(reason));
                        }
                        _ => break,
                    }
                }
                Err(error) => return Some(Phase::Failed(error)),
            }
        }
    }
}

/// `None` once the app is gone.
fn show(this: &WeakEntity<RoomiaApp>, cx: &mut AsyncApp, key: &Key, phase: Phase) -> Option<()> {
    this.update(cx, |app, cx| {
        if app.meetings.conductors.set(key, phase) {
            cx.notify();
        }
    })
    .ok()
}

enum Sent {
    Started,
    /// The leader takes no message now. Nothing was sent.
    Later,
    Failed(String),
}

/// Sends a released question to the leader session `target`. `None` once the app is gone.
async fn send(
    this: &WeakEntity<RoomiaApp>,
    cx: &mut AsyncApp,
    room: &Path,
    request: &str,
    target: &Target,
) -> Option<Sent> {
    let codex = Delivery::of(&target.program) == Some(Delivery::CodexQueue);
    // A Claude Code leader with a mail channel gets the question in its mail.
    let mail = this
        .update(cx, |app, _| {
            app.claude_mail_target(room)
                .is_some_and(|now| now.same_session(target))
        })
        .ok()?;
    if codex || mail {
        let (room, request, target) = (room.to_owned(), request.to_owned(), target.clone());
        let sent = background(cx, move || {
            if mail {
                leader_mail::post_meeting(&room, &request, &target)
            } else {
                memory_read::deliver_codex_pick(&room, &request, &target)
            }
        })
        .await;
        return Some(match sent.map(|request| request.state) {
            Ok(leader_input::State::Unavailable { reason }) => Sent::Failed(reason),
            Ok(_) => Sent::Started,
            // Another conductor claimed it, or the session changed: the next step tells.
            Err(_) => Sent::Later,
        });
    }
    this.update(cx, |app, cx| {
        let same = app
            .claude_target(room)
            .is_some_and(|now| now.same_session(target));
        if same && app.deliver_to_claude(room, request, cx).is_ok() {
            Sent::Started
        } else {
            Sent::Later
        }
    })
    .ok()
}

impl RoomiaApp {
    fn conducting_leader(&self, room: &Path) -> Result<Leader, String> {
        let pane = self
            .leaders
            .get(room)
            .filter(|pane| pane.live())
            .ok_or_else(|| words::no_leader().to_owned())?;
        match Delivery::of(&pane.program) {
            Some(Delivery::Terminal) => self.claude_target(room).map(Leader::Session),
            Some(Delivery::CodexQueue) => pane.wake_generation.map(Leader::Codex),
            // The app does not hand out the password of an OpenCode server.
            Some(Delivery::OpenCodeQueue) | None => {
                return Err(words::unsupported(&pane.program));
            }
        }
        .ok_or_else(|| words::not_ready().to_owned())
    }

    /// How far the terminal of `room` got with question `request`.
    fn question_stage(&self, room: &Path, request: &str) -> Option<MessageStage> {
        let message = self.leaders.get(room)?.message.as_ref()?;
        (message.id == request).then(|| message.stage.clone())
    }

    /// Conducts the running meeting `id`, unless this app does so already.
    pub(super) fn launch_conductor(&mut self, room: &Path, id: &str, cx: &mut Context<Self>) {
        let key = (room.to_owned(), id.to_owned());
        if !self.meetings.conductors.begin(&key) {
            return;
        }
        cx.notify();
        let roomia = match &self.roomia {
            Ok(roomia) => roomia.clone(),
            Err(error) => {
                let failed = Phase::Failed(error.clone());
                self.meetings.conductors.finish(&key, Some(failed));
                return;
            }
        };
        cx.spawn(async move |this, cx| {
            let stopped = drive(&this, cx, &roomia, &key).await;
            let _ = this.update(cx, |app, cx| {
                app.meetings.conductors.finish(&key, stopped);
                cx.notify();
            });
        })
        .detach();
    }

    /// Reconnects the running meetings of `room` that nobody here conducts, as after a restart
    /// of the app. One that stopped waits for the person.
    pub(super) fn sync_conductors(&mut self, room: &Path, cx: &mut Context<Self>) {
        let Some(tab) = self.meetings.tab(room) else {
            return;
        };
        let missing: Vec<String> = running(tab.rooms())
            .map(Meeting::id)
            .filter(|id| self.meetings.conductors.phase(room, id).is_none())
            .map(str::to_owned)
            .collect();
        for id in missing {
            self.launch_conductor(room, &id, cx);
        }
    }

    /// The person asks to go on with the same meeting. A question that is stuck is withdrawn
    /// first, so that the leader of now is asked.
    fn recover_conductor(&mut self, room: &Path, id: &str, cx: &mut Context<Self>) {
        let request = match self.meetings.conductors.phase(room, id) {
            Some(Phase::Unconfirmed(request) | Phase::Replaced(request)) => request.clone(),
            _ => return self.launch_conductor(room, id, cx),
        };
        let key = (room.to_owned(), id.to_owned());
        cx.spawn(async move |this, cx| {
            let withdrawn = {
                let room = key.0.clone();
                background(cx, move || withdraw(&room, &request)).await
            };
            let _ = this.update(cx, |app, cx| {
                let (room, id) = &key;
                let active = app
                    .meetings
                    .conductors
                    .phase(room, id)
                    .is_some_and(Phase::active);
                match withdrawn {
                    // An active conductor sees by itself that the question is gone.
                    _ if active => {}
                    Ok(()) => app.launch_conductor(room, id, cx),
                    Err(error) => {
                        app.meetings.conductors.set(&key, Phase::Failed(error));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// One line per running meeting of `room` with something to show, and its way on if it waits.
    pub(super) fn conductor_notices(&self, room: &Path, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let Some(tab) = self.meetings.tab(room) else {
            return Vec::new();
        };
        running(tab.rooms())
            .filter_map(|meeting| {
                let phase = self.meetings.conductors.phase(room, meeting.id())?;
                let (line, color, action) = match phase {
                    Phase::Conducting => return None,
                    Phase::Waiting => (words::waiting().to_owned(), c.muted, None),
                    Phase::NoLeader(reason) => (
                        words::waits(reason),
                        c.warn,
                        Some(words::open_leader()),
                    ),
                    Phase::Unconfirmed(_) => (
                        words::unconfirmed().to_owned(),
                        c.warn,
                        Some(words::ask_again()),
                    ),
                    Phase::Replaced(_) => (
                        words::replaced().to_owned(),
                        c.warn,
                        Some(words::ask_this_leader()),
                    ),
                    Phase::Failed(reason) => {
                        (words::failed(reason), c.bad, Some(words::try_again()))
                    }
                };
                let to_leader = matches!(phase, Phase::NoLeader(_));
                let mut row = div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .px(px(s.pad))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(hsla(color))
                            .child(format!("{}: {line}", headline(meeting))),
                    );
                if let Some(action) = action {
                    let (room, id) = (room.to_owned(), meeting.id().to_owned());
                    let control = button(
                        theme,
                        SharedString::from(format!("meeting-recover-{}-{id}", room.display())),
                        action,
                        false,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if to_leader {
                            this.toggle_planning(&room, window, cx);
                        } else {
                            this.recover_conductor(&room, &id, cx);
                        }
                    }));
                    row = row.child(div().flex_none().child(control));
                }
                Some(row.into_any_element())
            })
            .collect()
    }
}

mod words {
    use roomia_i18n::t;

    pub fn ask_again() -> &'static str {
        t("meeting.conductor_ask_again", "Ask again")
    }
    pub fn ask_this_leader() -> &'static str {
        t("meeting.conductor_ask_this_leader", "Ask this leader")
    }
    pub fn failed(reason: &str) -> String {
        t(
            "meeting.conductor_failed",
            "The meeting stopped and can go on from here. {reason}",
        )
        .replace("{reason}", reason)
    }
    pub fn leader_timeout() -> &'static str {
        t(
            "meeting.conductor_leader_timeout",
            "The leader did not answer in 30 minutes. The meeting ended.",
        )
    }
    pub fn no_leader() -> &'static str {
        t(
            "meeting.conductor_no_leader",
            "No leader is running in this room.",
        )
    }
    pub fn no_leader_timeout() -> &'static str {
        t(
            "meeting.conductor_no_leader_timeout",
            "No leader was available for 30 minutes. The meeting ended.",
        )
    }
    pub fn not_ready() -> &'static str {
        t(
            "meeting.conductor_not_ready",
            "The leader session is not ready. It may need a first message.",
        )
    }
    pub fn not_sent() -> &'static str {
        t(
            "meeting.conductor_not_sent",
            "The question could not be sent to the leader.",
        )
    }
    pub fn open_leader() -> &'static str {
        t("meeting.conductor_open_leader", "Open leader")
    }
    pub fn replaced() -> &'static str {
        t(
            "meeting.conductor_replaced",
            "An earlier leader session was asked for the next decision.",
        )
    }
    pub fn step_lost() -> &'static str {
        t(
            "meeting.conductor_step_lost",
            "The meeting step ended without a result.",
        )
    }
    pub fn try_again() -> &'static str {
        t("meeting.conductor_try_again", "Try again")
    }
    pub fn unconfirmed() -> &'static str {
        t(
            "meeting.conductor_unconfirmed",
            "The leader may not have the question. Check its terminal before asking again.",
        )
    }
    pub fn unsupported(program: &str) -> String {
        t(
            "meeting.conductor_unsupported",
            "Roomia cannot send questions to a {program} leader.",
        )
        .replace("{program}", program)
    }
    pub fn waiting() -> &'static str {
        t(
            "meeting.conductor_waiting",
            "Waiting for the leader's answer.",
        )
    }
    pub fn waits(reason: &str) -> String {
        t(
            "meeting.conductor_waits",
            "The meeting goes on when the leader is back. {reason}",
        )
        .replace("{reason}", reason)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use roomia_core::meeting::{Guest, Limits, Seat, Setup};

    use super::*;

    fn target() -> Target {
        Target {
            program: "claude".into(),
            session_id: "s".into(),
            generation: 1,
        }
    }

    fn started(room: &Path) -> Result<String> {
        let seat = |account: &str| Seat {
            account: account.into(),
            model: None,
            effort: None,
        };
        let now = Utc::now();
        let id = Meeting::create(room, "Atlas", "What ships first?", now)?
            .id()
            .to_owned();
        Meeting::update_running(room, &id, now, |meeting| {
            meeting.set_leader(seat("claude"))?;
            meeting.set_setup(Setup {
                guests: vec![Guest {
                    seat: 1,
                    runs_on: seat("codex"),
                    role: "Critic".into(),
                    instructions: "Speak.".into(),
                    can_edit: false,
                }],
                ..Setup::default()
            })?;
            meeting.start(Actor::Person, now)
        })?;
        Ok(id)
    }

    fn queued(room: &Path, id: &str) -> Result<Store> {
        let store = Store::new(room);
        store.submit(id, target(), "Decide.", Utc::now())?;
        Ok(store)
    }

    #[test]
    fn a_second_start_or_resume_launches_no_second_conductor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let id = started(room)?;
        let key = (room.to_owned(), id.clone());
        let mut conductors = Conductors::default();
        assert!(conductors.begin(&key));

        // Starting a running meeting again succeeds, so only the registry stops the launch.
        let now = Utc::now();
        Meeting::update_running(room, &id, now, |meeting| meeting.start(Actor::Person, now))?;
        assert!(!conductors.begin(&key));
        for phase in [
            Phase::Waiting,
            Phase::NoLeader("gone".into()),
            Phase::Unconfirmed("q".into()),
        ] {
            conductors.set(&key, phase);
            assert!(!conductors.begin(&key));
        }

        // Concluded and resumed before the conductor saw the end: it goes on.
        Meeting::update(room, &id, now, |meeting| meeting.conclude(true, now))?;
        Meeting::update_running(room, &id, now, |meeting| {
            meeting.resume(Actor::Person, Limits::default(), now)
        })?;
        assert!(!conductors.begin(&key));

        // Once it saw the end, Resume launches one again.
        conductors.finish(&key, None);
        assert!(conductors.begin(&key));
        assert!(!conductors.begin(&key));
        assert!(conductors.begin(&(room.to_owned(), "other".into())));
        Ok(())
    }

    #[test]
    fn a_failed_launch_leaves_the_same_meeting_recoverable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let id = started(room)?;
        let key = (room.to_owned(), id.clone());
        let mut conductors = Conductors::default();
        assert!(conductors.begin(&key));

        let error = launch_step(&room.join("no-roomia"), room, &id, &target())
            .expect_err("there is no such program");
        conductors.finish(&key, Some(Phase::Failed(error)));

        let meeting = Meeting::load(room, &id)?;
        assert_eq!(meeting.status(), Status::Running);
        let rooms = Rooms::load(room)?;
        assert!(running(&rooms).any(|meeting| meeting.id() == id));
        // The failure stays, so no reconnection repeats it, until the person tries again.
        assert!(matches!(
            conductors.phase(room, &id),
            Some(Phase::Failed(_))
        ));
        assert!(conductors.begin(&key));
        assert!(!conductors.begin(&key));
        Ok(())
    }

    #[test]
    fn a_released_question_is_claimed_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = queued(dir.path(), "q")?;
        store.begin("q", &target(), Utc::now())?;
        assert!(store.begin("q", &target(), Utc::now()).is_err());

        release(dir.path(), "q").map_err(anyhow::Error::msg)?;
        store.begin("q", &target(), Utc::now())?;
        assert!(store.begin("q", &target(), Utc::now()).is_err());
        Ok(())
    }

    #[test]
    fn a_wait_ends_when_the_question_is_answered_or_withdrawn() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let id = started(room)?;
        let store = queued(room, "q")?;
        let event = last_event(room, &id)
            .map_err(anyhow::Error::msg)?
            .expect("it runs");
        let seen = |event| look(room, &id, event, "q").map_err(anyhow::Error::msg);

        assert_eq!(seen(event)?, Seen::Unsent);
        store.begin("q", &target(), Utc::now())?;
        assert_eq!(seen(event)?, Seen::Waiting);
        assert_eq!(seen(event + 1)?, Seen::Moved);
        store.finish("q", Outcome::Ambiguous("timeout".into()), Utc::now())?;
        assert_eq!(seen(event)?, Seen::Unconfirmed);
        withdraw(room, "q").map_err(anyhow::Error::msg)?;
        assert_eq!(seen(event)?, Seen::Moved);
        Ok(())
    }

    #[test]
    fn a_deadline_ends_the_meeting_as_incomplete() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let id = started(room)?;
        let since = Instant::now();
        assert!(!waited_out(since, since + LEADER_WAIT - Duration::from_millis(1)));
        assert!(waited_out(since, since + LEADER_WAIT));

        end_incomplete(room, &id).map_err(anyhow::Error::msg)?;
        let meeting = Meeting::load(room, &id)?;
        assert_eq!(meeting.status(), Status::Concluded);
        assert!(meeting.incomplete());
        let rooms = Rooms::load(room)?;
        assert!(rooms.slots.iter().all(|slot| slot.active.is_none()));
        Ok(())
    }

    #[test]
    fn a_step_held_by_another_conductor_is_seen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let id = started(room)?;
        assert!(!session_held(room, &id));
        let path = Meeting::path(room, &id)?.with_extension("session.lock");
        let held = lock::hold(&path)?;
        assert!(session_held(room, &id));
        drop(held);
        assert!(!session_held(room, &id));
        Ok(())
    }

    #[test]
    fn reads_every_outcome_of_a_step() -> Result<()> {
        let live = r#"{"program":"claude","session_id":"s","generation":1}"#;
        let pending = |text: Option<&str>| Step::Pending {
            request: "q".into(),
            text: text.map(str::to_owned),
        };
        for (json, expected) in [
            (
                r#"{"outcome":"progress","seat":1,"sequence":4}"#.to_owned(),
                Step::Progress {},
            ),
            (
                r#"{"outcome":"stopped","status":"concluded"}"#.to_owned(),
                Step::Stopped {},
            ),
            (
                format!(
                    r#"{{"outcome":"pending","request":"q","target":{live},"state":{{"kind":"sending"}},"text":"Decide."}}"#
                ),
                pending(Some("Decide.")),
            ),
            (
                format!(
                    r#"{{"outcome":"pending","request":"q","target":{live},"state":{{"kind":"ambiguous","reason":"r"}}}}"#
                ),
                pending(None),
            ),
            (
                format!(r#"{{"outcome":"unsupported","target":{live}}}"#),
                Step::Unsupported { target: target() },
            ),
            (
                format!(
                    r#"{{"outcome":"replaced","request":"q","asked":{live},"target":{live},"state":{{"kind":"acknowledged"}}}}"#
                ),
                Step::Replaced {
                    request: "q".into(),
                },
            ),
        ] {
            assert_eq!(serde_json::from_str::<Step>(&json)?, expected, "{json}");
        }
        Ok(())
    }
}
