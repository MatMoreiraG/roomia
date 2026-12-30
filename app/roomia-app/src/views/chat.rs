//! The chair chat controller: opens the chat of one job over the center area, reads the logs of
//! its exact session live, and closes it again. The chat replaces the tab content only while it is open; the leader
//! terminals and `center.layout` are not touched. Every read runs on the background executor, and
//! its result is dropped unless the chat it was started for is still the open one.

use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use gpui::{
    Animation, AnimationExt, AnyElement, Context, ElementId, FocusHandle, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, div, ease_in_out, point,
    prelude::FluentBuilder, px,
};
use roomia_core::{
    chat::{ChatItem, ChatKind},
    jobs::Status,
    registry::RoomPaths,
    room::Room,
    view,
};

use super::{
    RoomiaApp, Tab, hsla, motion,
    terminal::Closing,
    widgets::{
        chat::{ChatCtx, ChatEvent, Emit, HeaderInfo, chat_body, chat_header, report_scroll},
        chat_links::LinkTarget,
    },
};
use crate::state::{
    Details,
    chair_dock::KeptView,
    chat::{ChatSession, ChatState, MASK, SessionReadError, Who},
    job_read::{ChatTail, ReadOutcome, session_thread_in},
};

/// Base beat of the live read, before the hardware throttling of `poll_every`.
const CHAT_POLL_MS: u64 = 250;
/// The job record is read again every this many beats, to learn that the job finished.
const STATUS_EVERY: u32 = 8;
/// Most reads of the log in one beat while each one still finds something.
const READS_PER_BEAT: usize = 8;
/// Base beat of the preview reads of the chair tiles, before the hardware throttling.
const PREVIEW_POLL_MS: u64 = 1000;
/// Width the preview's activity line is cut to when checking for a visible change.
const PREVIEW_CHARS: usize = 80;
/// Messages kept in the change check; the hover shows at most this many.
const PREVIEW_MESSAGES: usize = 4;
/// How far the chat travels when it slides in, in pixels.
const SLIDE_PX: f32 = 48.0;
/// How long a toast stays.
const TOAST: Duration = Duration::from_secs(5);

/// What the header shows, read once when the chat opens.
#[derive(Debug, Clone, Default, PartialEq)]
struct Info {
    chair: String,
    agent: String,
    role: String,
}

/// The job record as the chat needs it.
#[derive(Debug, Clone)]
struct Meta {
    info: Info,
    started: DateTime<Utc>,
    finished: Option<DateTime<Utc>>,
    status: Status,
}

/// Everything read when the chat opens.
struct Loaded {
    session: ChatSession,
    /// Why the session could not be read at all.
    error: Option<String>,
    meta: Result<Meta, String>,
    reply: Option<String>,
    /// The logs to read, the session's oldest job first.
    logs: Vec<Log>,
}

/// One log of the session.
struct Log {
    job_id: String,
    path: PathBuf,
    finished: bool,
}

/// A log that still has to be read.
struct Follow {
    log: Log,
    tail: ChatTail,
}

/// What one beat of the live read found.
#[derive(Default)]
struct Beat {
    outcome: ReadOutcome,
    /// Jobs whose log was replaced: what was read from them before is dropped.
    reset: Vec<String>,
    /// The record of the chat's own job.
    meta: Option<Meta>,
    /// The chat's own job was finished and its log has been read to its end.
    own_done: bool,
    /// Every log of the session has been read to its end.
    done: bool,
}

/// The open chat and its handles.
pub(super) struct ChatController {
    state: ChatState,
    /// Tells this open apart from an earlier one of the same job.
    generation: u64,
    info: Info,
    started: Option<DateTime<Utc>>,
    finished: Option<DateTime<Utc>>,
    elapsed_secs: u64,
    /// The job's status at the last read of its record.
    status: Option<Status>,
    /// The final reply (`.md`), shown when the log has none.
    reply: Option<String>,
    /// Why the session could not be read; partial failures are kept in the state.
    error: Option<String>,
    scroll: ScrollHandle,
    /// The view this conversation was left with, until the log is read and it can be scrolled.
    restore: Option<KeptView>,
    focus: FocusHandle,
    focus_pending: bool,
    opened_at: Instant,
    /// Counts opens, so each slide has its own animation id.
    moves: u64,
    toast: Option<(u64, String)>,
    toast_seq: u64,
    /// The load and the live read. Dropping it ends them.
    _task: Option<Task<()>>,
}

impl ChatController {
    /// Takes a read of the job record. Returns the job's status when it differs from the last
    /// read's.
    fn set_meta(&mut self, meta: &Meta) -> Option<Status> {
        self.info = meta.info.clone();
        self.started = Some(meta.started);
        self.finished = meta.finished;
        (self.status.replace(meta.status) != Some(meta.status)).then_some(meta.status)
    }

    /// Scrolls to where the conversation was left, once its rows are there.
    fn restore_scroll(&mut self) {
        let Some(view) = self.restore.take() else {
            return;
        };
        if view.follow {
            return;
        }
        self.state.scroll = view.scroll;
        self.state.new_messages = view.new_messages || self.state.last_row() != view.last_row;
        self.scroll.set_offset(point(px(0.0), px(-view.scroll)));
    }

    /// How the conversation is left now.
    fn kept_view(&self) -> KeptView {
        KeptView {
            expanded: self.state.expanded().clone(),
            scroll: -f32::from(self.scroll.offset().y),
            follow: self.state.follow_tail,
            new_messages: self.state.new_messages,
            last_row: self.state.last_row(),
        }
    }

    /// Seconds since the job started, until it finished. Returns whether the shown value changed.
    fn tick_elapsed(&mut self, now: DateTime<Utc>) -> bool {
        let Some(started) = self.started else {
            return false;
        };
        let end = self.finished.unwrap_or(now);
        let secs = (end - started).num_seconds().max(0) as u64;
        std::mem::replace(&mut self.elapsed_secs, secs) != secs
    }
}

/// Whether a result for `(room, job_id, generation)` belongs to the chat that is open now.
/// `current` is the open chat's room, job and generation.
pub(super) fn accepts(
    current: Option<(&Path, &str, u64)>,
    room: &Path,
    job_id: &str,
    generation: u64,
) -> bool {
    current.is_some_and(|(r, j, g)| r == room && j == job_id && g == generation)
}

