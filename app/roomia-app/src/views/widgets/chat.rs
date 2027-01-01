//! Drawing of the chair chat: message rows, activity folds, command and file rows, thinking
//! particles, scroll container and header. Stateless over `ChatState` and theme, except for the text
//! selection of each message; clicks emit [`ChatEvent`]s via [`ChatCtx`].

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, Utc};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Entity, FollowMode, Font, FontWeight,
    InteractiveElement, IntoElement, LineCap, LineJoin, ListAlignment, ListOffset, ListState,
    MouseButton, ParentElement, PathBuilder, PathStyle, Pixels, RenderOnce, ScrollHandle,
    SharedString, StatefulInteractiveElement, StrokeOptions, Styled, Window, canvas, deferred, div,
    fill, list, point, prelude::FluentBuilder, px, size,
};

use super::{
    Effect, Fonts, Icon, agent_icon,
    chat_activity::{ActivityEmit, ActivityEvent, ActivityExpansion, activity_fold},
    chat_links::{LinkContext, LinkTarget, resolve_message},
    chat_prose::Prose,
    hsla, icon,
};
use crate::views::logo;
use crate::{
    state::{
        chat::{ChatAuthor, ChatRow, ChatState, ChatTimeline, MASK, RowEntry, entry_key, row_id},
        chat_activity::{ActivityStatus, fold_turn},
        icon_style,
    },
    theme::{Color, Theme},
    views::{MotionFrame, motion},
};
use roomia_core::{
    chat::{ChatItem, ChatKind, CommandStatus, FileOp},
    view::PromptPartView,
};

mod words {
    use roomia_i18n::t;

    pub fn leader() -> &'static str {
        t("widget_chat.leader", "Leader")
    }
    pub fn you() -> &'static str {
        t("widget_chat.you", "You")
    }
    pub fn added_context() -> &'static str {
        t("widget_chat.added_context", "Added context")
    }
    pub fn working() -> &'static str {
        t("widget_chat.working", "Working")
    }
    pub fn waiting_for_chairs() -> &'static str {
        t("widget_chat.waiting_for_chairs", "Waiting for chairs")
    }
    pub fn reading_message() -> &'static str {
        t("widget_chat.reading_message", "Reading your message")
    }
    pub fn unexpected() -> &'static str {
        t("widget_chat.unexpected", "• unexpected")
    }
    pub fn exit_code(code: &str) -> String {
        t("widget_chat.exit_code", "exit {code}").replace("{code}", code)
    }
    pub fn load_earlier() -> &'static str {
        t("widget_chat.load_earlier", "Load earlier")
    }
    pub fn new_messages() -> &'static str {
        t("widget_chat.new_messages", "New messages")
    }
    pub fn hide_content() -> &'static str {
        t("widget_chat.hide_content", "Hide content")
    }
    pub fn stop_job() -> &'static str {
        t("widget_chat.stop_job", "Stop job")
    }
    pub fn chair_options() -> &'static str {
        t("widget_chat.chair_options", "Chair options")
    }
    pub fn job_details() -> &'static str {
        t("widget_chat.job_details", "Job details")
    }
    pub fn copy_prompt() -> &'static str {
        t("widget_chat.copy_prompt", "Copy prompt")
    }
    pub fn status_requested() -> &'static str {
        t("widget_chat.status.requested", "requested")
    }
    pub fn status_running() -> &'static str {
        t("widget_chat.status.running", "running")
    }
    pub fn status_completed() -> &'static str {
        t("widget_chat.status.completed", "completed")
    }
    pub fn status_failed() -> &'static str {
        t("widget_chat.status.failed", "failed")
    }
    pub fn status_denied() -> &'static str {
        t("widget_chat.status.denied", "denied")
    }
    pub fn status_unknown() -> &'static str {
        t("widget_chat.status.unknown", "unknown")
    }
}

/// Compact width threshold for chat controls.
pub const COMPACT_BELOW: f32 = 480.0;
/// Space between one message and what is above it in the leader's chat, in pixels.
const LEADER_GAP: f32 = 20.3;
/// The same in a chair's chat.
const CHAIR_GAP: f32 = 14.0;
/// Number of thinking particles.
pub const DOTS: usize = 3;
/// Time between repaints while the particles move.
const PARTICLE_FRAME: Duration = Duration::from_millis(33);
/// Pixels from the end within which the view counts as at the bottom.
pub const BOTTOM_SLACK: f32 = 2.0;
/// Extra vertical overdraw rendered above and below the chat viewport so scrolling stays smooth
/// and nearby messages keep their selection state mounted.
const VIEWPORT_OVERDRAW_PX: f32 = 320.0;
/// Initial height hint for unmeasured rows so restoring a saved pixel offset works before layout.
const ESTIMATED_ROW_HEIGHT_PX: f32 = 48.0;
/// Stable identity for the synthetic "Load earlier" header row inside the virtualized list.
const LOAD_EARLIER_ID: &str = "__load_earlier__";
/// How long after a chat first has rows the rows appended to it still count as its preload: the
/// session's tasks can be shown a moment before the first read of the logs.
const PRELOAD_SETTLE: Duration = Duration::from_millis(1000);

/// What a click in the chat asks for. The owner of the view handles it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    /// Expand or collapse the row with this id (`ChatState::toggle`).
    ToggleRow(String),
    /// Jump to the end and follow again (`ChatState::follow`).
    ScrollToBottom,
    /// Read the log content before the first item.
    LoadEarlier,
    Back,
    StopJob,
    ToggleHideContent,
    /// The user scrolled the list; call [`report_scroll`].
    Scrolled,
    /// A tag under a message: show the task or file it names.
    Open(LinkTarget),
}

pub type Emit = Rc<dyn Fn(ChatEvent, &mut Window, &mut App)>;

/// What a row of the leader's task list says about one job.
pub struct TaskRow {
    /// The chair, or the account when the job has none.
    pub name: String,
    pub account: String,
    pub program: String,
    pub title: String,
    pub status: &'static str,
    pub color: Color,
    pub working: bool,
}

/// What the helpers need besides the state.
#[derive(Clone)]
pub struct ChatCtx<'a> {
    pub theme: &'a Theme,
    pub fonts: &'a Fonts,
    /// Width of the chat area in pixels.
    pub usable_width: f32,
    /// Name of the agent shown on its messages.
    pub agent_name: &'a str,
    /// Name shown on the person's own prompts; "Leader" when `None`.
    pub prompt_name: Option<&'a str>,
    /// The leader's model, shown beside its name; the account when `None`.
    pub model: Option<&'a str>,
    /// The room's jobs by id, for the task list of the leader's chat.
    pub tasks: Rc<HashMap<String, TaskRow>>,
    pub frame: Rc<MotionFrame>,
    pub emit: Emit,
}

impl ChatCtx<'_> {
    /// Only the leader's chat names the person.
    fn leader_chat(&self) -> bool {
        self.prompt_name.is_some()
    }

    fn message_gap(&self) -> f32 {
        if self.leader_chat() {
            LEADER_GAP
        } else {
            CHAIR_GAP
        }
    }

    pub(in crate::views) fn click(
        &self,
        event: ChatEvent,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let emit = self.emit.clone();
        move |_, window, cx| emit(event.clone(), window, cx)
    }
}

// ---- logic ----

pub fn is_compact(usable_width: f32) -> bool {
    usable_width < COMPACT_BELOW
}

/// Width of a bubble: the theme's width, or the whole width when compact.
pub fn bubble_width(theme: &Theme, usable_width: f32) -> f32 {
    if is_compact(usable_width) {
        usable_width
    } else {
        theme.chat.bubble_width(usable_width)
    }
}

pub fn status_glyph(status: CommandStatus) -> &'static str {
    match status {
        CommandStatus::Requested => "○",
        CommandStatus::Running => "▶",
        CommandStatus::Completed => "✓",
        CommandStatus::Failed => "✗",
        CommandStatus::Denied => "⊘",
        CommandStatus::Unknown => "?",
    }
}

pub fn status_label(status: CommandStatus) -> &'static str {
    match status {
        CommandStatus::Requested => words::status_requested(),
        CommandStatus::Running => words::status_running(),
        CommandStatus::Completed => words::status_completed(),
        CommandStatus::Failed => words::status_failed(),
        CommandStatus::Denied => words::status_denied(),
        CommandStatus::Unknown => words::status_unknown(),
    }
}

pub fn op_glyph(op: FileOp) -> &'static str {
    match op {
        FileOp::Add => "+",
        FileOp::Modify => "~",
        FileOp::Delete => "−",
    }
}

/// `+n -m` for the counts that are known.
pub fn diff_stat(additions: Option<u64>, deletions: Option<u64>) -> String {
    let mut parts = Vec::new();
    if let Some(n) = additions {
        parts.push(format!("+{n}"));
    }
    if let Some(m) = deletions {
        parts.push(format!("-{m}"));
    }
    parts.join(" ")
}

/// The lift and scale of a particle at `phase` (0 to 1) of its bounce: the mockup's `beats`
/// keyframes, eased between each pair.
pub fn beat(phase: f32) -> (f32, f32) {
    let (from, to, start, end) = match phase {
        p if p < 0.3 => (0.0, 0.3, 0.0, 1.0),
        p if p < 0.65 => (0.3, 0.65, 1.0, 0.0),
        _ => return (0.0, 1.0),
    };
    let eased = motion::bezier(motion::EASE_IN_OUT, (phase - from) / (to - from));
    let amount = start + (end - start) * eased;
    (-4.0 * amount, 1.0 + 0.35 * amount)
}

/// Whether the view shows the end of the content: `offset_y` is the scroll offset (zero or
/// negative) and `max_y` the most it can scroll.
pub fn at_bottom(offset_y: f32, max_y: f32) -> bool {
    max_y <= 0.0 || -offset_y >= max_y - BOTTOM_SLACK
}

#[derive(Debug, Clone, Copy)]
struct ScrollReport {
    offset_y: f32,
    at_bottom: bool,
}

thread_local! {
    static LIVE_SCROLL: RefCell<HashMap<(PathBuf, String), ScrollReport>> =
        RefCell::new(HashMap::new());
}

fn record_scroll_report(room: PathBuf, job_id: String, offset_y: f32, at_bottom: bool) {
    LIVE_SCROLL.with(|map| {
        map.borrow_mut().insert(
            (room, job_id),
            ScrollReport {
                offset_y,
                at_bottom,
            },
        );
    });
}

fn take_scroll_report(room: &Path, job_id: &str) -> Option<ScrollReport> {
    LIVE_SCROLL.with(|map| {
        map.borrow_mut()
            .remove(&(room.to_path_buf(), job_id.to_owned()))
    })
}

/// Feeds the scroll container's position into the state; call on [`ChatEvent::Scrolled`].
pub fn report_scroll(state: &mut ChatState, handle: &ScrollHandle) {
    if let Some(report) = take_scroll_report(&state.room, &state.job_id) {
        state.set_scroll(report.offset_y, report.at_bottom);
        return;
    }
    let offset = f32::from(handle.offset().y);
    let max = f32::from(handle.max_offset().y);
    state.set_scroll(-offset, at_bottom(offset, max));
}

/// `1:05`, `1:02:03`.
pub fn format_elapsed(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Stable `Prose` state key for a message row. Depends on stable message identity rather than list
/// index so text selection survives earlier loads, new arrivals and front eviction.
fn prose_key(room: &Path, job_id: &str, row_id: &str, theme: &Theme) -> String {
    format!(
        "chat-prose-{}-{}-{row_id}-{:?}-{}",
        room.display(),
        job_id,
        theme.colors.text,
        theme.sizes.text,
    )
}

// ---- viewport reconciliation ----

/// One incremental update to apply to the virtualized list without rebuilding unchanged rows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ViewportOp {
    Splice {
        old_range: Range<usize>,
        new_count: usize,
    },
    Remeasure(Range<usize>),
}

/// Operations and optional reading-position anchor produced when the timeline changes.
#[derive(Debug, Clone, PartialEq)]
struct ReconcilePlan {
    ops: Vec<ViewportOp>,
    anchor: Option<(usize, f32)>,
}

/// Borrowed view over a timeline's rows with an optional leading "Load earlier" button row.
#[derive(Clone, Copy)]
struct ViewportEntries<'a> {
    earlier_history: bool,
    timeline: &'a ChatTimeline,
}

impl<'a> ViewportEntries<'a> {
    fn len(self) -> usize {
        usize::from(self.earlier_history) + self.timeline.entries().len()
    }

    fn is_empty(self) -> bool {
        self.len() == 0
    }

