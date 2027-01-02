//! The chair chat controller: opens the chat of one job over the center area, reads the logs of
//! its exact session live, and closes it again. The chat replaces the tab content only while it is open; the leader
//! terminals and `center.layout` are not touched. Every read runs on the background executor, and
//! its result is dropped unless the chat it was started for is still the open one.

use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use gpui::{
    Animation, AnimationExt, AnyElement, AppContext, Context, ElementId, Entity, FocusHandle,
    Focusable, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, PathPromptOptions,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Task, Window, div, ease_in_out,
    point, prelude::FluentBuilder, px,
};
use roomia_core::{
    chat::{ChatItem, ChatKind},
    jobs::Status,
    registry::RoomPaths,
    room::Room,
    thread::{Author, DeliveryState, Thread, ThreadId, Turn, TurnId},
    view,
};
use roomia_platform::fs::open_nofollow;

use super::{
    RoomiaApp, Tab, hsla,
    leader_chat::{
        ATTACH_FILE_CAP, attach_error, attach_picker_failed, attach_prompt, reading_column,
    },
    motion,
    terminal::Closing,
    widgets::{
        button,
        chat::{ChatCtx, ChatEvent, Emit, HeaderInfo, chat_body, chat_header, report_scroll},
        chat_links::{
            AttachPathError, LinkTarget, list_workspace_files, validate_workspace_file,
            validate_workspace_files,
        },
        composer::{AttachEvent, Composer, ComposerEvent},
        modal_backdrop, modal_card, modal_title,
    },
};
use crate::state::{
    Details,
    chair_dock::KeptView,
    chair_reply::{self, ChairReply, Outgoing, Target},
    chat::{ChatSession, ChatState, MASK, SessionReadError, Who},
    chat_drafts::{DraftKey, SendId},
    job_read::{
        ChatTail, JobCommand, ReadOutcome, parse_page, reply_target_in, retain_items,
        session_thread_in, turn_of,
    },
    jobs::cancellable,
    leader_chat::Earlier,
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
/// How long until a failed load is tried again.
const LOAD_RETRY: Duration = Duration::from_secs(3);
/// Bytes of a log one "Load earlier" window holds.
const EARLIER_BYTES: u64 = 512 * 1024;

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
    /// Where a reply goes; `None` when the job's record or thread cannot be read.
    target: Option<Target>,
    /// The logs to read, the session's oldest job first.
    logs: Vec<Log>,
}

/// One log of the session.
struct Log {
    job_id: String,
    path: PathBuf,
    finished: bool,
    /// The reply file (`.md`) of the chat's own job, and how many bytes of it are read.
    reply: Option<(PathBuf, u64)>,
}

/// The reply file of a job as read.
#[derive(Debug, PartialEq)]
struct ReplyText {
    text: String,
    /// The file is longer than what was read.
    cut: bool,
}

/// A log that still has to be read.
struct Follow {
    log: Log,
    tail: ChatTail,
    /// The log was read to its end after the job finished.
    drained: bool,
}

impl Follow {
    fn new(agent: &str, log: Log) -> Self {
        Self {
            tail: ChatTail::new(agent, &log.job_id),
            log,
            drained: false,
        }
    }
}

/// What one beat of the live read found.
#[derive(Default)]
struct Beat {
    outcome: ReadOutcome,
    /// Jobs whose log was replaced: what was read from them before is dropped.
    reset: Vec<String>,
    /// The record of the chat's own job.
    meta: Option<Meta>,
    /// The session, read again when the job's status changed: a send-back reason is in its
    /// history.
    session: Option<Result<ChatSession, String>>,
    /// Where a reply goes now, read with the record of an open conversation.
    target: Option<Target>,
    /// The saved turns of the chat's own job, read with `target`.
    thread: Option<Thread>,
    /// The reply file of the chat's own job, read when a turn of it has finished.
    reply: Option<ReplyText>,
    /// The chat's own job was finished and its log has been read to its end.
    own_done: bool,
    /// Every log of the session has been read to its end.
    done: bool,
}

/// A short notice over the chat. Its error can quote a record, so Hide content shows `masked`.
struct Toast {
    seq: u64,
    text: String,
    masked: String,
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
    /// Counts the reply files shown, so the one of a later turn does not replace an earlier one.
    replies: u64,
    /// Why the session could not be read; partial failures are kept in the state.
    error: Option<String>,
    /// The load failed and was said so; it is being tried again.
    load_failed: bool,
    /// Where a reply goes, as last read.
    target: Option<Target>,
    /// The draft slot of the session `target` names.
    draft: Option<DraftKey>,
    /// The reply composer, only while the job takes replies.
    editor: Option<Entity<Composer>>,
    /// Why the last context file was not added.
    attach_error: Option<&'static str>,
    /// The system file chooser is open.
    attach_picking: bool,
    /// The next beat reads the job record too, to show a turn just sent.
    check_now: bool,
    scroll: ScrollHandle,
    /// The view this conversation was left with, until the log is read and it can be scrolled.
    restore: Option<KeptView>,
    focus: FocusHandle,
    focus_pending: bool,
    opened_at: Instant,
    /// Counts opens, so each slide has its own animation id.
    moves: u64,
    toast: Option<Toast>,
    toast_seq: u64,
    /// The session's logs by job, oldest first, for reading earlier messages.
    logs: Vec<(String, PathBuf)>,
    /// The window with earlier messages; `state` keeps following the logs meanwhile.
    history: Option<ChatState>,
    /// An earlier page is being read.
    loading: bool,
    /// "Stop job" was pressed and waits for the person to confirm.
    confirm_stop: bool,
    /// The failed turn whose Resend offer was dismissed or used.
    dismissed_turn: Option<TurnId>,
    /// The load and the live read. Dropping it ends them.
    _task: Option<Task<()>>,
}

impl ChatController {
    fn visible(&self) -> &ChatState {
        self.history.as_ref().unwrap_or(&self.state)
    }

    fn visible_mut(&mut self) -> &mut ChatState {
        self.history.as_mut().unwrap_or(&mut self.state)
    }

    fn take_earlier(&mut self, page: Option<EarlierItems>) {
        let Some(page) = page else {
            self.visible_mut().earlier_history = false;
            return;
        };
        let mut history = self.visible().prepend(Earlier {
            items: page.items,
            before: 0,
        });
        history.earlier_history = page.more;
        self.history = Some(history);
    }

    /// The saved turns of the chat's own job.
    fn own_thread(&self) -> Option<&Thread> {
        self.state
            .threads()
            .iter()
            .find(|thread| thread.id.as_str() == self.state.job_id)
    }

    /// What the composer shows; `None` for a job that takes no reply.
    fn composer_reply(&self) -> Option<ChairReply> {
        composer_reply(self.target.as_ref())
    }

    /// Whether the job holds a conversation, so a later turn can make it run again.
    fn conversation_open(&self) -> bool {
        self.target.as_ref().is_some_and(in_conversation)
    }

    /// Takes a read of the job record. Returns the job's status when it differs from the last
    /// read's.
    fn set_meta(&mut self, meta: &Meta) -> Option<Status> {
        self.info = meta.info.clone();
        self.started = Some(meta.started);
        self.finished = meta.finished;
        if !cancellable(meta.status) {
            self.confirm_stop = false;
        }
        (self.status.replace(meta.status) != Some(meta.status)).then_some(meta.status)
    }

    /// Scrolls to where the conversation was left, once its rows are there.
    fn restore_scroll(&mut self) {
        let Some(view) = self.restore.take() else {
            return;
        };
        if let Some(scroll) = view.place(&mut self.state) {
            self.scroll.set_offset(point(px(0.0), px(-scroll)));
        }
    }