/// Whether the slide is still playing: motion is on and the chat opened `young_ms` ago, within
/// the slide's own length. A repaint long after the open must not replay it.
fn slide_plays(young_ms: u64, slide_ms: u64, moving: bool) -> bool {
    moving && slide_ms > 0 && young_ms <= slide_ms
}

/// Width of the center area: the window less the sidebar when it is open.
fn center_width(window_width: f32, sidebar_open: bool, sidebar_width: f32) -> f32 {
    if sidebar_open {
        (window_width - sidebar_width).max(0.0)
    } else {
        window_width
    }
}

fn merge(into: &mut ReadOutcome, next: ReadOutcome) {
    into.reset |= next.reset;
    into.gap_before |= next.gap_before;
    if next.reset {
        // Items before a reset belong to the file that was replaced.
        into.items.clear();
    }
    into.items.extend(next.items);
}

/// Whether the log of `job_id` gave a closing answer; other jobs of the session do not count.
fn has_final(state: &ChatState, job_id: &str) -> bool {
    state.display_items().iter().any(|item| {
        item.job_id == job_id && matches!(item.kind, ChatKind::AgentMessage { final_: true, .. })
    })
}

/// One line for each part of the session that could not be read. Error details can quote a
/// record, so they are masked with the rest of the content.
fn read_notices(error: Option<&str>, partial: &[SessionReadError], hide: bool) -> Vec<String> {
    let shown = |detail: &str| {
        if hide {
            MASK.to_owned()
        } else {
            detail.to_owned()
        }
    };
    error
        .map(|error| text::could_not_read_session(&shown(error)))
        .into_iter()
        .chain(partial.iter().map(|error| match error {
            SessionReadError::UnreadableTurns { thread_id, count } => {
                text::unreadable_turns(thread_id, *count)
            }
            SessionReadError::Provenance { job_id, error } => {
                text::could_not_read_provenance(job_id, &shown(error))
            }
        }))
        .collect()
}

fn finished_status(status: Status) -> bool {
    !status.pending()
}

/// The first `limit` bytes of a text file, `None` when it cannot be read or is empty.
fn read_reply(path: &Path, limit: u64) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn read_meta(room: &Room, job_id: &str) -> Result<Meta, String> {
    let job = view::job_view(room, job_id, Utc::now()).map_err(|error| format!("{error:#}"))?;
    Ok(Meta {
        info: Info {
            chair: job.chair.map(text::chair).unwrap_or_default(),
            agent: job.agent.clone(),
            role: job.role.clone().unwrap_or_default(),
        },
        started: job.started,
        finished: job.finished,
        status: job.status,
    })
}

/// Blocking: the whole session of one job, its record, its reply and the logs to read. When the
/// session cannot be read, the job's own log is still read and the failure is returned.
fn load(room_path: &Path, job_id: &str, reply_bytes: u64) -> Loaded {
    let room = match crate::state::read::open_room(room_path, &RoomPaths::read()) {
        Ok(room) => room,
        Err(error) => {
            return Loaded {
                session: ChatSession::default(),
                error: None,
                meta: Err(error),
                reply: None,
                logs: Vec::new(),
            };
        }
    };
    let meta = read_meta(&room, job_id);
    let own_finished = meta.as_ref().is_ok_and(|meta| finished_status(meta.status));
    let (session, error) = match session_thread_in(&room, job_id) {
        Ok(session) => (session, None),
        Err(error) => (ChatSession::default(), Some(error)),
    };
    let mut logs: Vec<Log> = session
        .turns
        .iter()
        .map(|turn| {
            let own = turn.entry.job_id == job_id;
            Log {
                job_id: turn.entry.job_id.clone(),
                path: turn.entry.log_path.clone(),
                finished: if own {
                    own_finished
                } else {
                    turn.entry.finished.is_some()
                },
            }
        })
        .collect();
    if !logs.iter().any(|log| log.job_id == job_id)
        && let Ok(path) = view::job_file(&room, job_id, "log")
    {
        logs.push(Log {
            job_id: job_id.to_owned(),
            path,
            finished: own_finished,
        });
    }
    let reply = view::job_file(&room, job_id, "md")
        .ok()
        .and_then(|path| read_reply(&path, reply_bytes));
    Loaded {
        session,
        error,
        meta,
        reply,
        logs,
    }
}

/// Event ids repeat between logs (Codex numbers its items from zero in each call), so those of
/// the session's other jobs carry the job id.
fn scope_events(items: &mut [ChatItem], job_id: &str) {
    for item in items {
        if let Some(id) = &mut item.event_id {
            *id = format!("{job_id}/{id}");
        }
    }
}

/// Blocking: one beat. Reads what was appended to each log still followed; with `check` also
/// reads the job records. A finished job's log is read to its end, drained and let go.
fn beat(follows: &Mutex<Vec<Follow>>, room_path: &Path, job_id: &str, check: bool) -> Beat {
    let mut follows = follows.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut out = Beat::default();
    if check && let Ok(room) = crate::state::read::open_room(room_path, &RoomPaths::read()) {
        out.meta = read_meta(&room, job_id).ok();
        for follow in follows.iter_mut().filter(|follow| !follow.log.finished) {
            let status = if follow.log.job_id == job_id {
                out.meta.as_ref().map(|meta| meta.status)
            } else {
                read_meta(&room, &follow.log.job_id)
                    .ok()
                    .map(|meta| meta.status)
            };
            follow.log.finished = status.is_some_and(finished_status);
        }
    }
    follows.retain_mut(|follow| {
        let Follow { log, tail } = follow;
        let mut read = ReadOutcome::default();
        // A finished job is read to the end; a running one gets a bounded number of reads.
        let reads = if log.finished {
            usize::MAX
        } else {
            READS_PER_BEAT
        };
        for _ in 0..reads {
            let next = tail.read_new(&log.path);
            let more = !next.items.is_empty();
            merge(&mut read, next);
            if !more {
                break;
            }
        }
        if log.finished {
            read.items.extend(tail.drain());
        }
        if log.job_id != job_id {
            scope_events(&mut read.items, &log.job_id);
        }
        if read.reset {
            out.reset.push(log.job_id.clone());
        }
        out.outcome.gap_before |= read.gap_before;
        out.outcome.items.append(&mut read.items);
        !log.finished
    });
    out.own_done = !follows.iter().any(|follow| follow.log.job_id == job_id);
    out.done = follows.is_empty();
    out
}