    fn row_id_at(self, ix: usize) -> Option<&'a str> {
        if self.earlier_history {
            if ix == 0 {
                return Some(LOAD_EARLIER_ID);
            }
            self.timeline
                .entries()
                .get(ix - 1)
                .map(|entry| entry.row_id.as_str())
        } else {
            self.timeline
                .entries()
                .get(ix)
                .map(|entry| entry.row_id.as_str())
        }
    }

    fn anchor_id_at(self, ix: usize) -> Option<&'a str> {
        if self.earlier_history {
            if ix == 0 {
                return Some(LOAD_EARLIER_ID);
            }
            self.timeline
                .entries()
                .get(ix - 1)
                .map(|entry| entry.anchor_id.as_str())
        } else {
            self.timeline
                .entries()
                .get(ix)
                .map(|entry| entry.anchor_id.as_str())
        }
    }

    fn fingerprint_at(self, ix: usize) -> Option<u64> {
        if self.earlier_history {
            if ix == 0 {
                return Some(0);
            }
            self.timeline
                .entries()
                .get(ix - 1)
                .map(|entry| entry.fingerprint)
        } else {
            self.timeline
                .entries()
                .get(ix)
                .map(|entry| entry.fingerprint)
        }
    }

    /// O(1) lookup by exact `row_id`.
    fn index_of_row_id(self, id: &str) -> Option<usize> {
        if id == LOAD_EARLIER_ID {
            return self.earlier_history.then_some(0);
        }
        let row_ix = self.timeline.row_index_for_id(id)?;
        let entry: &RowEntry = self.timeline.entries().get(row_ix)?;
        (entry.row_id == id).then_some(row_ix + usize::from(self.earlier_history))
    }

    /// O(1) lookup by stable anchor identity (matches both lone items and folded summary members).
    fn index_of_anchor_id(self, id: &str) -> Option<usize> {
        if id == LOAD_EARLIER_ID {
            return self.earlier_history.then_some(0);
        }
        let row_ix = self.timeline.row_index_for_id(id)?;
        Some(row_ix + usize::from(self.earlier_history))
    }
}

/// Computes minimal list splices, per-row remeasurements, and a preserved reading-position anchor
/// between `old` and `new` using O(1) identity lookups.
fn reconcile_viewport(
    old: ViewportEntries<'_>,
    new: ViewportEntries<'_>,
    old_top: Option<(usize, f32)>,
    follow_tail: bool,
) -> ReconcilePlan {
    if old.is_empty() && new.is_empty() {
        return ReconcilePlan {
            ops: Vec::new(),
            anchor: None,
        };
    }
    if old.is_empty() {
        return ReconcilePlan {
            ops: vec![ViewportOp::Splice {
                old_range: 0..0,
                new_count: new.len(),
            }],
            anchor: None,
        };
    }
    if new.is_empty() {
        return ReconcilePlan {
            ops: vec![ViewportOp::Splice {
                old_range: 0..old.len(),
                new_count: 0,
            }],
            anchor: None,
        };
    }

    // Sample candidate pivots in `old` and expand each O(1) identity match to find the longest
    // contiguous preserved run of rows.
    let mut probes = Vec::with_capacity(10);
    probes.push(0);
    if old.len() > 1 {
        probes.push(1);
    }
    if let Some((top_ix, _)) = old_top
        && top_ix < old.len()
    {
        probes.push(top_ix);
        if top_ix + 1 < old.len() {
            probes.push(top_ix + 1);
        }
    }
    probes.push(old.len() / 2);
    if old.len() > 4 {
        probes.push(old.len() / 4);
        probes.push((old.len() * 3) / 4);
    }
    if old.len() > 2 {
        probes.push(old.len() - 2);
    }
    probes.push(old.len() - 1);

    let mut tested_deltas: Vec<isize> = Vec::new();
    let mut best: Option<(usize, usize, usize, usize)> = None; // (old_start, old_end, new_start, new_end)
    let anchor_ix = old_top.map(|(ix, _)| ix);

    for old_ix in probes {
        let Some(id) = old.row_id_at(old_ix) else {
            continue;
        };
        let Some(new_ix) = new.index_of_row_id(id) else {
            continue;
        };
        let delta = new_ix as isize - old_ix as isize;
        if tested_deltas.contains(&delta) {
            continue;
        }
        tested_deltas.push(delta);

        let mut old_start = old_ix;
        let mut new_start = new_ix;
        while old_start > 0
            && new_start > 0
            && old.row_id_at(old_start - 1) == new.row_id_at(new_start - 1)
        {
            old_start -= 1;
            new_start -= 1;
        }
        let mut old_end = old_ix + 1;
        let mut new_end = new_ix + 1;
        while old_end < old.len()
            && new_end < new.len()
            && old.row_id_at(old_end) == new.row_id_at(new_end)
        {
            old_end += 1;
            new_end += 1;
        }

        let len = old_end - old_start;
        let covers_anchor = anchor_ix.is_some_and(|ix| ix >= old_start && ix < old_end);
        let better = match best {
            None => true,
            Some((bo_start, bo_end, _, _)) => {
                let best_len = bo_end - bo_start;
                let best_covers = anchor_ix.is_some_and(|ix| ix >= bo_start && ix < bo_end);
                (len, covers_anchor) > (best_len, best_covers)
            }
        };
        if better {
            best = Some((old_start, old_end, new_start, new_end));
            if len == old.len() && len == new.len() {
                break;
            }
        }
    }

    let mut ops = Vec::new();
    let (old_start, old_end, new_start, _new_end) = match best {
        Some(run) => {
            let (old_start, old_end, new_start, new_end) = run;
            // Splice suffix first, then prefix, so `old` indices remain valid for both splices.
            let old_tail = old_end..old.len();
            let new_tail = new.len() - new_end;
            if !old_tail.is_empty() || new_tail > 0 {
                ops.push(ViewportOp::Splice {
                    old_range: old_tail,
                    new_count: new_tail,
                });
            }
            let old_head = 0..old_start;
            let new_head = new_start;
            if !old_head.is_empty() || new_head > 0 {
                ops.push(ViewportOp::Splice {
                    old_range: old_head,
                    new_count: new_head,
                });
            }
            // Remeasure only rows in the preserved run whose content or expansion changed.
            let mut dirty_start: Option<usize> = None;
            for k in 0..(old_end - old_start) {
                let changed =
                    old.fingerprint_at(old_start + k) != new.fingerprint_at(new_start + k);
                let new_pos = new_start + k;
                match (dirty_start, changed) {
                    (None, true) => dirty_start = Some(new_pos),
                    (Some(start), false) => {
                        ops.push(ViewportOp::Remeasure(start..new_pos));
                        dirty_start = None;
                    }
                    _ => {}
                }
            }
            if let Some(start) = dirty_start {
                ops.push(ViewportOp::Remeasure(start..new_end));
            }
            run
        }
        None => {
            ops.push(ViewportOp::Splice {
                old_range: 0..old.len(),
                new_count: new.len(),
            });
            (0, 0, 0, 0)
        }
    };

    let anchor = if follow_tail {
        None
    } else if let Some((mut target_old_ix, mut target_offset)) = old_top
        && target_old_ix < old.len()
    {
        // When anchored on the leading "Load earlier" button and earlier rows were prepended
        // beneath it, keep reading position on the first real message that followed it.
        if old.row_id_at(target_old_ix) == Some(LOAD_EARLIER_ID)
            && old.len() > 1
            && new_start > old_start
        {
            target_old_ix = 1;
            target_offset = 0.0;
        }
        if target_old_ix >= old_start && target_old_ix < old_end {
            let new_ix = new_start + (target_old_ix - old_start);
            (new_ix != target_old_ix || old_top.is_some_and(|(ix, _)| ix != target_old_ix))
                .then_some((new_ix, target_offset))
        } else if let Some(anchor_id) = old.anchor_id_at(target_old_ix)
            && let Some(new_ix) = new.index_of_anchor_id(anchor_id)
        {
            let same_row = new.row_id_at(new_ix) == old.row_id_at(target_old_ix);
            Some((new_ix, if same_row { target_offset } else { 0.0 }))
        } else {
            // The anchored row was evicted; land on the nearest surviving row.
            let forward = ((target_old_ix + 1)..old.len()).find_map(|ix| {
                let id = old.anchor_id_at(ix)?;
                new.index_of_anchor_id(id).map(|new_ix| (new_ix, 0.0))
            });
            forward.or_else(|| {
                (0..target_old_ix).rev().find_map(|ix| {
                    let id = old.anchor_id_at(ix)?;
                    new.index_of_anchor_id(id).map(|new_ix| (new_ix, 0.0))
                })
            })
        }
    } else {
        None
    };

    ReconcilePlan { ops, anchor }
}

// ---- entrance of incoming messages ----

/// The row that enters as an incoming message: the newest message, the person's own included,
/// appended after the rows of `old`. `None` while the chat is still loading (`settled` is false), while
/// the reader is scrolled back, when nothing of `old` survives, and for rows added above.
fn incoming_row<'a>(
    old: &ChatTimeline,
    new: &'a ChatTimeline,
    settled: bool,
    follow_tail: bool,
) -> Option<&'a str> {
    if !settled || !follow_tail {
        return None;
    }
    let mut incoming = None;
    for (row, entry) in new.rows().iter().zip(new.entries()).rev() {
        if old.row_index_for_id(&entry.row_id).is_some() {
            return incoming;
        }
        if let ChatRow::Item { item, .. } = row
            && matches!(
                item.kind,
                ChatKind::LeaderMessage { .. } | ChatKind::AgentMessage { .. }
            )
        {
            incoming = incoming.or(Some(entry.row_id.as_str()));
        }
    }
    None
}

/// Length in ms, starting opacity, starting drop in pixels and curve of the entrance in `style`
/// (the mockup's `messageMotion`).
fn entrance_motion(style: Effect) -> Option<(f32, f32, f32, [f32; 4])> {
    match style {
        Effect::Off => None,
        Effect::Calm => Some((135.0, 0.66, 0.0, motion::EASE_OUT)),
        Effect::Orbit => Some((520.0, 0.0, 0.0, motion::SPRING)),
        Effect::Kinetic | Effect::Prism => Some((520.0, 0.0, 45.0, motion::SPRING)),
    }
}

/// Draws a message row that arrived `at`. Only its paint moves: the list's row height stays.
pub(in crate::views) fn entrance(
    row: gpui::Div,
    at: Instant,
    style: Effect,
    background: Color,
) -> gpui::Div {
    let Some((ms, from, fall, curve)) = entrance_motion(style) else {
        return row;
    };
    if motion::since(at) >= ms {
        return row;
    }
    let t = motion::eased(at, 0.0, ms, curve);
    row.relative()
        .top(px(fall * (1.0 - t)))
        .opacity((from + (1.0 - from) * t).clamp(0.0, 1.0))
        // GPUI has no subtree transforms. As in the picker, reveal the projected
        // face without changing the measured width or rewrapping selectable text.
        .when(style != Effect::Calm && t < 1., |el| {
            el.child(motion::cover(background, move |w, h| {
                let (x, y) = if style == Effect::Orbit {
                    (0., h * 0.5 * (1. - (85_f32.to_radians() * (1. - t)).cos()))
                } else {
                    let inset = (1. - (0.88 + 0.12 * t)) * 0.5;
                    (w * inset, h * inset)
                };
                vec![[x, y], [w - x, y], [w - x, h - y], [x, h - y]]
            }))
        })
        .child(motion::frames())
}

// ---- rows ----

/// What the message rows share, cached across renders while the timeline and theme are unchanged.
struct Rich {
    theme: Arc<Theme>,
    /// The theme of the message text in the leader's chat, and in a chair's.
    leader_prose: Arc<Theme>,
    chair_prose: Arc<Theme>,
    /// The session's jobs and the files the transcript itself shows as changed.
    links: LinkContext,
}

impl Rich {
    fn new(theme: &Theme, timeline: &ChatTimeline, hide_content: bool) -> Self {
        let tasks = timeline.link_tasks().clone();
        let files = if hide_content {
            HashSet::new()
        } else {
            timeline.link_files().clone()
        };
        Self {
            theme: Arc::new(theme.clone()),
            leader_prose: Arc::new(prose_theme(theme, 1.58)),
            chair_prose: Arc::new(prose_theme(theme, 1.5)),
            links: LinkContext::new(tasks, files),
        }
    }
}

/// `theme` with the mockup's message text: 16 px at the default 14, in `ink`.
fn prose_theme(theme: &Theme, line: f32) -> Theme {
    let mut prose = theme.clone();
    prose.sizes.text = theme.sizes.text * 16.0 / 14.0;
    prose.chat.line_height = prose.sizes.text * line;
    prose.colors.text = theme.colors.ink;
    prose
}