    /// How the conversation is left now.
    fn kept_view(&self) -> KeptView {
        let scroll = -f32::from(self.scroll.offset().y);
        KeptView::leave(&self.state, self.history.as_ref(), scroll)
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

fn composer_reply(target: Option<&Target>) -> Option<ChairReply> {
    target
        .map(|target| chair_reply::reply(&target.facts))
        .filter(|reply| reply.composer)
}

fn in_conversation(target: &Target) -> bool {
    target.facts.conversation.is_some()
}

/// The turns still in the queue, oldest first. The job record can name a turn as running before
/// the thread does, so only the newest `waiting` queued ones are offered.
fn waiting_turns(thread: &Thread, waiting: usize) -> Vec<&Turn> {
    let queued: Vec<&Turn> = thread
        .turns
        .iter()
        .filter(|turn| turn.state == DeliveryState::Queued)
        .collect();
    let claimed = queued.len().saturating_sub(waiting);
    queued.into_iter().skip(claimed).collect()
}

/// The newest unfinished turn, when it is the person's own and can be sent again.
fn resendable<'a>(thread: &'a Thread, facts: &chair_reply::Facts) -> Option<&'a Turn> {
    if facts.conversation.is_none() || !chair_reply::reply(facts).retry {
        return None;
    }
    thread
        .turns
        .iter()
        .rev()
        .find(|turn| {
            !matches!(
                turn.state,
                DeliveryState::Completed | DeliveryState::Cancelled
            )
        })
        .filter(|turn| {
            matches!(turn.state, DeliveryState::Failed | DeliveryState::Ambiguous)
                && matches!(turn.author, Author::Person)
        })
}

/// What one "Load earlier" found.
struct EarlierItems {
    items: Vec<ChatItem>,
    /// Something may still come before them.
    more: bool,
}

/// Whether the offset of an item is a place in its job's log.
fn from_log(item: &ChatItem) -> bool {
    item.offset != u64::MAX
        && !item
            .event_id
            .as_deref()
            .is_some_and(|id| id.starts_with("task-") || id.starts_with("revision-"))
}

/// The turn of its log that `item` belongs to, also for an id that [`scope_events`] changed.
fn shown_turn(item: &ChatItem) -> i64 {
    item.event_id.as_deref().map_or(0, |id| {
        let own = id
            .strip_prefix(item.job_id.as_str())
            .and_then(|rest| rest.strip_prefix('/'));
        turn_of(own.unwrap_or(id))
    })
}

/// Blocking: the newest page of records that come before what `shown` holds of each log, from
/// the newest job of the session that has any. `None` when there is nothing earlier.
fn read_earlier(
    logs: &[(String, PathBuf)],
    agent: &str,
    own: &str,
    shown: &[ChatItem],
) -> std::io::Result<Option<EarlierItems>> {
    // Where the oldest item shown of each log is, and its turn.
    let mut first: HashMap<&str, (u64, i64)> = HashMap::new();
    for item in shown.iter().filter(|item| from_log(item)) {
        let at = (item.offset, shown_turn(item));
        let oldest = first.entry(item.job_id.as_str()).or_insert(at);
        if at.0 < oldest.0 {
            *oldest = at;
        }
    }
    let ids: HashSet<&str> = shown
        .iter()
        .filter_map(|item| item.event_id.as_deref())
        .collect();
    for (index, (job_id, path)) in logs.iter().enumerate().rev() {
        let mut file = match open_nofollow(path, OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let len = file.metadata()?.len();
        let (end, mut turn) = first.get(job_id.as_str()).copied().unwrap_or((u64::MAX, 0));
        let mut end = end.min(len);
        while end > 0 {
            let from = end.saturating_sub(EARLIER_BYTES);
            // One byte early to learn whether `from` begins a line.
            let read_from = from.saturating_sub(1);
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(read_from))?;
            (&mut file).take(end - read_from).read_to_end(&mut bytes)?;
            let skip = if from == 0 {
                0
            } else {
                bytes
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |newline| newline + 1)
            };
            if skip >= bytes.len() {
                // Inside one record longer than the window: leave it out.
                end = from;
                continue;
            }
            let start = read_from + skip as u64;
            let (mut items, page_turn) = parse_page(agent, job_id, &bytes[skip..], start, turn);
            turn = page_turn;
            if job_id != own {
                scope_events(&mut items, job_id);
            }
            items.retain(|item| item.event_id.as_deref().is_none_or(|id| !ids.contains(id)));
            if !items.is_empty() {
                // Bounded like the live read; the next page reads what this one drops.
                let mut page = Vec::new();
                let cut = retain_items(&mut page, items).is_some();
                return Ok(Some(EarlierItems {
                    items: page,
                    more: cut || start > 0 || index > 0,
                }));
            }
            end = start;
        }
    }
    Ok(None)
}