/// What a chair tile shows of a preview: the activity line and the last messages.
#[derive(Debug, Clone, Default, PartialEq)]
struct Snapshot {
    activity: String,
    messages: Vec<(Who, String)>,
}

impl Snapshot {
    fn of(state: &ChatState) -> Self {
        Self {
            activity: state.activity_line(PREVIEW_CHARS),
            messages: state.recent_messages(PREVIEW_MESSAGES),
        }
    }
}

/// A busy chair job whose tile wants a preview.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Wanted {
    room: PathBuf,
    job_id: String,
    agent: String,
}

/// The small reader of one busy chair job.
struct Preview {
    state: ChatState,
    tail: Arc<Mutex<ChatTail>>,
    /// The job's log, found by the first read.
    log: Option<PathBuf>,
    /// Tells this entry apart from an earlier one of the same job.
    generation: u64,
    shown: Snapshot,
}

/// One entry in the work list of a beat of the preview driver.
struct PreviewJob {
    room: PathBuf,
    job_id: String,
    generation: u64,
    tail: Arc<Mutex<ChatTail>>,
    log: Option<PathBuf>,
}

/// One preview per busy chair job, keyed by room and job id, plus the session-wide privacy flag.
#[derive(Default)]
pub(super) struct PreviewStore {
    entries: HashMap<(PathBuf, String), Preview>,
    next_generation: u64,
    /// Session-wide Hide content toggle, shared by the open chat and every preview.
    hide_content: bool,
    /// The driver task is alive.
    running: bool,
    task: Option<Task<()>>,
}

impl PreviewStore {
    /// Chair previews kept, for the memory log.
    pub(super) fn held(&self) -> usize {
        self.entries.len()
    }

    /// Creates a `ChatState` seeded with the session-wide `hide_content` flag.
    pub(super) fn new_state(&self, room: &Path, job_id: &str, origin_tab: &str) -> ChatState {
        let mut state = ChatState::new(room, job_id, origin_tab);
        state.hide_content = self.hide_content;
        state
    }

    /// Flips the session-wide `hide_content` flag and propagates it to every preview.
    /// Returns the new value.
    fn toggle_hide_content(&mut self) -> bool {
        self.hide_content = !self.hide_content;
        for preview in self.entries.values_mut() {
            preview.state.hide_content = self.hide_content;
            preview.shown = Snapshot::of(&preview.state);
        }
        self.hide_content
    }

    /// Makes the entries match `wanted`: new jobs get a reader, the rest are dropped. Returns
    /// whether any preview remains.
    fn sync(&mut self, wanted: &[Wanted]) -> bool {
        self.entries.retain(|(room, job_id), _| {
            wanted
                .iter()
                .any(|w| w.room == *room && w.job_id == *job_id)
        });
        for w in wanted {
            let key = (w.room.clone(), w.job_id.clone());
            if self.entries.contains_key(&key) {
                continue;
            }
            self.next_generation += 1;
            let state = self.new_state(&w.room, &w.job_id, "");
            self.entries.insert(
                key,
                Preview {
                    state,
                    tail: Arc::new(Mutex::new(ChatTail::preview(&w.agent, &w.job_id))),
                    log: None,
                    generation: self.next_generation,
                    shown: Snapshot::default(),
                },
            );
        }
        !self.entries.is_empty()
    }

    fn jobs(&self) -> Vec<PreviewJob> {
        self.entries
            .iter()
            .map(|((room, job_id), p)| PreviewJob {
                room: room.clone(),
                job_id: job_id.clone(),
                generation: p.generation,
                tail: p.tail.clone(),
                log: p.log.clone(),
            })
            .collect()
    }

    /// Applies one read. `None` when the entry is gone or is a newer one of the same job;
    /// otherwise whether what the tile shows changed.
    fn apply(
        &mut self,
        room: &Path,
        job_id: &str,
        generation: u64,
        log: Option<PathBuf>,
        outcome: ReadOutcome,
    ) -> Option<bool> {
        let preview = self
            .entries
            .get_mut(&(room.to_path_buf(), job_id.to_owned()))
            .filter(|p| p.generation == generation)?;
        preview.log = log;
        preview.state.apply(outcome);
        let now = Snapshot::of(&preview.state);
        Some(std::mem::replace(&mut preview.shown, now.clone()) != now)
    }

    fn get(&self, room: &Path, job_id: &str) -> Option<&ChatState> {
        self.entries
            .get(&(room.to_path_buf(), job_id.to_owned()))
            .map(|p| &p.state)
    }
}

/// Blocking: one beat of a preview. Finds the log on the first call, then reads what was appended.
fn read_preview(
    tail: &Mutex<ChatTail>,
    log: Option<PathBuf>,
    room_path: &Path,
    job_id: &str,
) -> (Option<PathBuf>, ReadOutcome) {
    let log = log.or_else(|| {
        let room = crate::state::read::open_room(room_path, &RoomPaths::read()).ok()?;
        view::job_file(&room, job_id, "log").ok()
    });
    let mut outcome = ReadOutcome::default();
    if let Some(path) = &log {
        let mut tail = tail.lock().unwrap_or_else(|poison| poison.into_inner());
        for _ in 0..READS_PER_BEAT {
            let next = tail.read_new(path);
            let more = !next.items.is_empty();
            merge(&mut outcome, next);
            if !more {
                break;
            }
        }
    }
    (log, outcome)
}

impl RoomiaApp {
    /// The state whose text a chair tile shows: the open chat's, else the preview's.
    fn chat_source(&self, room: &Path, job_id: &str) -> Option<&ChatState> {
        self.chat
            .as_ref()
            .map(|chat| &chat.state)
            .filter(|state| state.key() == (room, job_id))
            .or_else(|| self.previews.get(room, job_id))
    }

    /// The one-line activity of a busy chair's job, cut to `width` chars; empty when nothing was
    /// read yet. Honours `hide_content`.
    pub(super) fn chat_activity(&self, room: &Path, job_id: &str, width: usize) -> String {
        self.chat_source(room, job_id)
            .map(|state| state.activity_line(width))
            .unwrap_or_default()
    }