pub(in crate::views) fn avatar(
    theme: &Theme,
    author: ChatAuthor,
    agent: Option<(&str, &str)>,
    size_px: f32,
    glyph: f32,
) -> AnyElement {
    let c = &theme.colors;
    let slot = div()
        .flex_none()
        .size(px(size_px))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full();
    if let Some((account, program)) = agent {
        let drawn = icon_style::icon(theme, account, program);
        return slot
            .child(agent_icon(drawn, glyph, c.text))
            .into_any_element();
    }
    match author {
        ChatAuthor::You => slot
            .bg(hsla(c.wash))
            .child(icon(Icon::Person, glyph, c.highlight)),
        ChatAuthor::Roomia => slot.child(logo::logo(glyph, theme.icon_colors())),
        ChatAuthor::Leader | ChatAuthor::Agent => slot.child(icon(Icon::Chat, glyph, c.muted)),
    }
    .into_any_element()
}

/// The avatar beside the sender line and, under it, `body`. `note` follows the name.
fn chat_message_row(
    ctx: &ChatCtx,
    author: ChatAuthor,
    note: Option<&str>,
    recorded: Option<DateTime<Utc>>,
    body: impl IntoElement,
) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let s = &theme.sizes;

    let (name, small) = match author {
        ChatAuthor::You => (ctx.prompt_name.unwrap_or(words::you()), note),
        ChatAuthor::Leader => (
            words::leader(),
            note.or(ctx
                .prompt_name
                .is_some()
                .then_some(ctx.model.unwrap_or(ctx.agent_name))),
        ),
        ChatAuthor::Roomia => ("roomia", note),
        ChatAuthor::Agent => (ctx.agent_name, note),
    };
    let sender = div()
        .h(px(29.))
        .flex()
        .items_center()
        .gap(px(9.))
        .child(
            div()
                .text_size(px(s.text_label))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(theme.bubble_text()))
                .child(SharedString::from(name.to_owned())),
        )
        .when_some(small, |el, small| {
            el.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(SharedString::from(small.to_owned())),
            )
        })
        .when_some(recorded, |el, at| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(11.5))
                    .text_color(hsla(c.faint))
                    .child(at.with_timezone(&Local).format("%H:%M").to_string()),
            )
        });
    let program = match author {
        ChatAuthor::Agent => true,
        ChatAuthor::Leader => ctx.prompt_name.is_some(),
        ChatAuthor::You | ChatAuthor::Roomia => false,
    };
    if author == ChatAuthor::You {
        return div()
            .w_full()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(5.))
            .child(sender)
            .child(body)
            .into_any_element();
    }
    let badge = div()
        .flex_none()
        .size(px(30.))
        .rounded_full()
        .bg(hsla(c.sidebar))
        .child(avatar(
            theme,
            author,
            program.then_some((ctx.agent_name, ctx.agent_name)),
            30.,
            22.,
        ));
    message_row(badge, sender, body, 11.0, 4.0).into_any_element()
}

/// Shared avatar column and stacked sender and message, with gaps set by the surface.
pub(in crate::views) fn message_row(
    badge: impl IntoElement,
    sender: impl IntoElement,
    body: impl IntoElement,
    column_gap: f32,
    row_gap: f32,
) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .items_start()
        .gap(px(column_gap))
        .child(badge)
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(row_gap))
                .child(sender)
                .child(body),
        )
}

/// The tag under a message for a task or file it names.
fn link_tag(ctx: &ChatCtx, id: String, target: LinkTarget) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let s = &theme.sizes;
    let open = ctx.click(ChatEvent::Open(target.clone()));
    let (glyph, label, file) = match target {
        LinkTarget::Task { id } => (Icon::Jobs, id, false),
        LinkTarget::File { path, line, .. } => (
            Icon::File,
            match line {
                Some(line) => format!("{path}:{line}"),
                None => path,
            },
            true,
        ),
    };
    let (fill, ink) = if file {
        (c.quiet, c.blue)
    } else {
        (c.quiet, c.highlight)
    };
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .hover(|style| style.bg(hsla(c.hover)))
        .on_click(open)
        .my(px(8.))
        .max_w_full()
        .flex()
        .items_center()
        .gap(px(s.icon_gap))
        .px(px(s.pad_small))
        .py(px(s.tiny))
        .rounded(px(theme.radii.button))
        .bg(hsla(fill))
        .font(ctx.fonts.mono.clone())
        .text_size(px(s.text_small))
        .text_color(hsla(ink))
        .child(icon(glyph, s.icon_small, ink))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(label)),
        )
        .when(file, |el| el.child(strokes(ARROW, 12.0, ink)))
        .into_any_element()
}

/// The mockup's `.tasklist`: one row for each job a reply names.
fn task_list(ctx: &ChatCtx, key: &str, ids: Vec<String>) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let s = &theme.sizes;
    let hover = c.hover;
    let rows = ids.into_iter().enumerate().filter_map(|(n, id)| {
        let task = ctx.tasks.get(&id)?;
        let open = ctx.click(ChatEvent::Open(LinkTarget::Task { id }));
        let drawn = icon_style::icon(theme, &task.account, &task.program);
        Some(
            div()
                .id(SharedString::from(format!("chat-task-{key}-{n}")))
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(13.))
                .py(px(10.))
                .cursor_pointer()
                .hover(move |style| style.bg(hsla(hover)))
                .on_click(open)
                .rounded(px(theme.radii.card))
                .bg(hsla(c.quiet))
                .child(agent_icon(drawn, 16.0, c.text))
                .child(
                    div()
                        .flex_none()
                        .min_w(px(68.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(SharedString::from(task.name.clone())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(SharedString::from(task.title.clone())),
                )
                .child(
                    div()
                        .flex_none()
                        .size(px(7.))
                        .rounded_full()
                        .bg(hsla(task.color)),
                )
                .child(
                    div()
                        .flex_none()
                        .min_w(px(48.))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(task.status),
                )
                .child(chevron(true, 14.0, c.muted)),
        )
    });
    div()
        .w_full()
        .max_w(px(680.))
        .my(px(s.pad_small))
        .flex()
        .flex_col()
        .gap(px(4.))
        .text_size(px(s.text_label))
        .text_color(hsla(c.text))
        .children(rows)
        .into_any_element()
}

#[derive(Clone, Copy)]
struct MessageTiming {
    recorded: Option<DateTime<Utc>>,
    wave: Option<Instant>,
}

/// Prose and its links share the same bubble.
fn message(
    ctx: &ChatCtx,
    rich: &Rich,
    key: String,
    author: ChatAuthor,
    item: &ChatItem,
    text: &str,
    timing: MessageTiming,
) -> AnyElement {
    let theme = ctx.theme;
    let s = &theme.sizes;
    let prose_theme = if ctx.leader_chat() {
        &rich.leader_prose
    } else {
        &rich.chair_prose
    };

    let mut targets = Vec::new();
    for span in resolve_message(text, &rich.links) {
        for (_, target) in span.links() {
            if !targets.contains(target) {
                targets.push(target.clone());
            }
        }
    }
    let tag_key = format!("{}-{}", item.job_id, row_id(item));
    let prose = Prose {
        key: key.into(),
        text: text.to_owned(),
        theme: prose_theme.clone(),
        fonts: ctx.fonts.clone(),
        wave: timing.wave,
    };
    let own = author == ChatAuthor::You;
    // In the leader's chat the jobs a reply names are rows of a list, not tags.
    let mut tasks = Vec::new();
    if ctx.leader_chat() && !own {
        targets.retain(|target| match target {
            LinkTarget::Task { id } if ctx.tasks.contains_key(id) => {
                tasks.push(id.clone());
                false
            }
            _ => true,
        });
    }
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .child(prose)
        .when(!tasks.is_empty(), |el| {
            el.child(task_list(ctx, &tag_key, tasks))
        })
        .when(!targets.is_empty(), |el| {
            el.child(
                div().w_full().flex().flex_wrap().gap(px(s.tiny)).children(
                    targets.into_iter().enumerate().map(|(n, target)| {
                        link_tag(ctx, format!("chat-tag-{tag_key}-{n}"), target)
                    }),
                ),
            )
        })
        .into_any_element()
}

/// Lines of a `design.js` icon, in its 24 px box.
type Lines = &'static [&'static [(f32, f32)]];

const DOWN: Lines = &[&[(6., 9.), (12., 15.), (18., 9.)]];
const RIGHT: Lines = &[&[(9., 6.), (15., 12.), (9., 18.)]];
const ARROW: Lines = &[
    &[(5., 12.), (19., 12.)],
    &[(13., 6.), (19., 12.), (13., 18.)],
];

/// The mockup's chevron (`design.js` paths `down` and `right`).
fn chevron(folded: bool, size_px: f32, color: Color) -> impl IntoElement {
    strokes(if folded { RIGHT } else { DOWN }, size_px, color)
}

fn strokes(lines: Lines, size_px: f32, color: Color) -> impl IntoElement {
    let color = hsla(color);
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = size_px / 24.;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let width = 1.7 * unit;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            for line in lines {
                p.move_to(o(line[0].0, line[0].1));
                for &(x, y) in &line[1..] {
                    p.line_to(o(x, y));
                }
            }
            if let Ok(path) = p.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(size_px))
    .flex_none()
}

/// The sections added around a job's task, by name and author. It starts open; its summary line
/// folds it, kept as `key` among the state's toggled rows.
fn additions_row(
    ctx: &ChatCtx,
    key: String,
    folded: bool,
    parts: Option<&[PromptPartView]>,
    recorded: Option<DateTime<Utc>>,
) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let s = &theme.sizes;
    let body = div()
        .w_full()
        .flex()
        .flex_col()
        .px(px(14.))
        .py(px(9.))
        .rounded(px(theme.radii.card))
        .bg(hsla(c.quiet))
        .text_size(px(s.text * 0.95))
        .text_color(hsla(c.muted));
    let body = match parts {
        None => body.child(MASK),
        Some(parts) => {
            let names = parts
                .iter()
                .map(|part| part.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let summary = div()
                .id(SharedString::from(format!("chat-{key}")))
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .cursor_pointer()
                .my(px(2.))
                .text_size(px(s.text_label * 13. / 14.))
                .font_weight(FontWeight(550.))
                .text_color(hsla(c.text))
                .on_click(ctx.click(ChatEvent::ToggleRow(key)))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(SharedString::from(names)),
                )
                .child(chevron(folded, s.icon, c.text));
            body.child(summary).when(!folded, |el| {
                el.child(
                    div()
                        .mt(px(6.))
                        .flex()
                        .flex_col()
                        .children(parts.iter().map(|part| {
                            SharedString::from(format!("{} · {}", part.name, part.author))
                        })),
                )
            })
        }
    };
    chat_message_row(
        ctx,
        ChatAuthor::Roomia,
        Some(words::added_context()),
        recorded,
        body,
    )
}

/// A run of commands and file changes, folded.
fn fold_rows(ctx: &ChatCtx, timeline: &ChatTimeline, ix: usize, items: &[ChatItem]) -> AnyElement {
    let emit = ctx.emit.clone();
    let toggle: ActivityEmit = Rc::new(move |event, window, cx| {
        let id = match event {
            ActivityEvent::ToggleBlock(id) => id,
            ActivityEvent::ToggleEntry(id) => entry_key(&id),
        };
        emit(ChatEvent::ToggleRow(id), window, cx)
    });
    let Some(block) = fold_turn(items, timeline.activity_elapsed(ix)) else {
        return div().into_any_element();
    };
    let live = timeline.live_tool() == Some(ix) && block.status == ActivityStatus::Running;
    let open: HashSet<String> = block
        .entries
        .iter()
        .map(|entry| entry.id())
        .filter(|id| timeline.is_expanded(&entry_key(id)))
        .map(str::to_owned)
        .collect();
    activity_fold(
        ctx,
        live,
        &block,
        ActivityExpansion {
            block_open: timeline.is_expanded(&block.id),
            open_entries: &open,
        },
        &toggle,
    )
}

/// The parts of the collapsed one-line form of a command or file change.
struct Line {
    glyph: &'static str,
    text: String,
    meta: String,
    deviation: bool,
    /// Tint for rows that stand out: `Some(true)` bad, `Some(false)` warn.
    alert: Option<bool>,
}