/// The line over the composer: what sending does when the turn does not simply start now.
fn composer_hint(reply: &ChairReply) -> Option<String> {
    if let Some(limit) = reply.raises_limit {
        return Some(text::raises_limit(limit));
    }
    reply.queued_label?;
    Some(match reply.queued_turns {
        0 => text::waits_for_agent().to_owned(),
        waiting => text::waits_behind(waiting),
    })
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

/// Reads what was appended to the log, in at most `reads` calls. A call inside a long record gives
/// no items, so only the position tells the end. Returns whether there was anything to read.
fn read_log(tail: &mut ChatTail, path: &Path, reads: usize) -> (ReadOutcome, bool) {
    let mut read = ReadOutcome::default();
    let mut moved = false;
    for _ in 0..reads {
        let from = tail.offset();
        let next = tail.read_new(path);
        let more = next.reset || tail.offset() != from;
        merge(&mut read, next);
        if !more {
            break;
        }
        moved = true;
    }
    (read, moved)
}

/// `text`, or the mask while Hide content is on.
fn masked(text: &str, hide: bool) -> String {
    if hide {
        MASK.to_owned()
    } else {
        text.to_owned()
    }
}

/// One line for each part of the session that could not be read. Error details can quote a
/// record, so they are masked with the rest of the content.
fn read_notices(error: Option<&str>, partial: &[SessionReadError], hide: bool) -> Vec<String> {
    let shown = |detail: &str| masked(detail, hide);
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
fn read_reply(path: &Path, limit: u64) -> Option<ReplyText> {
    let file = std::fs::File::open(path).ok()?;
    let cut = file.metadata().ok()?.len() > limit;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    // The limit can fall inside a character.
    let text = if cut {
        text.trim_end_matches(char::REPLACEMENT_CHARACTER)
    } else {
        &*text
    };
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(ReplyText { text, cut })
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

/// Blocking: the whole session of one job, its record and the logs to read. When the session
/// cannot be read, the job's own log is still read and the failure is returned. The live read
/// takes at most `reply_bytes` of the reply file once the job has finished.
fn load(room_path: &Path, job_id: &str, reply_bytes: u64) -> Loaded {
    let room = match crate::state::read::open_room(room_path, &RoomPaths::read()) {
        Ok(room) => room,
        Err(error) => {
            return Loaded {
                session: ChatSession::default(),
                error: None,
                meta: Err(error),
                target: None,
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
    let reply = view::job_file(&room, job_id, "md")
        .ok()
        .map(|path| (path, reply_bytes));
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
                reply: reply.clone().filter(|_| own),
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
            reply,
        });
    }
    Loaded {
        session,
        error,
        meta,
        target: reply_target_in(&room, job_id).ok(),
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
/// reads the job records. A finished job's log is read to its end, drained and let go, except the
/// chat's own while its conversation is `open`: the next turn goes on in the same log. The
/// session is read again when the job's status is not `seen`.
fn beat(
    follows: &Mutex<Vec<Follow>>,
    room_path: &Path,
    job_id: &str,
    check: bool,
    open: bool,
    seen: Option<Status>,
) -> Beat {
    let mut follows = follows.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut out = Beat::default();
    if check && let Ok(room) = crate::state::read::open_room(room_path, &RoomPaths::read()) {
        out.meta = read_meta(&room, job_id).ok();
        if out
            .meta
            .as_ref()
            .is_some_and(|meta| Some(meta.status) != seen)
        {
            out.session = Some(session_thread_in(&room, job_id));
        }
        if open {
            out.target = reply_target_in(&room, job_id).ok();
            out.thread = ThreadId::new(job_id)
                .and_then(|id| Thread::load(room.path(), &id))
                .ok()
                .flatten();
        }
        for follow in follows.iter_mut() {
            let own = follow.log.job_id == job_id;
            if follow.log.finished && !(own && open) {
                continue;
            }
            let status = if own {
                out.meta.as_ref().map(|meta| meta.status)
            } else {
                read_meta(&room, &follow.log.job_id)
                    .ok()
                    .map(|meta| meta.status)
            };
            if let Some(status) = status {
                follow.log.finished = finished_status(status);
            }
        }
    }
    // The conversation as just read, so its last turn is not followed for one beat more.
    let open = out.target.as_ref().map_or(open, in_conversation);
    follows.retain_mut(|follow| {
        let keep = open && follow.log.job_id == job_id;
        // An idle conversation is only looked at together with its record.
        if keep && follow.log.finished && follow.drained && !check {
            return true;
        }
        let Follow { log, tail, drained } = follow;
        // A finished job is read to the end; a running one gets a bounded number of reads.
        let reads = if log.finished {
            usize::MAX
        } else {
            READS_PER_BEAT
        };
        let (mut read, moved) = read_log(tail, &log.path, reads);
        if log.finished {
            read.items.extend(tail.drain());
            // The job writes its reply before its record says finished. A turn that came and went
            // between two reads of the record is seen only by what it appended to the log.
            if (moved || !*drained)
                && let Some((path, limit)) = &log.reply
            {
                out.reply = read_reply(path, *limit);
            }
        }
        *drained = log.finished;
        if log.job_id != job_id {
            scope_events(&mut read.items, &log.job_id);
        }
        if read.reset {
            out.reset.push(log.job_id.clone());
        }
        out.outcome.gap_before |= read.gap_before;
        out.outcome.items.append(&mut read.items);
        !log.finished || keep
    });
    out.own_done = !follows
        .iter()
        .any(|follow| follow.log.job_id == job_id && !follow.drained);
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
        outcome = read_log(&mut tail, path, READS_PER_BEAT).0;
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

    /// Whether Hide content is on for the session.
    pub(super) fn hides_content(&self) -> bool {
        self.previews.hide_content
    }

    /// The last `n` messages of a busy chair's job for the hover, oldest first. Honours
    /// `hide_content`.
    pub(super) fn chat_recent(&self, room: &Path, job_id: &str, n: usize) -> Vec<(Who, String)> {
        self.chat_source(room, job_id)
            .map(|state| state.recent_messages(n))
            .unwrap_or_default()
    }

    /// The busy chairs whose tiles are on screen: those of the selected room on the Leader tab,
    /// while no chat covers them and the window is active and visible.
    fn wanted_previews(&self) -> Vec<Wanted> {
        if !self.presence.visible()
            || !self.window_active
            || self.chat.is_some()
            || self.shown_tab() != Tab::Leader
        {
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
                    let Ok((every, presence)) =
                        this.read_with(cx, |app, _| app.poll_wait(PREVIEW_POLL_MS))
                    else {
                        return;
                    };
                    presence.pause(every, cx.background_executor()).await;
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
            view.open(&mut state);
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
            replies: 0,
            error: None,
            load_failed: false,
            target: None,
            draft: None,
            editor: None,
            attach_error: None,
            attach_picking: false,
            check_now: false,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            focus_pending: true,
            opened_at: Instant::now(),
            moves: generation,
            toast: None,
            toast_seq: 0,
            logs: Vec::new(),
            history: None,
            loading: false,
            confirm_stop: false,
            dismissed_turn: None,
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
            let follows = loop {
                let loaded = {
                    let (room, job_id) = (room.clone(), job_id.clone());
                    cx.background_executor()
                        .spawn(async move { load(&room, &job_id, reply_bytes) })
                        .await
                };
                let failed = loaded.meta.is_err();
                let started = this.update(cx, |app, cx| {
                    app.chat_loaded(generation, &room, &job_id, loaded, cx)
                });
                match started {
                    Ok(Some(follows)) => break follows,
                    // Closing the chat drops this task, which ends the retries.
                    Ok(None) if failed => cx.background_executor().timer(LOAD_RETRY).await,
                    _ => return,
                }
            };
            let mut beats = 0u32;
            loop {
                if beats > 0 {
                    let Ok((every, presence)) =
                        this.read_with(cx, |app, _| app.poll_wait(CHAT_POLL_MS))
                    else {
                        return;
                    };
                    presence.pause(every, cx.background_executor()).await;
                }
                let asked = this.update(cx, |app, _| {
                    if !app.chat_accepts(&room, &job_id, generation) {
                        return None;
                    }
                    let chat = app.chat.as_mut()?;
                    let now = std::mem::take(&mut chat.check_now);
                    // A session that could not be read is tried again with each check.
                    let seen = chat.status.filter(|_| chat.error.is_none());
                    Some((now, chat.conversation_open(), seen))
                });
                let Ok(Some((now, open, seen))) = asked else {
                    return;
                };
                let check = now || beats.is_multiple_of(STATUS_EVERY);
                beats += 1;
                let result = {
                    let follows = follows.clone();
                    let (room, job_id) = (room.clone(), job_id.clone());
                    cx.background_executor()
                        .spawn(async move { beat(&follows, &room, &job_id, check, open, seen) })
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
        if let Some(target) = loaded.target {
            self.set_chat_target(target);
        }
        let chat = self.chat.as_mut()?;
        chat.state.set_session(loaded.session);
        chat.error = loaded.error;
        chat.logs = loaded
            .logs
            .iter()
            .map(|log| (log.job_id.clone(), log.path.clone()))
            .collect();
        let result = match loaded.meta {
            Ok(meta) => {
                let status = chat.set_meta(&meta);
                chat.tick_elapsed(Utc::now());
                // Every job of an exact session ran on the same agent.
                let follows: Vec<Follow> = loaded
                    .logs
                    .into_iter()
                    .map(|log| Follow::new(&meta.info.agent, log))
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
                // Said once, not with every retry.
                if !std::mem::replace(&mut chat.load_failed, true) {
                    self.chat_toast(&error, |error| text::could_not_read_job(job_id, error), cx);
                }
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
        let retargeted = beat
            .target
            .is_some_and(|target| self.set_chat_target(target));
        let Some(chat) = self.chat.as_mut() else {
            return true;
        };
        let mut changed = retargeted || !beat.reset.is_empty();
        if let Some(read) = beat.session {
            match read {
                Ok(session) => {
                    if let Some(history) = &mut chat.history {
                        history.set_session(session.clone());
                    }
                    chat.state.set_session(session);
                    chat.error = None;
                }
                Err(error) => chat.error = Some(error),
            }
            changed = true;
        }
        if let Some(thread) = beat.thread {
            if let Some(history) = &mut chat.history {
                changed |= history.set_thread(thread.clone());
            }
            changed |= chat.state.set_thread(thread);
        }
        for job in &beat.reset {
            chat.state.forget_job(job);
        }
        if !beat.reset.is_empty() {
            // The pages were read from a file that was replaced.
            chat.history = None;
            chat.loading = false;
        }
        if !beat.outcome.items.is_empty()
            && let Some(history) = &mut chat.history
        {
            changed |= !std::mem::replace(&mut history.new_messages, true);
        }
        changed |= chat.state.apply(beat.outcome);
        let status = beat.meta.as_ref().and_then(|meta| chat.set_meta(meta));
        changed |= chat.tick_elapsed(Utc::now());
        // The reply file says what the log may not: show it unless the log says it already.
        if beat.own_done
            && let Some(ReplyText { text, cut }) = beat.reply
            && !chat.state.shows_reply(job_id, &text, cut)
        {
            chat.replies += 1;
            chat.state.apply(ReadOutcome {
                items: vec![ChatItem {
                    job_id: job_id.to_owned(),
                    offset: u64::MAX,
                    event_id: Some(format!("reply-{job_id}-{}", chat.replies)),
                    kind: ChatKind::AgentMessage { text, final_: true },
                }],
                ..ReadOutcome::default()
            });
            if let Some(history) = &mut chat.history {
                history.new_messages = true;
            }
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

    /// Takes a read of where replies go. Returns whether what the composer shows changed.
    fn set_chat_target(&mut self, target: Target) -> bool {
        let Some(chat) = self.chat.as_mut() else {
            return false;
        };
        let before = (chat.composer_reply(), chat.draft.take());
        chat.draft = Some(target.draft_key(&mut self.chair_replies.drafts, &chat.state.room));
        self.chair_replies.note_progress(&chat.state.room, &target);
        chat.target = Some(target);
        let now = chat.composer_reply();
        if before.0.is_some() && now.is_none() {
            // The composer may have had the keyboard.
            chat.focus_pending = true;
        }
        before != (now, chat.draft.clone())
    }

    /// Whether the reply composer has the keyboard.
    pub(super) fn chair_composer_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.chat
            .as_ref()
            .and_then(|chat| chat.editor.as_ref())
            .is_some_and(|editor| editor.read(cx).focus_handle(cx).is_focused(window))
    }

    /// Matches the composer to the job: none for a job that takes no reply.
    fn sync_chair_composer(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        let Some(key) = chat
            .draft
            .clone()
            .filter(|_| composer_reply(chat.target.as_ref()).is_some())
        else {
            chat.editor = None;
            return;
        };
        let editor = chat.editor.get_or_insert_with(|| {
            let editor = cx.new(|cx| {
                let mut editor = Composer::new(self.theme.clone(), self.fonts.clone(), cx);
                editor.set_chair(cx);
                editor.set_attach_enabled(true, cx);
                editor
            });
            cx.subscribe(&editor, |app, editor, event, cx| {
                app.chair_composer_event(&editor, event, cx);
            })
            .detach();
            cx.subscribe_in(&editor, window, |app, editor, event, window, cx| {
                app.chair_attach_event(editor, event, window, cx);
            })
            .detach();
            editor
        });
        let placeholder = if chat.info.chair.is_empty() {
            text::composer_placeholder().to_owned()
        } else {
            text::composer_placeholder_named(&chat.info.chair)
        };
        let drafts = &self.chair_replies.drafts;
        let draft = drafts.draft_text(&key).unwrap_or_default();
        // The label also holds the next message back until this one has its receipt.
        let sending = drafts
            .has_in_flight(&key)
            .then(|| text::sending().to_owned());
        editor.update(cx, |editor, cx| {
            editor.set_theme(self.theme.clone(), self.fonts.clone(), cx);
            editor.set_placeholder(placeholder, cx);
            if editor.text() != draft {
                editor.set_text(draft, window, cx);
            }
            if editor.state().queued_label() != sending.as_deref() {
                editor.set_queued_label(sending, cx);
            }
        });
    }

    fn chair_composer_event(
        &mut self,
        editor: &Entity<Composer>,
        event: &ComposerEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self
            .chat
            .as_ref()
            .filter(|chat| chat.editor.as_ref() == Some(editor))
        else {
            return;
        };
        let (Some(key), Some(target)) = (chat.draft.clone(), chat.target.as_ref()) else {
            return;
        };
        match event {
            ComposerEvent::Changed => {
                let state = editor.read(cx).state().clone();
                let slot = self.chair_replies.drafts.composer_mut(&key);
                if *slot != state {
                    *slot = state;
                    if let Some(chat) = self.chat.as_mut() {
                        chat.attach_error = None;
                    }
                }
            }
            ComposerEvent::Send(text) => {
                let raise = chair_reply::reply(&target.facts).raises_limit.is_some();
                let now = Utc::now().timestamp_micros();
                let sent = self
                    .chair_replies
                    .start(&key, &target.job_id, text, raise, now);
                if let Some((id, out)) = sent {
                    // Before the next frame, so a second Enter finds the composer held.
                    editor.update(cx, |editor, cx| {
                        editor.set_queued_label(Some(text::sending().to_owned()), cx);
                    });
                    self.deliver_chair_turn(key, id, out, cx);
                }
            }
        }
    }

    /// The room's workspace, from which context files are attached.
    fn chair_workspace(&self) -> Option<PathBuf> {
        let room = self.chat.as_ref()?.state.room.as_path();
        match self.shell.details() {
            Some(Details::Ready(details)) if details.room == room => {
                Some(details.workspace.clone())
            }
            _ => None,
        }
    }

    fn chair_attach_event(
        &mut self,
        editor: &Entity<Composer>,
        event: &AttachEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picking) = self
            .chat
            .as_ref()
            .filter(|chat| chat.editor.as_ref() == Some(editor))
            .map(|chat| chat.attach_picking)
        else {
            return;
        };
        let editor = editor.clone();
        let workspace = self.chair_workspace();
        match event {
            AttachEvent::Open => {
                let Some(workspace) = workspace else {
                    return;
                };
                editor.update(cx, |editor, cx| {
                    editor.set_attach_files(Vec::new(), true, cx)
                });
                cx.spawn(async move |this, cx| {
                    let files = cx
                        .background_executor()
                        .spawn(
                            async move { list_workspace_files(&workspace, &[], ATTACH_FILE_CAP) },
                        )
                        .await;
                    let _ = this.update(cx, |_, cx| {
                        editor.update(cx, |editor, cx| editor.set_attach_files(files, false, cx));
                    });
                })
                .detach();
            }
            AttachEvent::SelectFile(relative) => {
                let Some(workspace) = workspace else {
                    let error = Some(AttachPathError::WorkspaceUnavailable);
                    self.insert_chair_files(&editor, &[], error, window, cx);
                    return;
                };
                let relative = PathBuf::from(relative);
                cx.spawn_in(window, async move |this, cx| {
                    let validated = cx
                        .background_executor()
                        .spawn(async move { validate_workspace_file(&workspace, &relative) })
                        .await;
                    let _ = this.update_in(cx, |app, window, cx| match validated {
                        Ok(path) => app.insert_chair_files(&editor, &[path], None, window, cx),
                        Err(error) => app.insert_chair_files(&editor, &[], Some(error), window, cx),
                    });
                })
                .detach();
            }
            AttachEvent::Browse => {
                if picking {
                    return;
                }
                let Some(workspace) = workspace else {
                    let error = Some(AttachPathError::WorkspaceUnavailable);
                    self.insert_chair_files(&editor, &[], error, window, cx);
                    return;
                };
                if let Some(chat) = self.chat.as_mut() {
                    chat.attach_picking = true;
                    chat.attach_error = None;
                }
                let picked = cx.prompt_for_paths(PathPromptOptions {
                    starting_directory: None,
                    files: true,
                    directories: false,
                    multiple: true,
                    prompt: Some(attach_prompt().into()),
                });
                cx.spawn_in(window, async move |this, cx| {
                    let (valid, rejected, failed) = match picked.await {
                        Ok(Ok(Some(paths))) => {
                            let (valid, rejected) = cx
                                .background_executor()
                                .spawn(async move { validate_workspace_files(&workspace, &paths) })
                                .await;
                            (valid, rejected, false)
                        }
                        Ok(Ok(None)) => (Vec::new(), None, false),
                        Ok(Err(_)) | Err(_) => (Vec::new(), None, true),
                    };
                    let _ = this.update_in(cx, |app, window, cx| {
                        app.insert_chair_files(&editor, &valid, rejected, window, cx);
                        if let Some(chat) = app
                            .chat
                            .as_mut()
                            .filter(|chat| chat.editor.as_ref() == Some(&editor))
                        {
                            chat.attach_picking = false;
                            if failed {
                                chat.attach_error = Some(attach_picker_failed());
                            }
                        }
                    });
                })
                .detach();
            }
        }
    }

    /// Adds `valid` files to the reply and says why a file was rejected.
    fn insert_chair_files(
        &mut self,
        editor: &Entity<Composer>,
        valid: &[String],
        rejected: Option<AttachPathError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self
            .chat
            .as_ref()
            .filter(|chat| chat.editor.as_ref() == Some(editor))
            .and_then(|chat| chat.draft.clone())
        else {
            return;
        };
        let inserted = !valid.is_empty()
            && editor.update(cx, |editor, cx| {
                editor.insert_context_files(valid, window, cx)
            });
        if inserted {
            // Saved now, so that the `Changed` that follows does not clear the error.
            *self.chair_replies.drafts.composer_mut(&key) = editor.read(cx).state().clone();
        }
        if let Some(chat) = self.chat.as_mut() {
            chat.attach_error = rejected.map(attach_error);
        }
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    /// Sends the turn whose outcome is unknown again, as the same turn.
    fn retry_chair_turn(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_ref() else {
            return;
        };
        let (Some(key), Some(target)) = (chat.draft.clone(), chat.target.as_ref()) else {
            return;
        };
        let raise = chair_reply::reply(&target.facts).raises_limit.is_some();
        if let Some((id, out)) = self.chair_replies.retry(&key, &target.job_id, raise) {
            self.deliver_chair_turn(key, id, out, cx);
        }
    }

    /// Sends the text of the failed `turn` again, as a new turn.
    fn resend_chair_turn(&mut self, turn: TurnId, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        let (Some(key), Some(target)) = (chat.draft.clone(), chat.target.as_ref()) else {
            return;
        };
        let Some(text) = chat
            .own_thread()
            .and_then(|thread| resendable(thread, &target.facts))
            .filter(|failed| failed.id == turn)
            .map(|failed| failed.text.clone())
        else {
            return;
        };
        if self.chair_replies.drafts.has_in_flight(&key) {
            return;
        }
        let raise = chair_reply::reply(&target.facts).raises_limit.is_some();
        let now = Utc::now().timestamp_micros();
        let job_id = target.job_id.clone();
        if let Some((id, out)) = self.chair_replies.start(&key, &job_id, &text, raise, now) {
            chat.dismissed_turn = Some(turn);
            self.deliver_chair_turn(key, id, out, cx);
        }
    }

    /// Forgets the message whose outcome is unknown; it is not sent again.
    fn dismiss_unconfirmed(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_ref() else {
            return;
        };
        let Some(key) = chat.draft.as_ref() else {
            return;
        };
        let id = self
            .chair_replies
            .unconfirmed(key, &chat.state.job_id)
            .map(|send| send.id);
        if let Some(id) = id {
            self.chair_replies.drafts.dismiss(key, id);
            cx.notify();
        }
    }

    /// The confirmed "Stop job": cancels the chat's own job. While another command runs the
    /// question stays, since only one runs at a time.
    fn stop_chat_job(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        if self.jobs.running.is_some() {
            cx.notify();
            return;
        }
        chat.confirm_stop = false;
        let (room, job_id) = (chat.state.room.clone(), chat.state.job_id.clone());
        if self.shell.selected() == Some(room.as_path()) {
            self.run_job_command(JobCommand::Cancel, &job_id, cx);
        }
    }

    fn cancel_chat_turn(&mut self, turn: TurnId, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_ref() else {
            return;
        };
        let (room, job_id) = (chat.state.room.clone(), chat.state.job_id.clone());
        if self.shell.selected() == Some(room.as_path()) {
            self.cancel_queued_turn(&job_id, turn, cx);
        }
    }

    /// Makes the next beat of the open chat of `job_id` read its record and thread again.
    pub(super) fn check_chat_now(&mut self, job_id: &str) {
        if let Some(chat) = self.chat.as_mut()
            && chat.state.job_id == job_id
        {
            chat.check_now = true;
        }
    }

    /// [`Self::check_chat_now`] for whichever chat is open.
    pub(super) fn check_open_chat_now(&mut self) {
        if let Some(chat) = self.chat.as_mut() {
            chat.check_now = true;
        }
    }

    fn load_earlier_messages(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        if chat.loading {
            return;
        }
        chat.loading = true;
        let (room, job_id) = (chat.state.room.clone(), chat.state.job_id.clone());
        let generation = chat.generation;
        let (logs, agent) = (chat.logs.clone(), chat.info.agent.clone());
        let shown = chat.visible().display_items();
        cx.spawn(async move |this, cx| {
            let read = {
                let own = job_id.clone();
                cx.background_executor()
                    .spawn(async move { read_earlier(&logs, &agent, &own, &shown) })
                    .await
            };
            let _ = this.update(cx, |app, cx| {
                if !app.chat_accepts(&room, &job_id, generation) {
                    return;
                }
                let Some(chat) = app.chat.as_mut() else {
                    return;
                };
                // "Latest messages" was pressed meanwhile.
                if !std::mem::take(&mut chat.loading) {
                    return;
                }
                match read {
                    Ok(page) => chat.take_earlier(page),
                    Err(error) => {
                        app.chat_toast(&error.to_string(), text::could_not_load_earlier, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// What acts on the job over the composer: the stop question, a running or failed command,
    /// the waiting turns, a failed turn and the way back from earlier pages.
    fn chat_actions(&self, chat: &ChatController, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let job_id = chat.state.job_id.as_str();
        let hide = chat.state.hide_content;
        let running = self.jobs.running.as_deref() == Some(job_id);
        // One command runs at a time: until the other job's ends, nothing here can be cancelled.
        let busy = self.jobs.busy_elsewhere(job_id);
        let mut held_back = false;
        let row = |text: String, color| {
            div().flex().items_center().gap(px(s.pad_small)).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_size(px(s.text_small))
                    .text_color(hsla(color))
                    .child(SharedString::from(text)),
            )
        };
        let shown = |text: &str| {
            if hide {
                MASK.to_owned()
            } else {
                text.lines().next().unwrap_or_default().to_owned()
            }
        };
        let mut rows = Vec::new();
        if chat
            .history
            .as_ref()
            .is_some_and(|history| !history.new_messages)
        {
            rows.push(div().flex().justify_center().child(
                button(theme, "chat-latest", text::latest(), false).on_click(
                    cx.listener(|this, _, _, cx| this.chat_event(ChatEvent::ScrollToBottom, cx)),
                ),
            ));
        }
        if running {
            rows.push(row(text::cancelling().to_owned(), c.muted));
        }
        if let Some(error) = self.jobs.command_error(job_id, Instant::now()) {
            let error = if hide { MASK } else { error };
            rows.push(row(error.to_owned(), c.warn));
        }
        if let (Some(thread), Some(target)) = (chat.own_thread(), chat.target.as_ref()) {
            for turn in waiting_turns(thread, target.facts.queued_turns) {
                let id = turn.id;
                held_back |= busy;
                let waiting = row(text::waiting_turn(&shown(&turn.text)), c.muted);
                rows.push(waiting.when(!running && !busy, |el| {
                    el.child(
                        button(
                            theme,
                            ElementId::NamedInteger("chat-cancel-turn".into(), id.0),
                            text::cancel_turn(),
                            false,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.cancel_chat_turn(id, cx))),
                    )
                }));
            }
            if let Some(turn) = resendable(thread, &target.facts)
                .filter(|turn| chat.dismissed_turn != Some(turn.id))
            {
                let id = turn.id;
                rows.push(
                    row(text::not_answered(&shown(&turn.text)), c.warn)
                        .child(
                            button(theme, "chat-resend", text::resend(), false).on_click(
                                cx.listener(move |this, _, _, cx| this.resend_chair_turn(id, cx)),
                            ),
                        )
                        .child(
                            button(theme, "chat-resend-dismiss", text::dismiss(), false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(chat) = this.chat.as_mut() {
                                        chat.dismissed_turn = Some(id);
                                        cx.notify();
                                    }
                                }),
                            ),
                        ),
                );
            }
        }
        if held_back {
            rows.push(row(text::other_command_running().to_owned(), c.muted));
        }
        (!rows.is_empty()).then(|| {
            reading_column(div())
                .id("chat-actions")
                .flex_none()
                .max_h(px(160.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .pt(px(s.pad_small))
                .children(rows)
                .into_any_element()
        })
    }

    fn deliver_chair_turn(
        &mut self,
        key: DraftKey,
        id: SendId,
        out: Outgoing,
        cx: &mut Context<Self>,
    ) {
        let binary = self.roomia.clone();
        cx.spawn(async move |this, cx| {
            let job_id = out.job_id.clone();
            let room = key.room.clone();
            let delivery = cx
                .background_executor()
                .spawn(async move { chair_reply::deliver(binary, &room, &out) })
                .await;
            let _ = this.update(cx, |app, cx| {
                let saved = app.chair_replies.settle(&key, id, &job_id, delivery);
                if let Some(chat) = app.chat.as_mut()
                    && chat.state.key() == (key.room(), job_id.as_str())
                {
                    chat.check_now = true;
                    if saved {
                        chat.restore = None;
                        chat.state.follow();
                        chat.scroll.scroll_to_bottom();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The composer with what the person should know before sending, and what went wrong with
    /// the last message. `None` for a job that takes no reply and has no such message.
    fn chair_composer(&self, chat: &ChatController, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (room, job_id) = chat.state.key();
        let hide = chat.state.hide_content;
        let unconfirmed = chat
            .draft
            .as_ref()
            .and_then(|key| self.chair_replies.unconfirmed(key, job_id))
            .and_then(|send| send.status.error_reason())
            .map(|reason| text::unconfirmed(&masked(reason, hide)));
        let problem = self
            .chair_replies
            .problem(room, job_id)
            .map(|problem| masked(problem, hide));
        let hint = chat.composer_reply().as_ref().and_then(composer_hint);
        let attach_error = chat.editor.as_ref().and(chat.attach_error);
        if chat.editor.is_none() && unconfirmed.is_none() && problem.is_none() {
            return None;
        }
        let line = |text: String, color| {
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(s.text_small))
                .text_color(hsla(color))
                .child(SharedString::from(text))
        };
        Some(
            reading_column(div())
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .pt(px(s.pad_small))
                .pb(px(s.gap))
                .children(problem.map(|text| div().flex().child(line(text, c.warn))))
                .children(unconfirmed.map(|text| {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .child(line(text, c.warn))
                        .child(
                            button(theme, "chair-send-again", text::send_again(), false)
                                .on_click(cx.listener(|this, _, _, cx| this.retry_chair_turn(cx))),
                        )
                        .child(
                            button(theme, "chair-dismiss", text::dismiss(), false).on_click(
                                cx.listener(|this, _, _, cx| this.dismiss_unconfirmed(cx)),
                            ),
                        )
                }))
                .children(hint.map(|text| div().flex().child(line(text, c.muted))))
                .children(
                    attach_error.map(|text| div().flex().child(line(text.to_owned(), c.warn))),
                )
                .children(chat.editor.clone())
                .into_any_element(),
        )
    }

    /// Shows what `say` makes of `error` for a while.
    fn chat_toast(&mut self, error: &str, say: impl Fn(&str) -> String, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        chat.toast_seq += 1;
        let seq = chat.toast_seq;
        chat.toast = Some(Toast {
            seq,
            text: say(error),
            masked: say(MASK),
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST).await;
            let _ = this.update(cx, |app, cx| {
                if let Some(chat) = app.chat.as_mut()
                    && chat.toast.as_ref().is_some_and(|toast| toast.seq == seq)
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
            if let Some(history) = &mut chat.history {
                history.hide_content = hide;
            }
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
                chat.visible_mut().toggle(&id);
                cx.notify();
            }
            ChatEvent::ScrollToBottom => {
                chat.history = None;
                chat.loading = false;
                chat.restore = None;
                chat.state.follow();
                chat.scroll.scroll_to_bottom();
                cx.notify();
            }
            ChatEvent::Scrolled => {
                // Until the kept place is restored, the view's position is not the person's.
                if chat.history.is_some() || chat.restore.is_some() {
                    return;
                }
                let before = (chat.state.follow_tail, chat.state.new_messages);
                report_scroll(&mut chat.state, &chat.scroll);
                if before != (chat.state.follow_tail, chat.state.new_messages) {
                    cx.notify();
                }
            }
            ChatEvent::Back => self.close_chat(cx),
            ChatEvent::LoadEarlier => self.load_earlier_messages(cx),
            ChatEvent::StopJob => {
                chat.confirm_stop = true;
                chat.focus_pending = true;
                cx.notify();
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
            || self.usage.is_some()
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
            if let Some(chat) = self.chat.as_mut()
                && chat.confirm_stop
            {
                chat.confirm_stop = false;
                cx.notify();
            } else {
                self.close_chat(cx);
            }
        }
    }

    /// Moves the keyboard to the chat when it asked for it; the composer keeps it when it has
    /// it. Returns whether a chat is open.
    pub(super) fn focus_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let typing = self.chair_composer_focused(window, cx);
        let Some(chat) = self.chat.as_mut() else {
            return false;
        };
        chat.focus_pending = false;
        if !typing || chat.confirm_stop {
            chat.focus.focus(window, cx);
        }
        true
    }

    fn stop_dialog(&self, chat: &ChatController, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let name = if chat.info.chair.is_empty() {
            &chat.info.agent
        } else {
            &chat.info.chair
        };
        let busy = self.jobs.busy_elsewhere(&chat.state.job_id);
        let card = modal_card(theme, 380.)
            .max_w(gpui::relative(0.95))
            .child(modal_title(theme, text::stop_question(name)))
            .child(text::stop_notice())
            .when(busy, |el| el.child(text::other_command_running()))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap(px(theme.sizes.pad_small))
                    .child(
                        button(theme, "chat-stop-keep", text::keep_running(), false).on_click(
                            cx.listener(|this, _, _, cx| {
                                if let Some(chat) = this.chat.as_mut() {
                                    chat.confirm_stop = false;
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .when(!busy, |el| {
                        el.child(
                            button(theme, "chat-stop-confirm", text::stop_job(), true)
                                .on_click(cx.listener(|this, _, _, cx| this.stop_chat_job(cx))),
                        )
                    }),
            );
        modal_backdrop(theme, "chat-stop-dialog")
            .occlude()
            .child(card)
            .into_any_element()
    }

    /// The open chat, `None` while no chat is open. A docked one is drawn beside the rail of
    /// chairs; any other covers the center area.
    pub(super) fn chat_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.sync_chair_composer(window, cx);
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
            model: None,
            tasks: Default::default(),
            frame: self.motion_frame.clone(),
            emit,
        };
        let header = HeaderInfo {
            chair: &chat.info.chair,
            agent: &chat.info.agent,
            role: &chat.info.role,
            elapsed_secs: chat.elapsed_secs,
            stoppable: chat.status.is_some_and(cancellable)
                && self.jobs.running.as_deref() != Some(chat.state.job_id.as_str()),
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
            .child(chat_header(&ctx, chat.visible(), &header))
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
            .child(chat_body(&ctx, chat.visible(), &chat.scroll))
            .children(self.chat_actions(chat, cx))
            .children(self.chair_composer(chat, cx))
            .children(chat.toast.as_ref().map(|toast| {
                let text = if chat.state.hide_content {
                    &toast.masked
                } else {
                    &toast.text
                };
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
            }))
            .when(chat.confirm_stop && header.stoppable, |el| {
                el.child(self.stop_dialog(chat, cx))
            });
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

    pub fn composer_placeholder() -> &'static str {
        t("chat.composer_placeholder", "Message the agent…")
    }

    pub fn composer_placeholder_named(name: &str) -> String {
        t("chat.composer_placeholder_named", "Message {name}…").replace("{name}", name)
    }

    pub fn sending() -> &'static str {
        t("chat.sending", "Sending…")
    }

    pub fn waits_for_agent() -> &'static str {
        t(
            "chat.waits_for_agent",
            "The agent is working. Your message waits until it finishes.",
        )
    }

    pub fn waits_behind(waiting: usize) -> String {
        let text = if waiting == 1 {
            t(
                "chat.waits_behind_one",
                "{count} message is waiting. Yours goes after it.",
            )
        } else {
            t(
                "chat.waits_behind_many",
                "{count} messages are waiting. Yours goes after them.",
            )
        };
        text.replace("{count}", &waiting.to_string())
    }

    pub fn raises_limit(limit: u32) -> String {
        t(
            "chat.raises_limit",
            "This conversation reached its limit of {limit} round trips. Sending a message raises the limit.",
        )
        .replace("{limit}", &limit.to_string())
    }

    pub fn unconfirmed(reason: &str) -> String {
        t(
            "chat.unconfirmed",
            "It is not known whether your last message was saved: {reason}",
        )
        .replace("{reason}", reason)
    }

    pub fn send_again() -> &'static str {
        t("chat.send_again", "Send again")
    }

    pub fn could_not_load_earlier(error: &str) -> String {
        t(
            "chat.could_not_load_earlier",
            "Could not load earlier messages: {error}",
        )
        .replace("{error}", error)
    }

    pub fn latest() -> &'static str {
        t("chat.latest", "Latest messages")
    }

    pub fn stop_question(name: &str) -> String {
        t("chat.stop_chair", "Stop {name}?").replace("{name}", name)
    }

    pub fn stop_notice() -> &'static str {
        t(
            "chat.stop_notice",
            "The transcript will remain available in read-only mode. Messages still waiting are cancelled too.",
        )
    }

    pub fn stop_job() -> &'static str {
        t("chat.stop_job", "Stop job")
    }

    pub fn keep_running() -> &'static str {
        t("chat.keep_running", "Keep running")
    }

    pub fn cancelling() -> &'static str {
        t("chat.cancelling", "Cancelling…")
    }

    pub fn other_command_running() -> &'static str {
        t(
            "chat.other_command_running",
            "A command on another job is still running. You can cancel here when it ends.",
        )
    }

    pub fn waiting_turn(message: &str) -> String {
        t("chat.waiting_turn", "Waiting: {message}").replace("{message}", message)
    }

    pub fn cancel_turn() -> &'static str {
        t("chat.cancel_turn", "Cancel message")
    }

    pub fn not_answered(message: &str) -> String {
        t("chat.not_answered", "Not answered: {message}").replace("{message}", message)
    }

    pub fn resend() -> &'static str {
        t("chat.resend", "Resend")
    }

    pub fn dismiss() -> &'static str {
        t("chat.dismiss", "Dismiss")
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
            .map(|log| Follow::new("codex", log))
            .collect();
        let read = beat(&Mutex::new(follows), &room, "j0001", true, false, None);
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

    /// Writes job `j0002` of [`session_room`] with `extra` fields.
    fn write_job(room: &Path, status: &str, extra: &str) {
        std::fs::write(
            room.join("jobs/j0002.json"),
            format!(
                r#"{{"id":"j0002","status":"{status}","agent":"codex","account":"work",
                   "task":"Task j0002","started":"2026-12-01T10:02:00Z",
                   "finished":"2026-12-01T10:02:30Z","pid":0,"session":"s1"{extra}}}"#
            ),
        )
        .unwrap();
    }

    const CONVERSATION: &str =
        r#","chair":1,"conversation":{"round_trips":1,"limit":4,"on_limit":"cancel"}"#;

    #[test]
    fn only_a_job_that_takes_a_turn_gets_a_composer() {
        let dir = tempfile::tempdir().unwrap();
        let room = session_room(dir.path());
        let shown = |status: &str, extra: &str| {
            write_job(&room, status, extra);
            composer_reply(load(&room, "j0002", 1024).target.as_ref())
        };
        let open = shown("done", CONVERSATION).unwrap();
        assert_eq!(composer_hint(&open), None);
        // One call, no conversation: nothing is offered, whatever the job's end.
        assert_eq!(shown("done", r#","chair":1"#), None);
        assert_eq!(shown("failed", r#","chair":1"#), None);
        // Neither a job that writes, nor a freed chair, nor a conversation that is over.
        let writes = format!(r#"{CONVERSATION},"access":{{"edit":["src"]}}"#);
        assert_eq!(shown("done", &writes), None);
        let freed = format!(r#"{CONVERSATION},"chair_freed":"2026-12-01T10:03:00Z""#);
        assert_eq!(shown("done", &freed), None);
        let full = CONVERSATION.replace(r#""round_trips":1"#, r#""round_trips":4"#);
        assert_eq!(shown("done", &full), None);
        let asks = full.replace("cancel", "ask");
        let hint = composer_hint(&shown("done", &asks).unwrap()).unwrap();
        assert!(hint.contains("limit of 4"), "{hint}");
        // The first job of the session holds no conversation of its own.
        assert_eq!(
            composer_reply(load(&room, "j0001", 1024).target.as_ref()),
            None
        );
    }

    #[test]
    fn an_open_conversation_is_followed_into_its_next_turn() {
        use roomia_core::thread::{Author, DeliveryState, NewTurn, OperationId};

        let dir = tempfile::tempdir().unwrap();
        let room = session_room(dir.path());
        write_job(&room, "done", CONVERSATION);
        let loaded = load(&room, "j0002", 1024);
        assert!(in_conversation(loaded.target.as_ref().unwrap()));
        let follows = Mutex::new(
            loaded
                .logs
                .into_iter()
                .map(|log| Follow::new("codex", log))
                .collect(),
        );
        let first = beat(&follows, &room, "j0002", true, true, None);
        assert!(first.own_done && !first.done);
        assert!(first.thread.is_none());

        let turn = NewTurn {
            operation: OperationId::new("op").unwrap(),
            author: Author::Person,
            text: "and now?".into(),
            state: DeliveryState::Queued,
            strict: false,
            job: Some("j0002".into()),
        };
        Thread::append(&room, &ThreadId::new("j0002").unwrap(), turn, Utc::now()).unwrap();
        let log = room.join("jobs/j0002.log");
        let mut text = std::fs::read_to_string(&log).unwrap();
        text.push_str(
            "\n{\"type\":\"item.completed\",\"item\":{\"id\":\"item_9\",\"type\":\"agent_message\",\"text\":\"next\"}}\n",
        );
        std::fs::write(&log, text).unwrap();
        // Between two reads of the record an idle conversation costs nothing.
        assert!(
            beat(&follows, &room, "j0002", false, true, None)
                .outcome
                .items
                .is_empty()
        );
        let next = beat(&follows, &room, "j0002", true, true, None);
        assert_eq!(next.outcome.items.len(), 1);
        assert_eq!(next.target.unwrap().facts.queued_turns, 1);

        let mut state = ChatState::new(&room, "j0002", "chairs");
        state.set_session(loaded.session);
        let thread = next.thread.unwrap();
        assert!(state.set_thread(thread.clone()));
        assert!(!state.set_thread(thread));
        assert!(state.display_items().iter().any(
            |item| matches!(&item.kind, ChatKind::LeaderMessage { text } if text == "and now?")
        ));

        // The conversation ended: the log is let go.
        write_job(&room, "done", r#","chair":1"#);
        assert!(beat(&follows, &room, "j0002", true, true, None).done);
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
    fn cancelling_the_exact_queued_turn_keeps_the_others_and_the_replies() {
        use roomia_core::{
            jobs::Jobs,
            thread::{NewTurn, OperationId},
        };

        let dir = tempfile::tempdir().unwrap();
        let path = session_room(dir.path());
        write_job(&path, "done", CONVERSATION);
        let id = ThreadId::new("j0002").unwrap();
        for (operation, author, state) in [
            ("reply", Author::Agent, DeliveryState::Completed),
            ("first", Author::Person, DeliveryState::Queued),
            ("second", Author::Person, DeliveryState::Queued),
            ("third", Author::Person, DeliveryState::Queued),
        ] {
            let turn = NewTurn {
                operation: OperationId::new(operation).unwrap(),
                author,
                text: operation.into(),
                state,
                strict: false,
                job: Some("j0002".into()),
            };
            Thread::append(&path, &id, turn, Utc::now()).unwrap();
        }
        let load_thread = || Thread::load(&path, &id).unwrap().unwrap();
        let texts = |thread: &Thread, waiting| -> Vec<String> {
            waiting_turns(thread, waiting)
                .iter()
                .map(|turn| turn.text.clone())
                .collect()
        };
        let before = load_thread();
        assert_eq!(texts(&before, 3), ["first", "second", "third"]);
        // The oldest is already claimed by the runner: it is not offered.
        assert_eq!(texts(&before, 2), ["second", "third"]);

        let second = waiting_turns(&before, 3)[1].id;
        let command =
            super::super::jobs::cancel_turn_command(Path::new("roomia"), &path, "j0002", second);
        let args: Vec<_> = command.get_args().skip(2).collect();
        assert_eq!(args, ["jobs", "cancel", "j0002", &second.0.to_string()]);

        let room = crate::state::read::open_room(&path, &RoomPaths::read()).unwrap();
        Jobs::new(&room).cancel_turn("j0002", second).unwrap();
        let after = load_thread();
        assert_eq!(texts(&after, 2), ["first", "third"]);
        assert_eq!(after.turns[0].state, DeliveryState::Completed);
        assert_eq!(after.turns[0].text, "reply");
        assert_eq!(after.turns[2].state, DeliveryState::Cancelled);
    }

    /// The texts of the agent's messages, in order.
    fn answers(items: &[ChatItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|item| match &item.kind {
                ChatKind::AgentMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn turns_that_repeat_event_ids_in_one_log_keep_their_messages() {
        let dir = tempfile::tempdir().unwrap();
        let room = session_room(dir.path());
        let turn = |text: &str| {
            format!(
                "{{\"type\":\"thread.started\",\"thread_id\":\"s1\"}}\n\
                 {{\"type\":\"item.completed\",\"item\":{{\"id\":\"item_0\",\"type\":\"agent_message\",\"text\":\"{text}\"}}}}\n\
                 {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1}}}}\n"
            )
        };
        let path = room.join("jobs/j0002.log");
        let (first, second) = (turn("first"), turn("second"));
        std::fs::write(&path, format!("{first}{second}")).unwrap();
        // Read as the chat's own job and as another job of the session, whose ids are scoped.
        for own in ["j0002", "j0001"] {
            let loaded = load(&room, own, 1024);
            let follows = loaded
                .logs
                .into_iter()
                .filter(|log| log.job_id == "j0002")
                .map(|log| Follow::new("codex", log))
                .collect();
            let read = beat(&Mutex::new(follows), &room, own, true, false, None);
            let mut live = ChatState::new(&room, own, "chairs");
            live.apply(read.outcome);
            let all = live.display_items();
            assert_eq!(answers(&all), ["first", "second"], "{own}");

            // With only the second turn shown, the first comes from an earlier page.
            let mut newest = all.clone();
            newest.retain(|item| item.offset >= first.len() as u64);
            assert_eq!(answers(&newest), ["second"], "{own}");
            let logs = [("j0002".to_owned(), path.clone())];
            let page = read_earlier(&logs, "codex", own, &newest).unwrap().unwrap();
            assert_eq!(answers(&page.items), ["first"], "{own}");
            let mut state = ChatState::new(&room, own, "chairs");
            state.apply(ReadOutcome {
                items: newest,
                ..ReadOutcome::default()
            });
            let state = state.prepend(Earlier {
                items: page.items,
                before: 0,
            });
            // Both ways of reading give the same ids.
            assert_eq!(state.display_items(), all, "{own}");
        }
    }

    #[test]
    fn a_finished_log_is_read_past_a_record_longer_than_one_read() {
        let dir = tempfile::tempdir().unwrap();
        let room = session_room(dir.path());
        write_job(&room, "done", CONVERSATION);
        let follows = load(&room, "j0002", 1024)
            .logs
            .into_iter()
            .filter(|log| log.job_id == "j0002")
            .map(|log| Follow::new("codex", log))
            .collect();
        let follows = Mutex::new(follows);
        beat(&follows, &room, "j0002", true, true, None);

        let log = room.join("jobs/j0002.log");
        let long = "x".repeat(400 * 1024);
        let mut text = std::fs::read_to_string(&log).unwrap();
        for (id, answer) in [("item_1", long.as_str()), ("item_2", "the end")] {
            text.push_str(&format!(
                "\n{{\"type\":\"item.completed\",\"item\":{{\"id\":\"{id}\",\"type\":\"agent_message\",\"text\":\"{answer}\"}}}}"
            ));
        }
        std::fs::write(&log, text).unwrap();
        let read = beat(&follows, &room, "j0002", true, true, None);
        assert_eq!(answers(&read.outcome.items), [long.as_str(), "the end"]);
    }

    #[test]
    fn the_reply_file_is_read_when_each_turn_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let room = session_room(dir.path());
        write_job(&room, "done", CONVERSATION);
        let follows = load(&room, "j0002", 1024)
            .logs
            .into_iter()
            .map(|log| Follow::new("codex", log))
            .collect();
        let follows = Mutex::new(follows);
        // Written after the chat opened.
        let reply = room.join("jobs/j0002.md");
        std::fs::write(&reply, "first reply\n").unwrap();
        let read = || {
            let beat = beat(&follows, &room, "j0002", true, true, None);
            beat.reply.map(|reply| (reply.text, reply.cut))
        };
        assert_eq!(read(), Some(("first reply".to_owned(), false)));
        assert_eq!(read(), None);

        // The next turn came and went between two reads of the record.
        std::fs::write(&reply, "second ".repeat(200)).unwrap();
        let log = room.join("jobs/j0002.log");
        let mut text = std::fs::read_to_string(&log).unwrap();
        text.push_str("\n{\"type\":\"thread.started\",\"thread_id\":\"s1\"}\n");
        std::fs::write(&log, text).unwrap();
        let (second, cut) = read().unwrap();
        assert!(second.starts_with("second second") && cut);
        assert_eq!(read(), None);
    }

    #[test]
    fn earlier_records_are_read_only_from_before_what_is_shown() {
        use roomia_core::chat::{ChatParseState, parse_line};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.log");
        let line = |id: &str| {
            format!(
                r#"{{"type":"item.completed","item":{{"id":"{id}","type":"agent_message","text":"{id}"}}}}"#
            )
        };
        let (old, new) = (line("item_0"), line("item_1"));
        std::fs::write(&path, format!("{old}\n{new}\n")).unwrap();
        let logs = [("j".to_owned(), path)];
        let mut parse = ChatParseState::new("j");
        let shown = parse_line("codex", &mut parse, &new, old.len() as u64 + 1);

        let page = read_earlier(&logs, "codex", "j", &shown).unwrap().unwrap();
        assert!(!page.more);
        assert!(page.items.iter().all(|item| item.offset == 0));
        assert!(!page.items.is_empty());
        assert!(
            read_earlier(&logs, "codex", "j", &page.items)
                .unwrap()
                .is_none()
        );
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