    /// The last `n` messages of a busy chair's job for the hover, oldest first. Honours
    /// `hide_content`.
    pub(super) fn chat_recent(&self, room: &Path, job_id: &str, n: usize) -> Vec<(Who, String)> {
        self.chat_source(room, job_id)
            .map(|state| state.recent_messages(n))
            .unwrap_or_default()
    }

    /// The busy chairs whose tiles are on screen: those of the selected room on the Leader tab,
    /// while no chat covers them and the window is active.
    fn wanted_previews(&self) -> Vec<Wanted> {
        if !self.window_active || self.chat.is_some() || self.shown_tab() != Tab::Leader {
            return Vec::new();
        }
        let Some(room) = self.shell.selected() else {
            return Vec::new();
        };
        let Some(Details::Ready(details)) = self.shell.details() else {
            return Vec::new();
        };
        details
            .jobs
            .iter()
            .filter(|job| job.holds_chair())
            .map(|job| Wanted {
                room: room.to_path_buf(),
                job_id: job.id.clone(),
                agent: job.agent.clone(),
            })
            .collect()
    }

    /// Matches the previews to the busy chairs on screen. Returns whether any remains.
    fn refresh_previews(&mut self) -> bool {
        let wanted = self.wanted_previews();
        self.previews.sync(&wanted)
    }

    /// Starts the preview driver when a busy chair is on screen and none runs. Called on render;
    /// with no busy chair nothing runs and nothing polls.
    pub(super) fn drive_previews(&mut self, cx: &mut Context<Self>) {
        let any = self.refresh_previews();
        if !any || self.previews.running {
            return;
        }
        self.previews.running = true;
        self.previews.task = Some(cx.spawn(async move |this, cx| {
            let mut first = true;
            loop {
                if !first {
                    let Ok(every) = this.read_with(cx, |app, _| app.poll_every(PREVIEW_POLL_MS))
                    else {
                        return;
                    };
                    cx.background_executor().timer(every).await;
                }
                first = false;
                let jobs = this.update(cx, |app, _| {
                    if app.refresh_previews() {
                        app.previews.jobs()
                    } else {
                        app.previews.running = false;
                        Vec::new()
                    }
                });
                let Ok(jobs) = jobs else {
                    return;
                };
                if jobs.is_empty() {
                    return;
                }
                for job in jobs {
                    let PreviewJob {
                        room,
                        job_id,
                        generation,
                        tail,
                        log,
                    } = job;
                    let (log, outcome) = {
                        let (room, job_id) = (room.clone(), job_id.clone());
                        cx.background_executor()
                            .spawn(async move { read_preview(&tail, log, &room, &job_id) })
                            .await
                    };
                    let applied = this.update(cx, |app, cx| {
                        let changed = app.previews.apply(&room, &job_id, generation, log, outcome);
                        if changed == Some(true) {
                            cx.notify();
                        }
                    });
                    if applied.is_err() {
                        return;
                    }
                }
            }
        }));
    }

    fn chat_accepts(&self, room: &Path, job_id: &str, generation: u64) -> bool {
        accepts(
            self.chat.as_ref().map(|chat| {
                (
                    chat.state.room.as_path(),
                    chat.state.job_id.as_str(),
                    chat.generation,
                )
            }),
            room,
            job_id,
            generation,
        )
    }

    /// Opens the chat of `job_id` over the center area; `origin` is the tab Back returns to.
    pub(super) fn open_chat(
        &mut self,
        room: PathBuf,
        job_id: String,
        origin: Tab,
        cx: &mut Context<Self>,
    ) {
        if self.shell.selected() != Some(room.as_path()) {
            self.select_room(room.clone(), origin, cx);
            if self.shell.selected() != Some(room.as_path()) {
                return;
            }
        }
        if let Some(chat) = &mut self.chat
            && chat.state.key() == (room.as_path(), job_id.as_str())
        {
            chat.focus_pending = true;
            cx.notify();
            return;
        }
        self.drop_chat();
        // The dock raises on the conversation shown last, however it was opened.
        if origin == Tab::Leader {
            self.center.dock.remember(&room, &job_id);
        }
        self.chat_generation += 1;
        let generation = self.chat_generation;
        let task = self.spawn_chat_task(generation, room.clone(), job_id.clone(), cx);
        let mut state = self.previews.new_state(&room, &job_id, origin.name());
        let restore = self.center.dock.kept(&room, &job_id).cloned();
        if let Some(view) = &restore {
            state.set_expanded(view.expanded.clone());
            state.follow_tail = view.follow;
        }
        self.chat = Some(ChatController {
            state,
            restore,
            generation,
            info: Info::default(),
            started: None,
            finished: None,
            elapsed_secs: 0,
            status: None,
            reply: None,
            error: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            focus_pending: true,
            opened_at: Instant::now(),
            moves: generation,
            toast: None,
            toast_seq: 0,
            _task: Some(task),
        });
        self.focus_pending = true;
        cx.notify();
    }