fn line_of(item: &ChatItem) -> Option<Line> {
    match &item.kind {
        ChatKind::Command {
            command,
            status,
            exit_code,
            deviation,
        } => {
            let mut meta = status_label(*status).to_owned();
            if let Some(code) = exit_code {
                meta.push_str(&format!(" · {}", words::exit_code(&code.to_string())));
            }
            Some(Line {
                glyph: status_glyph(*status),
                text: command.lines().next().unwrap_or("").to_owned(),
                meta,
                deviation: *deviation,
                alert: match (status, deviation) {
                    (CommandStatus::Denied, _) => Some(true),
                    (_, true) => Some(false),
                    _ => None,
                },
            })
        }
        ChatKind::FileChange {
            path,
            op,
            additions,
            deletions,
        } => Some(Line {
            glyph: op_glyph(*op),
            text: path.clone(),
            meta: diff_stat(*additions, *deletions),
            deviation: false,
            alert: None,
        }),
        _ => None,
    }
}

/// A command or file row opens on click to show its full text.
fn line_toggles(item: &ChatItem) -> bool {
    matches!(
        item.kind,
        ChatKind::Command { .. } | ChatKind::FileChange { .. }
    )
}

/// A collapsed command or file row. `expanded` shows the full command in mono.
fn item_line(
    ctx: &ChatCtx,
    id: &str,
    item: &ChatItem,
    expanded: bool,
    elapsed: Option<Duration>,
) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let Some(mut line) = line_of(item) else {
        return div().into_any_element();
    };
    if let Some(duration) = elapsed {
        line.meta
            .push_str(&format!(" · {}", format_elapsed(duration.as_secs())));
    }
    let tone = match line.alert {
        Some(true) => c.bad,
        Some(false) => c.warn,
        None => c.muted,
    };
    let full = match &item.kind {
        ChatKind::Command { command, .. } if expanded => Some(command.clone()),
        ChatKind::FileChange { path, .. } if expanded => Some(path.clone()),
        _ => None,
    };
    let head = div()
        .flex()
        .items_center()
        .gap(px(theme.sizes.icon_gap))
        .child(div().flex_none().child(line.glyph))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(line.text)),
        )
        .when(!line.meta.is_empty(), |el| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.faint))
                    .child(SharedString::from(line.meta)),
            )
        })
        .when(line.deviation, |el| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.warn))
                    .child(words::unexpected()),
            )
        });
    let stand_out = line.alert.is_some();
    div()
        .id(SharedString::from(format!("chat-item-{id}")))
        .w(px(
            bubble_width(theme, ctx.usable_width).max(ctx.usable_width * 0.9)
        ))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(if expanded { 5. } else { theme.sizes.tiny }))
        .px(px(theme.sizes.pad_small))
        .py(px(theme.sizes.tiny))
        .rounded(px(theme.radii.button))
        .text_size(px(theme.sizes.text_small))
        .when(expanded, |el| el.line_height(gpui::relative(1.55)))
        .text_color(hsla(tone))
        .when(stand_out, |el| {
            el.bg(hsla(c.raised)).border_1().border_color(hsla(tone))
        })
        .when(expanded && !stand_out, |el| {
            el.rounded_none()
                .px(px(12.))
                .py(px(6.))
                .bg(hsla(c.quiet))
                .border_l_2()
                .border_color(hsla(c.accent_2))
        })
        .when(line_toggles(item), |el| {
            el.cursor_pointer()
                .on_click(ctx.click(ChatEvent::ToggleRow(id.to_owned())))
        })
        .child(head)
        .when_some(full, |el, command| {
            el.child(
                div()
                    .font(ctx.fonts.mono.clone())
                    .text_color(hsla(c.text))
                    .whitespace_normal()
                    .child(SharedString::from(command)),
            )
        })
        .into_any_element()
}

/// Where one particle of the live line is at `phase` (0 to 1) of its cycle: its centre from
/// the middle of the 21 px slot, and its width and height (`motion.css` `beats`, `satellites`
/// and `levels`). `resting` is the place of a particle in a row.
fn particle(style: Effect, phase: f32, resting: f32) -> (f32, f32, f32, f32) {
    match style {
        Effect::Orbit => {
            const PATH: [(f32, f32, f32); 5] = [
                (8., 0., 1.),
                (0., 5., 1.45),
                (-8., 0., 1.),
                (0., -5., 0.65),
                (8., 0., 1.),
            ];
            let at = phase.fract() * 4.0;
            let ((x0, y0, s0), (x1, y1, s1)) = (PATH[at as usize], PATH[at as usize + 1]);
            let t = at.fract();
            let size = 4.0 * (s0 + (s1 - s0) * t);
            (x0 + (x1 - x0) * t, y0 + (y1 - y0) * t, size, size)
        }
        Effect::Prism => {
            let half = 1.0 - (phase.fract() * 2.0 - 1.0).abs();
            let scale = 0.22 + 0.96 * motion::bezier(motion::EASE_IN_OUT, half);
            (resting, 0.0, 4.0, 12.0 * scale)
        }
        Effect::Kinetic => {
            let (lift, scale) = beat(phase.fract());
            (resting, lift, 4.0 * scale, 4.0 * scale)
        }
        Effect::Off | Effect::Calm => (resting, 0.0, 4.0, 4.0),
    }
}

// Share the phase across the particles and text even when the fold is reopened.
fn activity_phase(theme: &Theme) -> f32 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let pulse_ms = theme.chat.dot_ms.max(1) as f32 * DOTS as f32 * 25. / 21.;
    motion::since(*START.get_or_init(Instant::now)) / pulse_ms
}

fn sweep_color(colors: [Color; 3], x: f32, phase: f32) -> Color {
    let [muted, cyan, pink] = colors;
    let stops = [muted, cyan, pink, muted];
    let pos = (x / 2.3 + phase).rem_euclid(1.) * 3.;
    let i = (pos as usize).min(2);
    stops[i + 1].mix(stops[i], pos - i as f32)
}

#[derive(IntoElement)]
pub(super) struct ActivityText {
    text: SharedString,
    colors: [Color; 3],
    phase: Option<f32>,
}

pub(super) fn activity_text(
    theme: &Theme,
    text: impl Into<SharedString>,
    live: bool,
) -> ActivityText {
    let c = &theme.colors;
    ActivityText {
        text: text.into(),
        colors: [c.muted, c.cyan, c.pink],
        phase: (live && motion::moving() && motion::cue("activity") == Effect::Prism)
            .then(|| (activity_phase(theme) * 0.5).fract()),
    }
}

impl RenderOnce for ActivityText {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(phase) = self.phase.filter(|_| !cx.reduce_motion()) else {
            return self.text.into_any_element();
        };
        // Bound the work for long, ellipsized command lines.
        let count = self.text.chars().take(256).count() as f32;
        let spans = self
            .text
            .char_indices()
            .take(256)
            .enumerate()
            .map(|(i, (start, ch))| {
                let tone = sweep_color(self.colors, i as f32 / count, phase);
                (
                    start..start + ch.len_utf8(),
                    gpui::HighlightStyle {
                        color: Some(hsla(tone)),
                        ..Default::default()
                    },
                )
            });
        gpui::StyledText::new(self.text.clone())
            .with_highlights(spans)
            .into_any_element()
    }
}

pub(super) fn particles(ctx: &ChatCtx) -> impl IntoElement + use<> {
    let c = &ctx.theme.colors;
    let style = motion::cue("activity");
    let period = if style == Effect::Orbit { 1.5 } else { 1. };
    let lead = 0.33 / period;
    let phase = (activity_phase(ctx.theme) / period).fract();
    let frame = ctx.frame.clone();
    let colors = [c.accent_2, c.cyan, c.purple];
    canvas(
        move |bounds, window, cx| {
            let visible = !bounds.is_empty()
                && window.is_visible()
                && bounds.intersects(&window.content_mask().bounds);
            let moving = visible
                && !cx.reduce_motion()
                && motion::moving()
                && !matches!(style, Effect::Off | Effect::Calm);
            (visible, moving)
        },
        move |bounds, (visible, moving), window, _| {
            if !visible {
                return;
            }
            let middle = bounds.origin.y + bounds.size.height * 0.5;
            for (i, color) in colors.into_iter().enumerate() {
                let resting = i as f32 * 8.5 - 8.5;
                let (x, y, width, height) = if moving {
                    particle(style, phase + i as f32 * lead, resting)
                } else {
                    (resting, 0.0, 4.0, 4.0)
                };
                let x = bounds.origin.x + px(10.5 + x - width * 0.5);
                let y = middle + px(y - height * 0.5);
                let dot = Bounds::new(point(x, y), size(px(width), px(height)));
                window.paint_quad(fill(dot, hsla(color)).corner_radii(px(width * 0.5)));
            }
            if moving {
                frame.painted(Instant::now() + PARTICLE_FRAME);
            }
        },
    )
    .flex_none()
    .w(px(21.))
    .h(px(18.))
}

/// The live line: three particles, what is going on and, when there are any, the recent steps
/// behind `toggle`. A cycle takes 1250 ms at the default `dot_ms`; repaints are only requested
/// while the particles are on screen and move.
fn live_line(
    ctx: &ChatCtx,
    id: &str,
    label: &'static str,
    steps: Vec<(&'static str, String)>,
    open: bool,
) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let text_size = theme.sizes.text_small * 12.5 / 12.0;
    let summary = div()
        .id(SharedString::from(format!("chat-live-{id}")))
        .flex()
        .items_center()
        .gap(px(7.))
        .min_h(px(21.))
        .text_size(px(text_size))
        .text_color(hsla(c.highlight))
        .child(particles(ctx))
        .child(activity_text(theme, label, true))
        .when(!steps.is_empty(), |el| {
            el.cursor_pointer()
                .on_click(ctx.click(ChatEvent::ToggleRow(id.to_owned())))
                .child(chevron(!open, 12.0, c.highlight))
        });
    let last = steps.len().saturating_sub(1);
    let open = open && !steps.is_empty();
    div()
        .flex()
        .flex_col()
        .items_start()
        .px(px(theme.sizes.pad_small))
        .child(summary)
        .when(open, |el| {
            el.child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(15.))
                    .gap_y(px(4.))
                    .pt(px(8.))
                    .pl(px(3.))
                    .text_size(px(theme.sizes.text_small))
                    .text_color(hsla(c.muted))
                    .children(steps.into_iter().enumerate().map(|(n, (glyph, text))| {
                        let tone = if n == last { c.purple } else { c.teal };
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(div().flex_none().text_color(hsla(tone)).child(glyph))
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(activity_text(theme, text, n == last)),
                            )
                    })),
            )
        })
        .into_any_element()
}

/// The live line of the thinking row `id`, with the last three steps since the newest message.
fn thinking(ctx: &ChatCtx, timeline: &ChatTimeline, hide_content: bool, id: &str) -> AnyElement {
    let mut steps = Vec::new();
    let mut own = false;
    let end = timeline.row_index_for_id(id).unwrap_or(0);
    for ix in (0..end).rev() {
        let Some(row) = timeline.visible_row(ix, hide_content) else {
            continue;
        };
        let items = match row.as_ref() {
            ChatRow::Summary { items, .. } => items.as_slice(),
            ChatRow::Item { item, .. } => std::slice::from_ref(item),
        };
        let mut spoke = false;
        for item in items.iter().rev() {
            if matches!(
                item.kind,
                ChatKind::LeaderMessage { .. } | ChatKind::AgentMessage { .. }
            ) {
                own = timeline.author_of(item) == ChatAuthor::You;
                spoke = true;
                break;
            }
            if steps.len() < 3
                && let Some(line) = line_of(item)
            {
                steps.push((line.glyph, line.text));
            }
        }
        if spoke {
            break;
        }
    }
    steps.reverse();
    let label = if own && steps.is_empty() {
        words::reading_message()
    } else if ctx.leader_chat() && ctx.tasks.values().any(|task| task.working) {
        words::waiting_for_chairs()
    } else {
        words::working()
    };
    live_line(ctx, id, label, steps, timeline.is_expanded(id))
}

// A single visible bubble can span independently measured list items. Keep
// activity folds and live updates addressable by their original row ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Message(ChatAuthor),
    Activity,
}

impl Part {
    fn joins(self, other: Self, agent: ChatAuthor) -> bool {
        use Part::*;
        match (self, other) {
            (Activity, Activity) => true,
            (Activity, Message(author)) => author == agent,
            (Message(_), Activity) => false,
            (Message(_), Message(_)) => false,
        }
    }
}

fn part(timeline: &ChatTimeline, ix: usize) -> Option<Part> {
    match timeline.rows().get(ix)? {
        ChatRow::Summary { .. } => Some(Part::Activity),
        ChatRow::Item { item, .. } => match item.kind {
            ChatKind::Usage { .. } => None,
            ChatKind::Thinking if timeline.thinking_row() != Some(ix) => None,
            ChatKind::LeaderMessage { .. } | ChatKind::AgentMessage { .. } => {
                Some(Part::Message(timeline.author_of(item)))
            }
            _ => Some(Part::Activity),
        },
    }
}