    /// Back and Esc: closes the chat and returns to the tab it was opened from.
    pub(super) fn close_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_ref() else {
            return;
        };
        let tab = Tab::from_setting(&chat.state.origin_tab);
        // The tab keeps its own scroll handles; showing it gives the keyboard back.
        self.show_tab(tab, cx);
        self.focus_pending = true;
        cx.notify();
    }

    /// Ends the open chat, keeping its view for the next time it opens.
    pub(super) fn drop_chat(&mut self) {
        let Some(chat) = self.chat.take() else {
            return;
        };
        // A view not restored yet is still the kept one.
        if chat.restore.is_none() {
            let (room, job_id) = chat.state.key();
            self.center.dock.keep(room, job_id, chat.kept_view());
        }
    }

    /// A tag of a message in a chat of `room`: the task opens in the Jobs tab, the file in the
    /// Project tab on its line.
    pub(super) fn open_tag(&mut self, room: &Path, target: LinkTarget, cx: &mut Context<Self>) {
        if self.shell.selected() != Some(room) {
            let tab = match target {
                LinkTarget::Task { .. } => Tab::Jobs,
                LinkTarget::File { .. } => Tab::Project,
            };
            self.select_pane_room(room.to_owned(), tab, cx);
            if self.shell.selected() != Some(room) {
                return;
            }
        }
        match target {
            LinkTarget::Task { id } => self.open_queued_job(&id, cx),
            LinkTarget::File { path, line, .. } => self.open_code(path, line.unwrap_or(1), cx),
        }
    }

    fn spawn_chat_task(
        &self,
        generation: u64,
        room: PathBuf,
        job_id: String,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let Ok(reply_bytes) = this.read_with(cx, |app, _| {
                app.settings.jobs.reply_preview_kib.saturating_mul(1024)
            }) else {
                return;
            };
            let loaded = {
                let (room, job_id) = (room.clone(), job_id.clone());
                cx.background_executor()
                    .spawn(async move { load(&room, &job_id, reply_bytes) })
                    .await
            };
            let started = this.update(cx, |app, cx| {
                app.chat_loaded(generation, &room, &job_id, loaded, cx)
            });
            let Ok(Some(follows)) = started else {
                return;
            };
            let mut beats = 0u32;
            loop {
                if beats > 0 {
                    let Ok(every) = this.read_with(cx, |app, _| app.poll_every(CHAT_POLL_MS))
                    else {
                        return;
                    };
                    cx.background_executor().timer(every).await;
                }
                match this.read_with(cx, |app, _| app.chat_accepts(&room, &job_id, generation)) {
                    Ok(true) => {}
                    _ => return,
                }
                let check = beats.is_multiple_of(STATUS_EVERY);
                beats += 1;
                let result = {
                    let follows = follows.clone();
                    let (room, job_id) = (room.clone(), job_id.clone());
                    cx.background_executor()
                        .spawn(async move { beat(&follows, &room, &job_id, check) })
                        .await
                };
                match this.update(cx, |app, cx| {
                    app.chat_beat(generation, &room, &job_id, result, cx)
                }) {
                    Ok(false) => {}
                    _ => return,
                }
            }
        })
    }

    /// The load finished: shows what it read and returns the logs to start the live read with,
    /// or `None` when the result is stale or there is no log to read.
    fn chat_loaded(
        &mut self,
        generation: u64,
        room: &Path,
        job_id: &str,
        loaded: Loaded,
        cx: &mut Context<Self>,
    ) -> Option<Arc<Mutex<Vec<Follow>>>> {
        if !self.chat_accepts(room, job_id, generation) {
            return None;
        }
        let chat = self.chat.as_mut()?;
        chat.state.set_session(loaded.session);
        chat.error = loaded.error;
        chat.reply = loaded.reply;
        let result = match loaded.meta {
            Ok(meta) => {
                let status = chat.set_meta(&meta);
                chat.tick_elapsed(Utc::now());
                // Every job of an exact session ran on the same agent.
                let follows: Vec<Follow> = loaded
                    .logs
                    .into_iter()
                    .map(|log| Follow {
                        tail: ChatTail::new(&meta.info.agent, &log.job_id),
                        log,
                    })
                    .collect();
                if follows.is_empty() {
                    chat.restore_scroll();
                }
                if let Some(status) = status {
                    self.catch_up_room(room, job_id, status, cx);
                }
                (!follows.is_empty()).then(|| Arc::new(Mutex::new(follows)))
            }
            Err(error) => {
                self.chat_toast(text::could_not_read_job(job_id, &error), cx);
                None
            }
        };
        cx.notify();
        result
    }

    /// One beat arrived. Returns whether the live read is over.
    fn chat_beat(
        &mut self,
        generation: u64,
        room: &Path,
        job_id: &str,
        beat: Beat,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.chat_accepts(room, job_id, generation) {
            return true;
        }
        let Some(chat) = self.chat.as_mut() else {
            return true;
        };
        let mut changed = !beat.reset.is_empty();
        for job in &beat.reset {
            chat.state.forget_job(job);
        }
        changed |= chat.state.apply(beat.outcome);
        let status = beat.meta.as_ref().and_then(|meta| chat.set_meta(meta));
        changed |= chat.tick_elapsed(Utc::now());
        // The reply file says what the log may not: show it unless the log has a final one.
        if beat.own_done
            && let Some(text) = chat.reply.take()
            && !has_final(&chat.state, job_id)
        {
            chat.state.apply(ReadOutcome {
                items: vec![ChatItem {
                    job_id: job_id.to_owned(),
                    offset: u64::MAX,
                    event_id: Some(format!("reply-{job_id}")),
                    kind: ChatKind::AgentMessage { text, final_: true },
                }],
                ..ReadOutcome::default()
            });
            changed = true;
        }
        if chat.restore.is_some() {
            chat.restore_scroll();
            changed = true;
        }
        if changed {
            cx.notify();
        }
        if let Some(status) = status {
            self.catch_up_room(room, job_id, status, cx);
        }
        beat.done
    }

    /// Reads the room again when the chat's job record is ahead of what the chair cards and the
    /// rail show, so both change with the chat. An older read still running is dropped.
    fn catch_up_room(&mut self, room: &Path, job_id: &str, status: Status, cx: &mut Context<Self>) {
        if self.shell.selected() == Some(room)
            && let Some(Details::Ready(details)) = self.shell.details()
            && details.shows_other_state(job_id, status)
        {
            self.read_selected_room(cx);
        }
    }

    fn chat_toast(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        chat.toast_seq += 1;
        let seq = chat.toast_seq;
        chat.toast = Some((seq, text));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST).await;
            let _ = this.update(cx, |app, cx| {
                if let Some(chat) = app.chat.as_mut()
                    && chat.toast.as_ref().is_some_and(|(s, _)| *s == seq)
                {
                    chat.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// The session-wide "Hide content" switch: the chair chat, its previews and the leader chats.
    pub(super) fn toggle_hide_content(&mut self) {
        let hide = self.previews.toggle_hide_content();
        if let Some(chat) = self.chat.as_mut() {
            chat.state.hide_content = hide;
        }
        self.leader_chats.set_hide_content(hide);
    }

    fn chat_event(&mut self, event: ChatEvent, cx: &mut Context<Self>) {
        if event == ChatEvent::ToggleHideContent {
            self.toggle_hide_content();
            cx.notify();
            return;
        }
        if let ChatEvent::Open(target) = event {
            let Some(chat) = self.chat.as_ref() else {
                return;
            };
            let room = chat.state.room.clone();
            self.open_tag(&room, target, cx);
            return;
        }
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        match event {
            ChatEvent::ToggleRow(id) => {
                chat.state.toggle(&id);
                cx.notify();
            }
            ChatEvent::ScrollToBottom => {
                chat.state.follow();
                chat.scroll.scroll_to_bottom();
                cx.notify();
            }
            ChatEvent::Scrolled => {
                let before = (chat.state.follow_tail, chat.state.new_messages);
                report_scroll(&mut chat.state, &chat.scroll);
                if before != (chat.state.follow_tail, chat.state.new_messages) {
                    cx.notify();
                }
            }
            ChatEvent::Back => self.close_chat(cx),
            ChatEvent::LoadEarlier => {
                // The reader keeps the window it started with, so there is nothing more to read.
                self.chat_toast(text::log_truncated().into(), cx);
            }
            ChatEvent::StopJob => {
                // The cancel question lives on the chair tile, which the chat covers: name the job
                // and leave Cancel on the Jobs tab as the way.
                let text = text::cancel_in_jobs_tab(&chat.state.job_id);
                self.chat_toast(text, cx);
            }
            ChatEvent::Open(_) => {}
            ChatEvent::ToggleHideContent => {}
        }
    }

    /// A modal that has the keyboard and takes Escape before the chat does.
    pub(super) fn chat_modal_open(&self) -> bool {
        self.sidebar_state.room_menu.is_some()
            || self.sidebar_state.rename_dialog.is_some()
            || !matches!(self.closing, Closing::Open)
            || self.login.is_some()
            || self.takeover.is_some()
    }

    /// The chat opened from the Leader tab, shown in the raised chairs dock instead of over
    /// the center area: its room and job.
    pub(super) fn docked_chat(&self) -> Option<(&Path, &str)> {
        self.chat
            .as_ref()
            .filter(|chat| {
                Tab::from_setting(&chat.state.origin_tab) == Tab::Leader
                    && self.shown_tab() == Tab::Leader
            })
            .map(|chat| chat.state.key())
    }

    /// Escape: an open dropdown first, then a modal; otherwise the chat closes. Always consumed,
    /// so it never reaches a terminal.
    pub(super) fn chat_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            return;
        }
        cx.stop_propagation();
        if self.dropdown.open().is_some() {
            self.close_dropdown(cx);
        } else if !self.chat_modal_open() {
            self.close_chat(cx);
        }
    }

    /// Moves the keyboard to the chat when it asked for it. Returns whether a chat is open.
    pub(super) fn focus_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(chat) = self.chat.as_mut() else {
            return false;
        };
        chat.focus_pending = false;
        chat.focus.focus(window, cx);
        true
    }

    /// The open chat, `None` while no chat is open. A docked one is drawn beside the rail of
    /// chairs; any other covers the center area.
    pub(super) fn chat_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.chat.as_ref().is_some_and(|chat| chat.focus_pending) {
            self.focus_chat(window, cx);
        }
        let docked = self.docked_chat().is_some();
        let chat = self.chat.as_ref()?;
        let theme = self.theme.clone();
        let window_width = f32::from(window.viewport_size().width);
        let width = center_width(
            window_width,
            self.sidebar_open,
            theme.sizes.sidebar_width_at(window_width),
        );
        let width = if docked {
            self.dock_conversation_width(width)
        } else {
            width
        };
        let this = cx.entity().downgrade();
        let emit: Emit = Rc::new(move |event, _, app| {
            let _ = this.update(app, |app, cx| app.chat_event(event, cx));
        });
        let ctx = ChatCtx {
            theme: &theme,
            fonts: &self.fonts,
            usable_width: width,
            agent_name: &chat.info.agent,
            prompt_name: None,
            frame: self.motion_frame.clone(),
            emit,
        };
        let header = HeaderInfo {
            chair: &chat.info.chair,
            agent: &chat.info.agent,
            role: &chat.info.role,
            elapsed_secs: chat.elapsed_secs,
        };
        let c = &theme.colors;
        let view = div()
            .id("chat-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(hsla(theme.backdrop(c.base)))
            .track_focus(&chat.focus)
            .when(!docked, |el| {
                el.on_key_down(
                    cx.listener(|this, event: &KeyDownEvent, _, cx| this.chat_key(event, cx)),
                )
            })
            .child(chat_header(&ctx, &chat.state, &header))
            .children(
                Some(read_notices(
                    chat.error.as_deref(),
                    chat.state.session_errors(),
                    chat.state.hide_content,
                ))
                .filter(|notices| !notices.is_empty())
                .map(|notices| {
                    div()
                        .id("chat-read-errors")
                        .flex_none()
                        .max_h(px(96.))
                        .overflow_y_scroll()
                        .px(px(theme.sizes.pad))
                        .py(px(theme.sizes.pad_small))
                        .border_b_1()
                        .border_color(hsla(c.line_soft))
                        .text_size(px(theme.sizes.text_small))
                        .text_color(hsla(c.text))
                        .children(notices.into_iter().map(SharedString::from))
                }),
            )
            .child(chat_body(&ctx, &chat.state, &chat.scroll))
            .children(chat.toast.as_ref().map(|(_, text)| {
                div()
                    .absolute()
                    .bottom(px(theme.sizes.pad))
                    .left(px(theme.sizes.pad))
                    .px(px(theme.sizes.pad))
                    .py(px(theme.sizes.pad_small))
                    .rounded(px(theme.radii.button))
                    .bg(hsla(c.raised))
                    .border_1()
                    .border_color(hsla(c.line))
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.text))
                    .child(SharedString::from(text.clone()))
            }));
        let young = chat.opened_at.elapsed().as_millis() as u64;
        let slide_ms = theme.motion.select_ms;
        // The clip keeps the sliding chat inside the center area.
        let clip = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden();
        Some(if slide_plays(young, slide_ms, motion::moving()) {
            clip.child(view.with_animation(
                ElementId::NamedInteger("chat-slide".into(), chat.moves),
                Animation::new(Duration::from_millis(slide_ms)).with_easing(ease_in_out),
                |el, t| el.left(px((1.0 - t) * SLIDE_PX)),
            ))
            .into_any_element()
        } else {
            clip.child(view).into_any_element()
        })
    }
}