#[derive(Clone, Copy)]
struct Bubble {
    ix: usize,
    author: ChatAuthor,
    first: bool,
    last: bool,
}

impl Bubble {
    fn at(timeline: &ChatTimeline, ix: usize, leader: bool) -> Option<Self> {
        let current = part(timeline, ix)?;
        let rows = timeline.rows();
        let neighbor = |i: usize| part(timeline, i).map(|p| (p, rows[i].job_id()));
        let prev = (0..ix).rev().find_map(neighbor);
        let next = (ix + 1..timeline.len()).find_map(neighbor);
        let job = rows[ix].job_id();
        let agent = if leader {
            ChatAuthor::Leader
        } else {
            ChatAuthor::Agent
        };
        let author = match current {
            Part::Message(author) => author,
            Part::Activity => agent,
        };
        Some(Self {
            ix,
            author,
            first: !prev.is_some_and(|(p, id)| id == job && p.joins(current, agent)),
            last: !next.is_some_and(|(p, id)| id == job && current.joins(p, agent)),
        })
    }

    fn draw(
        self,
        ctx: &ChatCtx,
        recorded: Option<DateTime<Utc>>,
        content: AnyElement,
    ) -> AnyElement {
        let c = &ctx.theme.colors;
        let radius = px(ctx.theme.radii.card);
        let body = div().min_w_0().child(content);
        if self.author == ChatAuthor::You {
            let prompt = body
                .max_w(gpui::relative(0.84))
                .px(px(18.))
                .py(px(13.))
                .rounded(radius)
                .rounded_br(px(3.))
                .bg(hsla(c.accent_2.mix(c.base, 0.24)));
            return chat_message_row(ctx, self.author, None, recorded, prompt);
        }
        let reply = body
            .w_full()
            .bg(hsla(c.raised))
            .px(px(19.))
            .when(self.first, |el| {
                el.pt(px(16.)).rounded_tl(px(4.)).rounded_tr(radius)
            })
            .when(self.last, |el| {
                el.pb(px(16.)).rounded_bl(radius).rounded_br(radius)
            })
            .when(!self.last, |el| el.pb(px(8.)));
        if self.first {
            chat_message_row(ctx, self.author, None, recorded, reply)
        } else {
            div().w_full().pl(px(41.)).child(reply).into_any_element()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn chat_row(
    ctx: &ChatCtx,
    rich: &Rich,
    timeline: &ChatTimeline,
    room: &Path,
    job_id: &str,
    hide_content: bool,
    row: &ChatRow,
    bubble: Bubble,
    timing: MessageTiming,
) -> AnyElement {
    let content = match row {
        ChatRow::Summary { items, .. } => fold_rows(ctx, timeline, bubble.ix, items),
        ChatRow::Item { id, item } => match &item.kind {
            ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => {
                // The theme is part of the key: a new one draws the text anew.
                let key = prose_key(room, job_id, id, ctx.theme);
                let author = timeline.author_of(item);
                let drawn = bubble.draw(
                    ctx,
                    timing.recorded,
                    message(ctx, rich, key, author, item, text, timing),
                );
                let added = (*id == format!("task-{}", item.job_id))
                    .then(|| timeline.additions_for(&item.job_id, hide_content))
                    .flatten();
                return match added {
                    Some(parts) => {
                        let key = format!("context:{}", item.job_id);
                        let folded = timeline.is_expanded(&key);
                        let context = additions_row(ctx, key, folded, parts, timing.recorded);
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(ctx.message_gap()))
                            .child(context)
                            .child(drawn)
                            .into_any_element()
                    }
                    None => drawn,
                };
            }
            ChatKind::Thinking => thinking(ctx, timeline, hide_content, id),
            ChatKind::Command {
                deviation: false,
                status: CommandStatus::Completed | CommandStatus::Running | CommandStatus::Requested,
                ..
            }
            | ChatKind::FileChange { .. } => {
                fold_rows(ctx, timeline, bubble.ix, std::slice::from_ref(item))
            }
            ChatKind::Command { .. } => {
                // A lone item opens on click to show its full command or path.
                item_line(
                    ctx,
                    id,
                    item,
                    timeline.is_expanded(id),
                    timeline.activity_elapsed(bubble.ix),
                )
            }
            ChatKind::Usage { .. } => div().into_any_element(),
        },
    };
    bubble.draw(ctx, timing.recorded, content)
}

#[derive(IntoElement)]
struct ReadingColumn(gpui::Div);

impl RenderOnce for ReadingColumn {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.0.w(gpui::relative(0.96)).max_w(px(810.)).mx_auto()
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ThemeSignature {
    text: Color,
    muted: Color,
    accent: Color,
    accent_2: Color,
    base: Color,
    raised: Color,
    quiet: Color,
    wash: Color,
    hover: Color,
    ink: Color,
    text_size: f32,
    pad_small: f32,
}

impl ThemeSignature {
    fn of(theme: &Theme) -> Self {
        Self {
            text: theme.colors.text,
            muted: theme.colors.muted,
            accent: theme.colors.accent,
            accent_2: theme.colors.accent_2,
            base: theme.colors.base,
            raised: theme.colors.raised,
            quiet: theme.colors.quiet,
            wash: theme.colors.wash,
            hover: theme.colors.hover,
            ink: theme.colors.ink,
            text_size: theme.sizes.text,
            pad_small: theme.sizes.pad_small,
        }
    }
}

struct ScrollBridge {
    room: PathBuf,
    job_id: String,
    scroll: ScrollHandle,
    emit: Emit,
    state_follow_tail: bool,
    last_handle_y: Pixels,
    last_reported_at_end: Option<bool>,
    defer_scheduled: bool,
}

/// Persistent virtualized viewport state for one chat, keyed by `(room, job_id)`.
struct ChatViewport {
    list: ListState,
    bridge: Rc<RefCell<ScrollBridge>>,
    synced_timeline: Arc<ChatTimeline>,
    synced_earlier_history: bool,
    synced_hide_content: bool,
    last_state_follow_tail: bool,
    theme_sig: ThemeSignature,
    rich: Rc<Rich>,
    /// When the timeline first had rows.
    filled_at: Option<Instant>,
    /// The newest incoming message and when it arrived.
    entering: Option<(String, Instant)>,
    /// The jobs the rows were measured with: a known one is a list row, not a tag.
    known_tasks: HashSet<String>,
}

fn list_scroll_metrics(list: &ListState) -> (f32, bool) {
    let count = list.item_count();
    if count == 0 {
        return (0.0, true);
    }
    let offset_y = (-f32::from(list.scroll_px_offset_for_scrollbar().y)).max(0.0);
    let max_y = f32::from(list.max_offset_for_scrollbar().y).max(0.0);
    if list.is_following_tail() {
        return (offset_y, true);
    }
    let at_end = match list.is_scrolled_to_end() {
        Some(end) => end,
        None => {
            let viewport = list.viewport_bounds();
            if viewport.size.height <= px(0.) {
                at_bottom(-offset_y, max_y)
            } else {
                match list.bounds_for_item(count - 1) {
                    Some(last_bounds) => {
                        last_bounds.bottom() <= viewport.bottom() + px(BOTTOM_SLACK)
                    }
                    None => false,
                }
            }
        }
    };
    (offset_y, at_end)
}

impl ChatViewport {
    #[allow(clippy::too_many_arguments)]
    fn new(
        room: PathBuf,
        job_id: String,
        timeline: Arc<ChatTimeline>,
        earlier_history: bool,
        hide_content: bool,
        follow_tail: bool,
        scroll: ScrollHandle,
        theme: &Theme,
        emit: Emit,
    ) -> Self {
        let count = usize::from(earlier_history) + timeline.len();
        let list = ListState::new(count, ListAlignment::Top, px(VIEWPORT_OVERDRAW_PX))
            .with_uniform_item_height(px(ESTIMATED_ROW_HEIGHT_PX));
        if follow_tail {
            list.set_follow_mode(FollowMode::Tail);
        }
        let bridge = Rc::new(RefCell::new(ScrollBridge {
            room,
            job_id,
            scroll,
            emit,
            state_follow_tail: follow_tail,
            last_handle_y: px(0.),
            last_reported_at_end: Some(follow_tail),
            defer_scheduled: false,
        }));
        let list_for_scroll = list.clone();
        let bridge_for_scroll = bridge.clone();
        list.set_scroll_handler(move |_, window, cx| {
            // Never borrow `list` inside `scroll_handler`: `List::scroll` holds a mutable borrow.
            {
                let mut b = bridge_for_scroll.borrow_mut();
                if b.defer_scheduled {
                    return;
                }
                b.defer_scheduled = true;
            }
            let list = list_for_scroll.clone();
            let bridge = bridge_for_scroll.clone();
            window.defer(cx, move |window, cx| {
                let (room, job_id, scroll, emit) = {
                    let mut b = bridge.borrow_mut();
                    b.defer_scheduled = false;
                    (
                        b.room.clone(),
                        b.job_id.clone(),
                        b.scroll.clone(),
                        b.emit.clone(),
                    )
                };
                let (offset_y, at_end) = list_scroll_metrics(&list);
                let handle_y = px(-offset_y);
                scroll.set_offset(point(px(0.), handle_y));
                {
                    let mut b = bridge.borrow_mut();
                    b.last_handle_y = handle_y;
                    b.last_reported_at_end = Some(at_end);
                }
                record_scroll_report(room, job_id, offset_y, at_end);
                emit(ChatEvent::Scrolled, window, cx);
            });
        });

        let rich = Rc::new(Rich::new(theme, &timeline, hide_content));
        let filled_at = (!timeline.is_empty()).then(Instant::now);
        Self {
            list,
            bridge,
            filled_at,
            entering: None,
            known_tasks: HashSet::new(),
            synced_timeline: timeline,
            synced_earlier_history: earlier_history,
            synced_hide_content: hide_content,
            last_state_follow_tail: follow_tail,
            theme_sig: ThemeSignature::of(theme),
            rich,
        }
    }

    fn synced_len(&self) -> usize {
        usize::from(self.synced_earlier_history) + self.synced_timeline.len()
    }

    #[allow(clippy::too_many_arguments)]
    fn sync(
        &mut self,
        room: &Path,
        job_id: &str,
        timeline: &Arc<ChatTimeline>,
        earlier_history: bool,
        hide_content: bool,
        follow_tail: bool,
        scroll: &ScrollHandle,
        theme: &Theme,
        emit: &Emit,
    ) {
        {
            let mut b = self.bridge.borrow_mut();
            b.room.clone_from(&room.to_path_buf());
            b.job_id.clear();
            b.job_id.push_str(job_id);
            b.scroll = scroll.clone();
            b.emit = emit.clone();
            if b.state_follow_tail != follow_tail {
                b.state_follow_tail = follow_tail;
                b.last_reported_at_end = Some(follow_tail);
            }
        }

        let timeline_changed = timeline.revision() != self.synced_timeline.revision()
            || earlier_history != self.synced_earlier_history;
        let hide_changed = hide_content != self.synced_hide_content;
        let next_sig = ThemeSignature::of(theme);
        let fonts_changed = self.rich.theme.fonts != theme.fonts
            || self.rich.theme.sizes.text_weight != theme.sizes.text_weight;
        let theme_changed = next_sig != self.theme_sig || fonts_changed;
        let metrics_changed = fonts_changed
            || next_sig.text_size != self.theme_sig.text_size
            || next_sig.pad_small != self.theme_sig.pad_small;

        if timeline_changed || hide_changed || theme_changed {
            self.rich = Rc::new(Rich::new(theme, timeline, hide_content));
            self.theme_sig = next_sig;
        }

        if timeline_changed {
            let old_len = self.synced_len();
            let new_len = usize::from(earlier_history) + timeline.len();
            if old_len == 0 && new_len > 0 {
                self.list
                    .reset_with_uniform_height(new_len, px(ESTIMATED_ROW_HEIGHT_PX));
                if follow_tail {
                    self.list.set_follow_mode(FollowMode::Tail);
                } else {
                    self.list.set_follow_mode(FollowMode::Normal);
                }
            } else {
                let old_top = if old_len > 0 {
                    let top = self.list.logical_scroll_top();
                    (top.item_ix < old_len).then_some((top.item_ix, f32::from(top.offset_in_item)))
                } else {
                    None
                };
                let old_entries = ViewportEntries {
                    earlier_history: self.synced_earlier_history,
                    timeline: &self.synced_timeline,
                };
                let new_entries = ViewportEntries {
                    earlier_history,
                    timeline,
                };
                let plan = reconcile_viewport(old_entries, new_entries, old_top, follow_tail);
                for op in plan.ops {
                    match op {
                        ViewportOp::Splice {
                            old_range,
                            new_count,
                        } => {
                            // The two surviving edges can gain or lose padding
                            // and a sender when activity joins a reply.
                            let start = old_range.start;
                            self.list.splice(old_range, new_count);
                            if start > 0 {
                                self.list.remeasure_items(start - 1..start);
                            }
                            let end = start + new_count;
                            if end < self.list.item_count() {
                                self.list.remeasure_items(end..end + 1);
                            }
                        }
                        ViewportOp::Remeasure(range) => self.list.remeasure_items(range),
                    }
                }
                if !follow_tail {
                    if self.last_state_follow_tail {
                        self.list.set_follow_mode(FollowMode::Normal);
                    }
                    if let Some((anchor_ix, offset_px)) = plan.anchor {
                        self.list.scroll_to(ListOffset {
                            item_ix: anchor_ix,
                            offset_in_item: px(offset_px.max(0.0)),
                        });
                    }
                } else if !self.last_state_follow_tail {
                    self.list.set_follow_mode(FollowMode::Tail);
                }
            }
            let settled = self
                .filled_at
                .is_some_and(|at| at.elapsed() >= PRELOAD_SETTLE);
            if let Some(id) = incoming_row(&self.synced_timeline, timeline, settled, follow_tail) {
                self.entering = Some((id.to_owned(), Instant::now()));
            }
            if self.filled_at.is_none() && !timeline.is_empty() {
                self.filled_at = Some(Instant::now());
            }
            self.synced_timeline = Arc::clone(timeline);
            self.synced_earlier_history = earlier_history;
        } else if follow_tail && !self.last_state_follow_tail {
            self.list.set_follow_mode(FollowMode::Tail);
        } else if !follow_tail && self.last_state_follow_tail {
            self.list.set_follow_mode(FollowMode::Normal);
        }

        if hide_changed || metrics_changed {
            self.list.remeasure();
            self.synced_hide_content = hide_content;
        }

        // Honor an external pixel offset restore on `ScrollHandle` (e.g. reopening a docked chat).
        let handle_y = scroll.offset().y;
        let last_handle_y = self.bridge.borrow().last_handle_y;
        if !follow_tail && handle_y != last_handle_y && self.synced_len() > 0 {
            let target_y = (-f32::from(handle_y)).max(0.0);
            self.list.set_follow_mode(FollowMode::Normal);
            self.list.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            if target_y > 0.0 {
                self.list.scroll_by(px(target_y));
            }
            self.bridge.borrow_mut().last_handle_y = handle_y;
        }

        self.last_state_follow_tail = follow_tail;
    }
}

#[derive(IntoElement)]
struct ChatBodyList {
    recorded: HashMap<usize, DateTime<Utc>>,
    room: PathBuf,
    job_id: String,
    timeline: Arc<ChatTimeline>,
    hide_content: bool,
    earlier_history: bool,
    follow_tail: bool,
    scroll: ScrollHandle,
    theme: Theme,
    fonts: Fonts,
    usable_width: f32,
    agent_name: String,
    prompt_name: Option<String>,
    model: Option<String>,
    tasks: Rc<HashMap<String, TaskRow>>,
    frame: Rc<MotionFrame>,
    emit: Emit,
}

impl RenderOnce for ChatBodyList {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = SharedString::from(format!(
            "chat-viewport-{}-{}",
            self.room.display(),
            self.job_id
        ));
        let viewport = window.use_keyed_state(key, cx, |_, _| {
            ChatViewport::new(
                self.room.clone(),
                self.job_id.clone(),
                Arc::clone(&self.timeline),
                self.earlier_history,
                self.hide_content,
                self.follow_tail,
                self.scroll.clone(),
                &self.theme,
                self.emit.clone(),
            )
        });
        let (list_state, rich, bridge, entering) = viewport.update(cx, |vp, _| {
            vp.sync(
                &self.room,
                &self.job_id,
                &self.timeline,
                self.earlier_history,
                self.hide_content,
                self.follow_tail,
                &self.scroll,
                &self.theme,
                &self.emit,
            );
            if vp.known_tasks.len() != self.tasks.len()
                || !self.tasks.keys().all(|id| vp.known_tasks.contains(id))
            {
                vp.known_tasks = self.tasks.keys().cloned().collect();
                vp.list.remeasure();
            }
            (
                vp.list.clone(),
                vp.rich.clone(),
                vp.bridge.clone(),
                vp.entering.clone(),
            )
        });

        let leader = self.prompt_name.is_some();
        let pad = if leader { 14. } else { self.theme.sizes.pad };
        let pad_small = self.theme.sizes.pad_small;
        let room = self.room;
        let job_id = self.job_id;
        let timeline = self.timeline;
        let recorded = self.recorded;
        let hide_content = self.hide_content;
        let earlier_history = self.earlier_history;
        let fonts = self.fonts;
        let usable_width = self.usable_width;
        let agent_name = self.agent_name;
        let prompt_name = self.prompt_name;
        let model = self.model;
        let tasks = self.tasks;
        let frame = self.frame;
        let emit = self.emit;
        let theme_for_rows = rich.theme.clone();

        // Read list geometry before GPUI borrows it to draw the rows. Only the
        // seven messages above a new tail message move, for at most 350 ms.
        let entering = entering.and_then(|(id, at)| {
            if !self.follow_tail
                || cx.reduce_motion()
                || !motion::moving()
                || motion::since(at) >= 920.
            {
                return None;
            }
            let index = timeline.row_index_for_id(&id)?;
            let style = motion::cue("message");
            let slide = if matches!(style, Effect::Off | Effect::Calm) || motion::since(at) >= 350.
            {
                0.
            } else {
                let height = list_state
                    .bounds_for_item(index + usize::from(earlier_history))
                    .map_or(ESTIMATED_ROW_HEIGHT_PX, |bounds| {
                        f32::from(bounds.size.height)
                    });
                let scrollable = f32::from(list_state.max_offset_for_scrollbar().y).max(0.);
                height.min(scrollable).min(140.)
                    * (1. - motion::eased(at, 0., 350., motion::EASE_OUT))
            };
            Some((index, at, style, slide))
        });

        // Measure only already-laid-out endpoints. Long conversations keep
        // their normal viewport and never require an eager pass over history.
        let center = move |list: &ListState| {
            if leader
                && let Some(last) = list.item_count().checked_sub(1)
                && let Some(first) = list.bounds_for_item(0)
                && let Some(end) = list.bounds_for_item(last)
            {
                let height = f32::from(end.bottom() - first.top()) - pad_small;
                ((f32::from(list.viewport_bounds().size.height) - height) * 0.5 - pad).max(0.)
            } else {
                0.
            }
        };
        let inset = center(&list_state);
        let virtual_list = list(list_state.clone(), move |ix, _, _| {
            let ctx = ChatCtx {
                theme: &theme_for_rows,
                fonts: &fonts,
                usable_width,
                agent_name: &agent_name,
                prompt_name: prompt_name.as_deref(),
                model: model.as_deref(),
                tasks: tasks.clone(),
                frame: frame.clone(),
                emit: emit.clone(),
            };
            if earlier_history && ix == 0 {
                let c = &ctx.theme.colors;
                let pill = div().w_full().flex().justify_center().child(
                    div()
                        .id("chat-load-earlier")
                        .px(px(ctx.theme.sizes.pad))
                        .py(px(ctx.theme.sizes.tiny))
                        .rounded(px(ctx.theme.radii.pill))
                        .cursor_pointer()
                        .text_size(px(ctx.theme.sizes.text_small))
                        .text_color(hsla(c.muted))
                        .border_1()
                        .border_color(hsla(c.line))
                        .hover(|style| style.bg(hsla(c.hover)))
                        .on_click(ctx.click(ChatEvent::LoadEarlier))
                        .child(words::load_earlier()),
                );
                return div()
                    .w_full()
                    .child(ReadingColumn(
                        div().px(px(3.)).pb(px(pad_small)).child(pill),
                    ))
                    .into_any_element();
            }
            let row_ix = ix - usize::from(earlier_history);
            let Some(row) = timeline.visible_row(row_ix, hide_content) else {
                return div().into_any_element();
            };
            let Some(bubble) = Bubble::at(&timeline, row_ix, ctx.leader_chat()) else {
                return div().into_any_element();
            };
            // The entrance of this row, when it is the one that just arrived.
            let arrived =
                entering.and_then(|(index, at, style, _)| (index == row_ix).then_some((at, style)));
            // Prism's ink wave colours the words of a short message instead of moving the row.
            let wave = arrived.and_then(|(at, style)| {
                let short = matches!(
                    row.as_ref(),
                    ChatRow::Item { item, .. } if matches!(
                        &item.kind,
                        ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. }
                            if text.chars().count() < 600
                    )
                );
                (style == Effect::Prism && short).then_some(at)
            });
            // When activity opens a bubble, show its reply's timestamp
            // on the shared sender line.
            let timestamp = recorded.get(&row_ix).copied().or_else(|| {
                if !bubble.first
                    || bubble.last
                    || !matches!(part(&timeline, row_ix), Some(Part::Activity))
                {
                    return None;
                }
                (row_ix + 1..timeline.len())
                    .find_map(|i| match part(&timeline, i) {
                        Some(Part::Message(author)) => Some(if author == bubble.author {
                            recorded.get(&i).copied()
                        } else {
                            None
                        }),
                        _ => None,
                    })
                    .flatten()
            });
            let drawn = chat_row(
                &ctx,
                &rich,
                &timeline,
                &room,
                &job_id,
                hide_content,
                row.as_ref(),
                bubble,
                MessageTiming {
                    recorded: timestamp,
                    wave,
                },
            );
            let speaks = matches!(
                row.as_ref(),
                ChatRow::Item { item, .. } if matches!(
                    item.kind,
                    ChatKind::LeaderMessage { .. } | ChatKind::AgentMessage { .. }
                )
            );
            let mut body = div()
                .px(px(3.))
                .when(bubble.first && ix > 0, |el| {
                    el.pt(px((ctx.message_gap() - pad_small).max(0.)))
                })
                .when(bubble.last, |el| el.pb(px(pad_small)))
                .child(drawn);
            if let Some((at, style)) = arrived
                && wave.is_none()
            {
                body = entrance(body, at, style, ctx.theme.backdrop(ctx.theme.colors.base));
            } else if speaks
                && let Some((index, _, _, slide)) = entering
                && slide > 0.
                && row_ix < index
                && index - row_ix <= 7
            {
                body = body.relative().top(px(slide)).child(motion::frames());
            }
            div().w_full().child(ReadingColumn(body)).into_any_element()
        })
        .flex_1()
        .w_full()
        .min_h_0()
        .pt(px(pad + inset))
        .pb(px((pad - pad_small).max(0.)));

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(virtual_list)
            .on_children_prepainted(move |_, window, cx| {
                if list_state.item_count() == 0 {
                    return;
                }
                if (center(&list_state) - inset).abs() > 0.5 {
                    window.request_animation_frame();
                }
                let (offset_y, at_end) = list_scroll_metrics(&list_state);
                let handle_y = px(-offset_y);
                let should_notify = {
                    let mut b = bridge.borrow_mut();
                    b.scroll.set_offset(point(px(0.), handle_y));
                    b.last_handle_y = handle_y;
                    if at_end != b.state_follow_tail && b.last_reported_at_end != Some(at_end) {
                        b.last_reported_at_end = Some(at_end);
                        Some((b.room.clone(), b.job_id.clone(), b.emit.clone()))
                    } else {
                        None
                    }
                };
                if let Some((room, job_id, emit)) = should_notify {
                    window.defer(cx, move |window, cx| {
                        record_scroll_report(room, job_id, offset_y, at_end);
                        emit(ChatEvent::Scrolled, window, cx);
                    });
                }
            })
    }
}

/// Match the synthetic rows in collect_authored_unmasked. The log itself
/// supplies no wall clock, so leave its messages untimed.
fn recorded_times(state: &ChatState) -> HashMap<usize, DateTime<Utc>> {
    let mut times = HashMap::new();
    let mut record = |id: String, at: DateTime<Utc>| {
        if let Some(index) = state.row_index_for_id(&id) {
            times.insert(index, at);
        }
    };
    for job in state.session_turns() {
        let entry = &job.entry;
        record(format!("task-{}", entry.job_id), entry.started);
        for (n, revision) in entry.revisions.iter().enumerate() {
            record(format!("revision-{}-{n}", entry.job_id), revision.at);
        }
    }
    for thread in state.threads() {
        for turn in &thread.turns {
            record(
                format!("turn-{}-{}", thread.id.as_str(), turn.id.0),
                turn.created,
            );
        }
    }
    times
}

/// The scrolling list of rows, rendered as a bounded virtualized viewport. It stays pinned to the
/// end while `follow_tail`, preserves reading position and selection across earlier loads and new
/// arrivals, and shows "Load earlier" at the top and a "New messages" button over the bottom when
/// `new_messages`. Only the newest thinking marker animates; earlier ones are suppressed.
pub fn chat_body(ctx: &ChatCtx, state: &ChatState, scroll: &ScrollHandle) -> AnyElement {
    let theme = ctx.theme;
    let body = ChatBodyList {
        recorded: recorded_times(state),
        room: state.room.clone(),
        job_id: state.job_id.clone(),
        timeline: Arc::clone(state.timeline()),
        hide_content: state.hide_content,
        earlier_history: state.earlier_history,
        follow_tail: state.follow_tail,
        scroll: scroll.clone(),
        theme: theme.clone(),
        fonts: ctx.fonts.clone(),
        usable_width: ctx.usable_width,
        agent_name: ctx.agent_name.to_owned(),
        prompt_name: ctx.prompt_name.map(str::to_owned),
        model: ctx.model.map(str::to_owned),
        tasks: ctx.tasks.clone(),
        frame: ctx.frame.clone(),
        emit: ctx.emit.clone(),
    };
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(body)
        .when(state.new_messages, |el| {
            el.child(
                div()
                    .absolute()
                    .bottom(px(theme.sizes.pad))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        super::button(theme, "chat-new-messages", words::new_messages(), true)
                            .on_click(ctx.click(ChatEvent::ScrollToBottom)),
                    ),
            )
        })
        .into_any_element()
}