mod text {
    use roomia_i18n::t;

    pub fn chair(n: usize) -> String {
        t("chat.chair", "Chair {n}").replace("{n}", &n.to_string())
    }

    pub fn could_not_read_job(job_id: &str, error: &str) -> String {
        t(
            "chat.could_not_read_job",
            "Could not read job {job_id}: {error}",
        )
        .replace("{job_id}", job_id)
        .replace("{error}", error)
    }

    pub fn could_not_read_session(error: &str) -> String {
        t(
            "chat.could_not_read_session",
            "Could not read the session history: {error}",
        )
        .replace("{error}", error)
    }

    pub fn could_not_read_provenance(job_id: &str, error: &str) -> String {
        t(
            "chat.could_not_read_provenance",
            "Could not read the added context of job {job_id}: {error}",
        )
        .replace("{job_id}", job_id)
        .replace("{error}", error)
    }

    pub fn unreadable_turns(thread_id: &str, count: usize) -> String {
        let text = if count == 1 {
            t(
                "chat.unreadable_turns_one",
                "Could not read {count} saved message of thread {thread_id}",
            )
        } else {
            t(
                "chat.unreadable_turns_many",
                "Could not read {count} saved messages of thread {thread_id}",
            )
        };
        text.replace("{count}", &count.to_string())
            .replace("{thread_id}", thread_id)
    }