/// The text of the header.
pub struct HeaderInfo<'a> {
    pub chair: &'a str,
    pub agent: &'a str,
    pub role: &'a str,
    pub elapsed_secs: u64,
    /// The job can still be stopped.
    pub stoppable: bool,
}

/// The labelled "Hide content" switch.
pub fn hide_content_toggle(ctx: &ChatCtx, on: bool) -> AnyElement {
    let theme = ctx.theme;
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(theme.sizes.icon_gap))
        .text_size(px(theme.sizes.text_small))
        .text_color(hsla(theme.colors.muted))
        .child(words::hide_content())
        .child(
            super::toggle(theme, "chat-hide-content", on)
                .on_click(ctx.click(ChatEvent::ToggleHideContent)),
        )
        .into_any_element()
}

/// The job's task as written, masked when `hide_content`; `None` while its row is not loaded.
fn task_text(state: &ChatState, hide_content: bool) -> Option<String> {
    let timeline = state.timeline();
    let id = format!("task-{}", state.job_id);
    let row = timeline.visible_row(timeline.row_index_for_id(&id)?, hide_content)?;
    let ChatRow::Item { item, .. } = row.as_ref() else {
        return None;
    };
    match &item.kind {
        ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => {
            Some(text.clone())
        }
        _ => None,
    }
}

/// The first line of a task that says something, without heading marks.
fn job_title(task: &str) -> Option<&str> {
    task.lines()
        .map(|line| line.trim_start_matches('#').trim())
        .find(|line| !line.is_empty())
}

/// The "more" button of a chair chat's header and its menu.
#[derive(IntoElement)]
struct ChairMenu {
    theme: Theme,
    font: Font,
    job_id: String,
    /// What "Copy prompt" copies; `None` leaves the item out.
    prompt: Option<String>,
    stoppable: bool,
    hide_content: AnyElement,
    emit: Emit,
}

impl RenderOnce for ChairMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = SharedString::from(format!("chair-menu-{}", self.job_id));
        let state = window.use_keyed_state(key, cx, |_, _| false);
        let open = *state.read(cx);
        let theme = self.theme;
        let c = &theme.colors;
        let radius = theme.radii.button;
        let hover = c.hover;
        let muted = c.muted;

        let toggle = state.clone();
        let button = div()
            .id("chat-chair-options")
            .flex_none()
            .size(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(2.))
            .rounded(px(radius))
            .cursor_pointer()
            .hover(move |style| style.bg(hsla(hover)))
            .tooltip(super::tip(
                words::chair_options().into(),
                Arc::new(theme.clone()),
                self.font,
            ))
            // On mouse down, like the menu's own outside click, so one press cannot reopen it.
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                toggle.update(cx, |value, cx| {
                    *value = !open;
                    cx.notify();
                });
            })
            .children((0..3).map(|_| div().size(px(3.)).rounded_full().bg(hsla(muted))));

        let anchor = div().relative().flex_none().child(button);
        if !open {
            return anchor;
        }

        let close = |state: &Entity<bool>, cx: &mut App| {
            state.update(cx, |value, cx| {
                *value = false;
                cx.notify();
            });
        };
        let item = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(6.))
                .rounded(px(radius))
                .cursor_pointer()
                .hover(move |style| style.bg(hsla(hover)))
                .child(label)
        };

        let outside = state.clone();
        let details = state.clone();
        let emit = self.emit.clone();
        let job_id = self.job_id;
        let mut menu = super::menu_surface(&theme)
            .id("chat-chair-menu")
            .absolute()
            .top(gpui::relative(1.))
            .right_0()
            .mt(px(theme.sizes.tiny))
            .occlude()
            .on_mouse_down_out(move |_, _, cx| close(&outside, cx))
            .child(item("chat-job-details", words::job_details()).on_click(
                move |_, window, cx| {
                    close(&details, cx);
                    let target = LinkTarget::Task { id: job_id.clone() };
                    emit(ChatEvent::Open(target), window, cx);
                },
            ));
        if let Some(prompt) = self.prompt {
            let copied = state.clone();
            menu = menu.child(item("chat-copy-prompt", words::copy_prompt()).on_click(
                move |_, _, cx| {
                    cx.write_clipboard(
                        gpui::ClipboardKind::Standard,
                        ClipboardItem::new_string(prompt.clone()),
                    );
                    close(&copied, cx);
                },
            ));
        }
        menu = menu.child(div().px(px(10.)).py(px(6.)).child(self.hide_content));
        if self.stoppable {
            let stopped = state.clone();
            let emit = self.emit;
            menu = menu.child(item("chat-stop-job", words::stop_job()).on_click(
                move |_, window, cx| {
                    close(&stopped, cx);
                    emit(ChatEvent::StopJob, window, cx);
                },
            ));
        }
        anchor.child(deferred(menu).with_priority(1))
    }
}