    pub fn log_truncated() -> &'static str {
        t(
            "chat.log_truncated",
            "Only the last part of a long log is kept; the full log is in the job folder",
        )
    }

    pub fn cancel_in_jobs_tab(job_id: &str) -> String {
        t(
            "chat.cancel_in_jobs_tab",
            "Job {job_id} can be cancelled from the Jobs tab",
        )
        .replace("{job_id}", job_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_open_chat_of_the_same_generation_accepts_a_result() {
        let room = Path::new("/room");
        let open = Some((room, "j1", 3));
        assert!(accepts(open, room, "j1", 3));
        assert!(!accepts(open, room, "j1", 2));
        assert!(!accepts(open, room, "j2", 3));
        assert!(!accepts(open, Path::new("/other"), "j1", 3));
        assert!(!accepts(None, room, "j1", 3));
    }

    fn wanted(ids: &[&str]) -> Vec<Wanted> {
        ids.iter()
            .map(|id| Wanted {
                room: "/room".into(),
                job_id: (*id).into(),
                agent: "a".into(),
            })
            .collect()
    }

    fn generation_of(store: &PreviewStore, id: &str) -> u64 {
        store.entries[&(PathBuf::from("/room"), id.to_owned())].generation
    }

    #[test]
    fn previews_follow_the_busy_chairs() {
        let mut store = PreviewStore::default();
        assert!(!store.sync(&[]));
        assert!(store.sync(&wanted(&["j1", "j2"])));
        let first = generation_of(&store, "j1");
        assert!(store.sync(&wanted(&["j1"])));
        assert_eq!(store.entries.len(), 1);
        assert_eq!(generation_of(&store, "j1"), first);
        assert!(!store.sync(&[]));
        // A job that comes back is a new entry.
        store.sync(&wanted(&["j1"]));
        assert!(generation_of(&store, "j1") > first);
    }

    #[test]
    fn a_stale_preview_read_is_rejected_and_only_a_visible_change_notifies() {
        let room = Path::new("/room");
        let mut store = PreviewStore::default();
        store.sync(&wanted(&["j1"]));
        let generation = generation_of(&store, "j1");
        let message = |text: &str| ReadOutcome {
            items: vec![ChatItem {
                job_id: "j1".into(),
                offset: 1,
                event_id: Some(text.into()),
                kind: ChatKind::AgentMessage {
                    text: text.into(),
                    final_: false,
                },
            }],
            ..ReadOutcome::default()
        };
        let stale = store.apply(room, "j1", generation + 1, None, message("x"));
        assert_eq!(stale, None);
        assert_eq!(
            store.apply(room, "gone", generation, None, message("x")),
            None
        );
        let first = store.apply(room, "j1", generation, None, message("hello"));
        assert_eq!(first, Some(true));
        let empty = store.apply(room, "j1", generation, None, ReadOutcome::default());
        assert_eq!(empty, Some(false));
        let line = store.get(room, "j1").unwrap().activity_line(40);
        assert!(line.contains("hello"));
    }

    #[test]
    fn closing_returns_to_the_origin_tab() {
        for tab in Tab::ALL {
            let state = ChatState::new("/room", "j1", tab.name());
            assert!(Tab::from_setting(&state.origin_tab) == tab);
        }
    }

    #[test]
    fn the_slide_plays_only_while_young_and_moving() {
        assert!(slide_plays(0, 180, true));
        assert!(slide_plays(180, 180, true));
        assert!(!slide_plays(181, 180, true));
        assert!(!slide_plays(0, 180, false));
        assert!(!slide_plays(0, 0, true));
    }

    #[test]
    fn the_center_is_the_window_less_an_open_sidebar() {
        assert_eq!(center_width(1000.0, true, 244.0), 756.0);
        assert_eq!(center_width(1000.0, false, 244.0), 1000.0);
        assert_eq!(center_width(100.0, true, 244.0), 0.0);
    }

    #[test]
    fn a_reset_drops_the_items_read_before_it() {
        let item = |id: &str| ChatItem {
            job_id: "j".into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::Thinking,
        };
        let mut out = ReadOutcome::default();
        merge(
            &mut out,
            ReadOutcome {
                items: vec![item("a")],
                ..ReadOutcome::default()
            },
        );
        merge(
            &mut out,
            ReadOutcome {
                items: vec![item("b")],
                reset: true,
                gap_before: true,
            },
        );
        assert!(out.reset && out.gap_before);
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].event_id.as_deref(), Some("b"));
    }

    #[test]
    fn hide_content_is_shared_by_open_chat_and_previews_across_toggles() {
        let room = Path::new("/room");
        let mut store = PreviewStore::default();
        assert!(!store.hide_content);

        store.sync(&wanted(&["j1"]));
        let gen1 = generation_of(&store, "j1");
        let item = |job: &str, text: &str| ReadOutcome {
            items: vec![ChatItem {
                job_id: job.into(),
                offset: 1,
                event_id: Some(format!("{job}-{text}")),
                kind: ChatKind::AgentMessage {
                    text: text.into(),
                    final_: false,
                },
            }],
            ..ReadOutcome::default()
        };
        store.apply(room, "j1", gen1, None, item("j1", "secret"));
        let preview = store.get(room, "j1").unwrap();
        assert_eq!(preview.activity_line(40), "secret");
        assert_eq!(
            preview.recent_messages(3),
            vec![(Who::Agent, "secret".to_owned())]
        );

        let mut chat = store.new_state(room, "j1", Tab::Leader.name());
        chat.apply(item("j1", "secret"));
        assert!(!chat.hide_content);

        chat.hide_content = store.toggle_hide_content();
        assert!(store.hide_content);
        assert!(chat.hide_content);
        assert_eq!(chat.activity_line(40), MASK);
        assert_eq!(chat.recent_messages(3), vec![(Who::Agent, MASK.to_owned())]);
        let preview = store.get(room, "j1").unwrap();
        assert_eq!(preview.activity_line(40), MASK);
        assert_eq!(
            preview.recent_messages(3),
            vec![(Who::Agent, MASK.to_owned())]
        );

        // A newly synced preview and a newly opened chat (after Back) inherit the flag.
        store.sync(&wanted(&["j1", "j2"]));
        let gen2 = generation_of(&store, "j2");
        store.apply(room, "j2", gen2, None, item("j2", "other"));
        let preview2 = store.get(room, "j2").unwrap();
        assert_eq!(preview2.activity_line(40), MASK);
        assert_eq!(
            preview2.recent_messages(3),
            vec![(Who::Agent, MASK.to_owned())]
        );
        let mut reopened = store.new_state(room, "j2", Tab::Leader.name());
        reopened.apply(item("j2", "other"));
        assert!(reopened.hide_content);
        assert_eq!(
            reopened.recent_messages(3),
            vec![(Who::Agent, MASK.to_owned())]
        );

        // Toggling off unmasks existing previews and future chats.
        reopened.hide_content = store.toggle_hide_content();
        assert!(!store.hide_content);
        assert!(!reopened.hide_content);
        assert_eq!(store.get(room, "j1").unwrap().activity_line(40), "secret");
        assert_eq!(
            store.get(room, "j2").unwrap().recent_messages(3),
            vec![(Who::Agent, "other".to_owned())]
        );
        assert!(!store.new_state(room, "j1", Tab::Leader.name()).hide_content);
    }

    /// A room with two jobs of one session, each with a log whose event id is `item_0`.
    fn session_room(root: &Path) -> PathBuf {
        let project = roomia_platform::fs::canonicalize(root)
            .unwrap()
            .join("project");
        let room = project.join(".roomia");
        let jobs = room.join("jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(room.join("sessions.json"), "{}").unwrap();
        std::fs::write(
            room.join("room.toml"),
            format!("workspace = {project:?}\n[room]\nchairs = 1\n"),
        )
        .unwrap();
        for (id, minute) in [("j0001", 1), ("j0002", 2)] {
            std::fs::write(
                jobs.join(format!("{id}.json")),
                format!(
                    r#"{{"id":"{id}","status":"done","agent":"codex","account":"work",
                       "task":"Task {id}","started":"2026-12-01T10:{minute:02}:00Z",
                       "finished":"2026-12-01T10:{minute:02}:30Z","pid":0,"session":"s1"}}"#
                ),
            )
            .unwrap();
            std::fs::write(
                jobs.join(format!("{id}.log")),
                format!(
                    r#"{{"type":"item.completed","item":{{"id":"item_0","type":"agent_message","text":"answer {id}"}}}}"#
                ),
            )
            .unwrap();
        }
        room
    }

    #[test]
    fn the_chat_reads_every_log_of_the_session_without_merging_repeated_ids() {
        let dir = tempfile::tempdir().unwrap();
        let room = session_room(dir.path());
        let loaded = load(&room, "j0001", 1024);
        assert_eq!(loaded.error, None);
        assert_eq!(loaded.session.turns.len(), 2);
        let follows = loaded
            .logs
            .into_iter()
            .map(|log| Follow {
                tail: ChatTail::new("codex", &log.job_id),
                log,
            })
            .collect();
        let read = beat(&Mutex::new(follows), &room, "j0001", true);
        assert!(read.done && read.own_done);
        let mut state = ChatState::new(&room, "j0001", "chairs");
        state.set_session(loaded.session);
        state.apply(read.outcome);
        let texts: Vec<String> = state
            .display_items()
            .into_iter()
            .filter_map(|item| match item.kind {
                ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => {
                    Some(text)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            ["Task j0001", "answer j0001", "Task j0002", "answer j0002"]
        );
        // Both job ids stay resolvable, so a mention of an earlier job opens it.
        assert!(state.timeline().link_tasks().contains("j0001"));
        assert!(state.timeline().link_tasks().contains("j0002"));
    }

    #[test]
    fn an_unreadable_session_is_reported_and_the_own_log_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let room = session_room(dir.path());
        std::fs::create_dir_all(room.join("threads/j0001")).unwrap();
        std::fs::write(room.join("threads/j0001/thread.json"), "not json").unwrap();
        let loaded = load(&room, "j0001", 1024);
        assert!(loaded.error.is_some());
        assert_eq!(loaded.logs.len(), 1);
        assert_eq!(loaded.logs[0].job_id, "j0001");
    }

    #[test]
    fn partial_reads_are_listed_and_their_details_masked() {
        let errors = [
            SessionReadError::UnreadableTurns {
                thread_id: "j1".into(),
                count: 2,
            },
            SessionReadError::Provenance {
                job_id: "j2".into(),
                error: "secret".into(),
            },
        ];
        assert!(read_notices(None, &[], false).is_empty());
        let shown = read_notices(Some("boom"), &errors, false);
        assert_eq!(shown.len(), 3);
        assert!(shown[0].contains("boom") && shown[2].contains("secret"));
        let hidden = read_notices(Some("boom"), &errors, true).join("\n");
        assert!(!hidden.contains("boom") && !hidden.contains("secret"));
        assert!(hidden.contains("j1") && hidden.contains("j2"));
    }
}