/// Back arrow, the job's title, elapsed time and the chair's options menu. Until the task is read
/// the title names the chair, agent and role.
pub fn chat_header(ctx: &ChatCtx, state: &ChatState, info: &HeaderInfo) -> AnyElement {
    let theme = ctx.theme;
    let c = &theme.colors;
    let title = task_text(state, state.hide_content)
        .as_deref()
        .and_then(job_title)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            [info.chair, info.agent, info.role]
                .iter()
                .filter(|part| !part.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · ")
        });
    let menu = ChairMenu {
        theme: theme.clone(),
        font: ctx.fonts.ui.clone(),
        job_id: state.job_id.clone(),
        prompt: (!state.hide_content)
            .then(|| task_text(state, false))
            .flatten(),
        stoppable: info.stoppable,
        hide_content: hide_content_toggle(ctx, state.hide_content),
        emit: ctx.emit.clone(),
    };
    div()
        .w_full()
        .flex_none()
        .min_h(px(36.))
        .flex()
        .items_center()
        .gap(px(8.))
        .px(px(theme.sizes.pad))
        .py(px(4.))
        .border_b_1()
        .border_color(hsla(c.line_soft))
        .child(
            div()
                .id("chat-back")
                .flex_none()
                .px(px(theme.sizes.pad_small))
                .rounded(px(theme.radii.button))
                .cursor_pointer()
                .text_size(px(theme.sizes.text_label))
                .text_color(hsla(c.text))
                .hover(|style| style.bg(hsla(c.hover)))
                .on_click(ctx.click(ChatEvent::Back))
                .child("←"),
        )
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(theme.sizes.text_label * 13. / 14.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(hsla(c.text))
                .child(SharedString::from(title)),
        )
        .child(
            div()
                .flex_none()
                .font(ctx.fonts.mono.clone())
                .text_size(px(theme.sizes.text_small))
                .text_color(hsla(c.faint))
                .child(SharedString::from(format_elapsed(info.elapsed_secs))),
        )
        .child(div().flex_1())
        .child(menu)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_joins_the_reply_without_swallowing_prompts() {
        use Part::*;
        for author in [ChatAuthor::Leader, ChatAuthor::Agent] {
            assert!(Activity.joins(Message(author), author));
            assert!(!Message(author).joins(Activity, author));
            assert!(!Message(author).joins(Message(author), author));
        }
        assert!(!Message(ChatAuthor::Leader).joins(Activity, ChatAuthor::Agent));
        assert!(!Message(ChatAuthor::You).joins(Activity, ChatAuthor::Leader));
        assert!(!Activity.joins(Message(ChatAuthor::You), ChatAuthor::Leader));
    }

    #[test]
    fn activity_starts_a_new_bubble_and_keeps_its_reply() {
        let mut state = ChatState::new("/room", "j1", "chairs");
        state.apply(crate::state::job_read::ReadOutcome {
            items: vec![
                msg("j1", "m0", "first"),
                cmd("j1", "c1", "pwd"),
                msg("j1", "m1", "second"),
                cmd("j1", "c2", "ls"),
                msg("j2", "m2", "other"),
            ],
            ..Default::default()
        });
        let edges = |i| {
            let bubble = Bubble::at(state.timeline(), i, false).unwrap();
            (bubble.first, bubble.last)
        };
        assert_eq!(edges(0), (true, true));
        assert_eq!(edges(1), (true, false));
        assert_eq!(edges(2), (false, true));
        assert_eq!(edges(3), (true, true));
        assert_eq!(edges(4), (true, true));
    }

    #[test]
    fn spectrum_levels_and_sweep_repeat_at_their_own_periods() {
        for (phase, scale) in [(0., 0.22), (0.5, 1.18), (1., 0.22)] {
            let (x, y, w, h) = particle(Effect::Prism, phase, 8.5);
            assert_eq!((x, y, w), (8.5, 0., 4.));
            assert!((h - 12. * scale).abs() < 0.001);
        }
        let c = Theme::default().colors;
        let colors = [c.muted, c.cyan, c.pink];
        assert_eq!(sweep_color(colors, 0., 0.), c.muted);
        assert_eq!(sweep_color(colors, 2.3 / 3., 0.), c.cyan);
        assert_eq!(sweep_color(colors, 0., 2. / 3.), c.pink);
        assert_eq!(sweep_color(colors, 0., 1.), c.muted);
    }

    #[test]
    fn bubble_width_compact_and_wide() {
        let theme = Theme::default();
        assert_eq!(bubble_width(&theme, 400.0), 400.0);
        assert_eq!(bubble_width(&theme, 479.0), 479.0);
        assert_eq!(bubble_width(&theme, 600.0), 480.0);
        assert_eq!(bubble_width(&theme, 2000.0), theme.chat.bubble_max_width);
    }

    #[test]
    fn glyphs_and_labels_cover_every_status() {
        use CommandStatus::*;
        let all = [Requested, Running, Completed, Failed, Denied, Unknown];
        let labels: Vec<_> = all.iter().map(|s| status_label(*s)).collect();
        assert_eq!(
            labels,
            [
                "requested",
                "running",
                "completed",
                "failed",
                "denied",
                "unknown"
            ]
        );
        let mut glyphs: Vec<_> = all.iter().map(|s| status_glyph(*s)).collect();
        glyphs.sort();
        glyphs.dedup();
        assert_eq!(glyphs.len(), all.len());
    }

    #[test]
    fn diff_stat_shows_known_counts() {
        assert_eq!(diff_stat(Some(3), Some(1)), "+3 -1");
        assert_eq!(diff_stat(Some(3), None), "+3");
        assert_eq!(diff_stat(None, None), "");
    }

    #[test]
    fn beat_rises_then_rests() {
        assert_eq!(beat(0.0), (0.0, 1.0));
        assert_eq!(beat(0.3), (-4.0, 1.35));
        assert_eq!(beat(0.65), (0.0, 1.0));
        assert_eq!(beat(0.9), (0.0, 1.0));
    }

    #[test]
    fn bottom_detection() {
        assert!(at_bottom(0.0, 0.0));
        assert!(at_bottom(-100.0, 100.0));
        assert!(at_bottom(-99.0, 100.0));
        assert!(!at_bottom(-50.0, 100.0));
    }

    #[test]
    fn elapsed_format() {
        assert_eq!(format_elapsed(65), "1:05");
        assert_eq!(format_elapsed(3723), "1:02:03");
    }

    fn msg(job_id: &str, id: &str, text: &str) -> ChatItem {
        ChatItem {
            job_id: job_id.into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::AgentMessage {
                text: text.into(),
                final_: false,
            },
        }
    }

    fn cmd(job_id: &str, id: &str, command: &str) -> ChatItem {
        ChatItem {
            job_id: job_id.into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::Command {
                command: command.into(),
                status: CommandStatus::Completed,
                exit_code: Some(0),
                deviation: false,
            },
        }
    }

    fn entries_of(state: &ChatState) -> ViewportEntries<'_> {
        ViewportEntries {
            earlier_history: state.earlier_history,
            timeline: state.timeline(),
        }
    }

    #[test]
    fn newest_appended_message_including_own_prompt_enters() {
        use crate::state::{
            job_read::ReadOutcome,
            leader_chat::{Earlier, LEADER_JOB},
        };

        let prompt = |id: &str| ChatItem {
            kind: ChatKind::LeaderMessage { text: "do".into() },
            ..msg(LEADER_JOB, id, "")
        };
        let with = |state: &ChatState, items: Vec<ChatItem>| {
            let mut next = state.clone();
            next.apply(ReadOutcome {
                items,
                ..Default::default()
            });
            next
        };
        let entering = |old: &ChatState, new: &ChatState, settled: bool, follow: bool| {
            incoming_row(old.timeline(), new.timeline(), settled, follow).map(str::to_owned)
        };

        let empty = ChatState::new("/room", LEADER_JOB, "");
        let old = with(&empty, vec![msg(LEADER_JOB, "m1", "one")]);
        let appended = vec![
            msg(LEADER_JOB, "m2", "two"),
            msg(LEADER_JOB, "m3", "three"),
            cmd(LEADER_JOB, "c1", "ls"),
            prompt("own"),
        ];
        let new = with(&old, appended);
        // The newest of the appended messages, which is the person's own prompt.
        assert_eq!(
            entering(&old, &new, true, true).as_deref(),
            new.timeline().entries().last().map(|e| e.row_id.as_str())
        );
        let later = with(&new, vec![cmd(LEADER_JOB, "c2", "ls")]);
        assert_eq!(entering(&new, &later, true, true), None);
        // History preload, scrollback and a streamed update do not.
        assert_eq!(entering(&empty, &new, true, true), None);
        assert_eq!(entering(&old, &new, false, true), None);
        assert_eq!(entering(&old, &new, true, false), None);
        let streamed = with(&new, vec![msg(LEADER_JOB, "m3", "three and more")]);
        assert_eq!(entering(&new, &streamed, true, true), None);
        let earlier = old.prepend(Earlier {
            items: vec![msg(LEADER_JOB, "m0", "start")],
            before: 0,
        });
        assert_eq!(entering(&old, &earlier, true, true), None);
    }

    #[test]
    fn reconcile_new_arrivals_while_scrolled_up_keeps_reading_position() {
        use crate::state::job_read::ReadOutcome;

        let mut old = ChatState::new("/room", "j1", "chairs");
        old.apply(ReadOutcome {
            items: (0..20)
                .map(|i| msg("j1", &format!("m{i}"), &format!("body {i}")))
                .collect(),
            ..Default::default()
        });
        old.set_scroll(120.0, false);

        let mut new = old.clone();
        new.apply(ReadOutcome {
            items: (20..25)
                .map(|i| msg("j1", &format!("m{i}"), &format!("body {i}")))
                .collect(),
            ..Default::default()
        });

        let plan = reconcile_viewport(entries_of(&old), entries_of(&new), Some((5, 18.0)), false);
        assert_eq!(
            plan.ops,
            vec![ViewportOp::Splice {
                old_range: 20..20,
                new_count: 5,
            }]
        );
        // Existing scroll anchor at (5, 18.0) stays untouched by a tail splice.
        assert_eq!(plan.anchor, None);

        // Streaming update to the last row remeasures only that row.
        let mut streamed = new.clone();
        streamed.apply(ReadOutcome {
            items: vec![msg("j1", "m24", "body 24 extended")],
            ..Default::default()
        });
        let stream_plan = reconcile_viewport(
            entries_of(&new),
            entries_of(&streamed),
            Some((5, 18.0)),
            false,
        );
        assert_eq!(stream_plan.ops, vec![ViewportOp::Remeasure(24..25)]);
        assert_eq!(stream_plan.anchor, None);
    }

    #[test]
    fn reconcile_earlier_load_shifts_anchor_and_preserves_offset() {
        use crate::state::{
            job_read::ReadOutcome,
            leader_chat::{Earlier, LEADER_JOB},
        };

        let mut old = ChatState::new("/room", LEADER_JOB, "");
        old.apply(ReadOutcome {
            items: (10..20)
                .map(|i| msg(LEADER_JOB, &format!("m{i}"), &format!("body {i}")))
                .collect(),
            ..Default::default()
        });
        old.set_scroll(80.0, false);

        let new = old.prepend(Earlier {
            items: (0..10)
                .map(|i| msg(LEADER_JOB, &format!("m{i}"), &format!("body {i}")))
                .collect(),
            before: 0,
        });

        let plan = reconcile_viewport(entries_of(&old), entries_of(&new), Some((2, 14.5)), false);
        assert_eq!(
            plan.ops,
            vec![ViewportOp::Splice {
                old_range: 0..0,
                new_count: 10,
            }]
        );
        assert_eq!(plan.anchor, Some((12, 14.5)));
    }

    #[test]
    fn reconcile_earlier_load_tracks_item_folded_into_summary() {
        use crate::state::{
            job_read::ReadOutcome,
            leader_chat::{Earlier, LEADER_JOB},
        };

        let mut old = ChatState::new("/room", LEADER_JOB, "");
        old.apply(ReadOutcome {
            items: vec![
                cmd(LEADER_JOB, "current", "cargo check"),
                msg(LEADER_JOB, "m1", "done"),
            ],
            ..Default::default()
        });
        old.set_scroll(0.0, false);

        let new = old.prepend(Earlier {
            items: vec![
                msg(LEADER_JOB, "m0", "start"),
                cmd(LEADER_JOB, "previous", "git status"),
            ],
            before: 0,
        });

        // Old: [current, m1]. New: [m0, group:previous(previous, current), m1].
        let plan = reconcile_viewport(entries_of(&old), entries_of(&new), Some((0, 0.0)), false);
        assert_eq!(
            plan.ops,
            vec![ViewportOp::Splice {
                old_range: 0..1,
                new_count: 2,
            }]
        );
        assert_eq!(plan.anchor, Some((1, 0.0)));
    }

    #[test]
    fn reconcile_eviction_and_prepend_truncation_preserve_middle_and_anchor() {
        use crate::state::job_read::ReadOutcome;

        let make_range = |range: Range<usize>| {
            let mut s = ChatState::new("/room", "j1", "chairs");
            s.apply(ReadOutcome {
                items: range
                    .map(|i| msg("j1", &format!("m{i}"), &format!("body {i}")))
                    .collect(),
                ..Default::default()
            });
            s.set_scroll(50.0, false);
            s
        };

        // Front eviction + tail append: m0..m10 -> m3..m13.
        let old = make_range(0..10);
        let new = make_range(3..13);
        let plan = reconcile_viewport(entries_of(&old), entries_of(&new), Some((6, 9.0)), false);
        assert_eq!(
            plan.ops,
            vec![
                ViewportOp::Splice {
                    old_range: 10..10,
                    new_count: 3,
                },
                ViewportOp::Splice {
                    old_range: 0..3,
                    new_count: 0,
                },
            ]
        );
        assert_eq!(plan.anchor, Some((3, 9.0)));

        // When the anchored row itself was evicted, land on the nearest surviving row.
        let evicted_plan =
            reconcile_viewport(entries_of(&old), entries_of(&new), Some((1, 9.0)), false);
        assert_eq!(evicted_plan.anchor, Some((0, 0.0)));

        // Prepend + tail truncation: m5..m15 -> m0..m10.
        let old_window = make_range(5..15);
        let new_window = make_range(0..10);
        let trunc_plan = reconcile_viewport(
            entries_of(&old_window),
            entries_of(&new_window),
            Some((2, 7.0)),
            false,
        );
        assert_eq!(
            trunc_plan.ops,
            vec![
                ViewportOp::Splice {
                    old_range: 5..10,
                    new_count: 0,
                },
                ViewportOp::Splice {
                    old_range: 0..0,
                    new_count: 5,
                },
            ]
        );
        assert_eq!(trunc_plan.anchor, Some((7, 7.0)));
    }

    #[test]
    fn reconcile_toggle_remeasures_only_toggled_row() {
        use crate::state::job_read::ReadOutcome;

        let mut old = ChatState::new("/room", "j1", "chairs");
        old.apply(ReadOutcome {
            items: vec![
                msg("j1", "m0", "start"),
                cmd("j1", "c1", "ls"),
                cmd("j1", "c2", "pwd"),
                msg("j1", "m1", "end"),
            ],
            ..Default::default()
        });
        let mut new = old.clone();
        new.toggle("activity:c1");

        let plan = reconcile_viewport(entries_of(&old), entries_of(&new), Some((0, 4.0)), false);
        assert_eq!(plan.ops, vec![ViewportOp::Remeasure(1..2)]);
        assert_eq!(plan.anchor, None);
    }

    #[test]
    fn reconcile_earlier_history_header_keeps_anchor_on_first_message() {
        use crate::state::job_read::ReadOutcome;

        let mut old = ChatState::new("/room", "j1", "chairs");
        old.apply(ReadOutcome {
            items: (5..10)
                .map(|i| msg("j1", &format!("m{i}"), &format!("body {i}")))
                .collect(),
            gap_before: true,
            ..Default::default()
        });
        let mut new = ChatState::new("/room", "j1", "chairs");
        new.apply(ReadOutcome {
            items: (0..10)
                .map(|i| msg("j1", &format!("m{i}"), &format!("body {i}")))
                .collect(),
            gap_before: true,
            ..Default::default()
        });

        // Index 0 is the "Load earlier" pill; index 1 is m5. Prepending m0..m5 shifts m5 to 6.
        let plan = reconcile_viewport(entries_of(&old), entries_of(&new), Some((0, 0.0)), false);
        assert_eq!(plan.anchor, Some((6, 0.0)));
    }

    #[test]
    fn prose_key_is_invariant_across_prepend_and_append() {
        use crate::state::{
            job_read::ReadOutcome,
            leader_chat::{Earlier, LEADER_JOB},
        };

        let theme = Theme::default();
        let mut state = ChatState::new("/room", LEADER_JOB, "");
        state.apply(ReadOutcome {
            items: vec![msg(LEADER_JOB, "m5", "selected paragraph")],
            ..Default::default()
        });
        let key_initial = prose_key(
            &state.room,
            &state.job_id,
            &state.timeline().entries()[0].row_id,
            &theme,
        );

        let prepended = state.prepend(Earlier {
            items: (0..5)
                .map(|i| msg(LEADER_JOB, &format!("m{i}"), "earlier"))
                .collect(),
            before: 0,
        });
        let ix_after_prepend = prepended.row_index_for_id("m5").unwrap();
        assert_eq!(ix_after_prepend, 5);
        let key_after_prepend = prose_key(
            &prepended.room,
            &prepended.job_id,
            &prepended.timeline().entries()[ix_after_prepend].row_id,
            &theme,
        );

        let mut appended = prepended.clone();
        appended.apply(ReadOutcome {
            items: vec![msg(LEADER_JOB, "m6", "new arrival")],
            ..Default::default()
        });
        let ix_after_append = appended.row_index_for_id("m5").unwrap();
        let key_after_append = prose_key(
            &appended.room,
            &appended.job_id,
            &appended.timeline().entries()[ix_after_append].row_id,
            &theme,
        );

        assert_eq!(key_initial, key_after_prepend);
        assert_eq!(key_initial, key_after_append);
    }

    #[test]
    fn report_scroll_consumes_live_viewport_report_and_falls_back_to_handle() {
        let mut state = ChatState::new("/room", "j-scroll", "chairs");
        let handle = ScrollHandle::new();
        state.follow_tail = true;

        record_scroll_report(state.room.clone(), state.job_id.clone(), 240.0, false);
        report_scroll(&mut state, &handle);
        assert_eq!(state.scroll, 240.0);
        assert!(!state.follow_tail);

        // Consuming the report clears it; a second call falls back to the ScrollHandle.
        state.new_messages = true;
        report_scroll(&mut state, &handle);
        assert_eq!(state.scroll, 0.0);
        assert!(state.follow_tail);
        assert!(!state.new_messages);
    }
}
