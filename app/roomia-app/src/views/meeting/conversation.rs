//! The discussion shared by running meetings and saved conversations. A running meeting adds the
//! person's priority message box under it.
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use chrono::{DateTime, Local, Utc};
use gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, FollowMode, FontWeight, Global,
    InteractiveElement, IntoElement, KeyDownEvent, ListAlignment, ListOffset, ListState,
    MouseButton, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    WeakEntity, Window, div, list, prelude::FluentBuilder, px, relative,
};
use roomia_core::meeting::{
    Actor, Guest, Meeting, Seat, Speaker, Status, Turn, TurnKind,
    events::{Event, EventKind, HandAction},
};
use roomia_i18n::t;

use super::super::{
    RoomiaApp, hsla,
    widgets::{Icon, button, chat, icon, modal_backdrop, modal_card, modal_title},
};
use crate::{
    state::{
        chat::ChatAuthor,
        line_input::{self, LineInput, Outcome},
        memory::thousands,
    },
    theme::{Color, Theme},
};

// A child of this module, so `meeting/mod.rs` does not list it.
#[path = "participants.rs"]
mod participants;

/// Maximum number of discussion rows materialized in the viewport window on initial open.
const INITIAL_WINDOW_ROWS: usize = 200;
/// Number of earlier rows revealed each time the user asks for earlier history.
const EARLIER_WINDOW_STEP: usize = 200;
/// Upper bound on rows kept in the window while automatically following the tail.
const MAX_FOLLOW_WINDOW_ROWS: usize = 400;
/// Extra vertical overdraw rendered above and below the viewport.
const VIEWPORT_OVERDRAW_PX: f32 = 320.0;
/// Initial height hint for unmeasured rows so opening at the tail skips layout of earlier rows.
const ESTIMATED_ROW_HEIGHT_PX: f32 = 72.0;
/// Maximum number of meetings kept in the discussion timeline cache.
const MAX_DISCUSSION_CACHE_ENTRIES: usize = 16;
/// Same-timestamp turn bucket threshold above which matching switches to an indexed lookup.
const TURN_INDEX_THRESHOLD: usize = 32;

/// The person's message box of one meeting.
struct Composer {
    input: LineInput,
    focus: FocusHandle,
    /// A message is being written to the meeting file; the draft is locked meanwhile.
    sending: bool,
    /// The event ID and text of the last attempt, so a retry is not recorded twice.
    attempt: Option<(String, String)>,
    error: Option<String>,
}

/// Message boxes by room and meeting ID, kept while the Planning view is closed.
#[derive(Default)]
struct Composers(HashMap<(PathBuf, String), Composer>);

impl Global for Composers {}

/// The draft text, with a cursor while its box has the keyboard.
#[derive(IntoElement)]
struct Draft {
    before: String,
    after: String,
    focus: FocusHandle,
    placeholder: &'static str,
    ink: Color,
    faint: Color,
}

impl RenderOnce for Draft {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let empty = self.before.is_empty() && self.after.is_empty();
        let (text, color) = if self.focus.is_focused(window) {
            (format!("{}▏{}", self.before, self.after), self.ink)
        } else if empty {
            (self.placeholder.to_owned(), self.faint)
        } else {
            (self.before + &self.after, self.ink)
        };
        div().min_w_0().text_color(hsla(color)).child(text)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiscussionMessage {
    id: usize,
    round: u32,
    speaker: Speaker,
    at: DateTime<Utc>,
    text: SharedString,
    tag: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DiscussionEntry {
    Round(u32),
    Message(DiscussionMessage),
}

fn tag(kind: TurnKind) -> Option<&'static str> {
    Some(match kind {
        TurnKind::Message => return None,
        TurnKind::CheckRequest => t("meeting.chat_check", "Check requested"),
        TurnKind::CommandResult => t("meeting.chat_result", "Command result"),
        TurnKind::HandsReviewed => t("meeting.chat_hands", "Hands reviewed"),
        TurnKind::Decision => t("meeting.chat_decision", "Decision"),
    })
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EventSig {
    sequence: u64,
    id: String,
}

impl EventSig {
    fn of(event: &Event) -> Self {
        Self {
            sequence: event.sequence,
            id: event.id.clone(),
        }
    }

    fn matches(&self, event: &Event) -> bool {
        self.sequence == event.sequence && self.id == event.id
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TurnSig {
    n: u32,
    at: DateTime<Utc>,
}

impl TurnSig {
    fn of(turn: &Turn) -> Self {
        Self {
            n: turn.n,
            at: turn.at,
        }
    }

    fn matches(&self, turn: &Turn) -> bool {
        self.n == turn.n && self.at == turn.at
    }
}

fn sig_matches<S, T>(sig: &Option<S>, item: Option<&T>, eq: impl Fn(&S, &T) -> bool) -> bool {
    match (sig, item) {
        (None, None) => true,
        (Some(sig), Some(item)) => eq(sig, item),
        _ => false,
    }
}

/// Cached, incrementally-updated list of round dividers and messages for one meeting.
#[derive(Clone, Debug)]
struct DiscussionTimeline {
    generation: u64,
    revision: u64,
    entries: Vec<DiscussionEntry>,
    trailing_round_placeholder: bool,
}

#[derive(Clone, Debug)]
struct CachedDiscussion {
    room: PathBuf,
    id: String,
    created: DateTime<Utc>,
    meeting_round: u32,
    event_count: usize,
    first_event: Option<EventSig>,
    last_event: Option<EventSig>,
    turn_count: usize,
    first_turn: Option<TurnSig>,
    last_turn: Option<TurnSig>,
    admitted: HashSet<u8>,
    priority: bool,
    last_message_round: Option<u32>,
    next_message_id: usize,
    max_at: Option<DateTime<Utc>>,
    unmatched_tail_turns: usize,
    timeline: Arc<DiscussionTimeline>,
}

impl CachedDiscussion {
    fn same_identity(&self, room: &Path, meeting: &Meeting) -> bool {
        self.room == room && self.id == meeting.id() && self.created == meeting.created()
    }

    fn exact_match(&self, meeting: &Meeting) -> bool {
        let events = meeting.events();
        let turns = meeting.turns();
        self.meeting_round == meeting.round()
            && self.event_count == events.len()
            && self.turn_count == turns.len()
            && sig_matches(&self.first_event, events.first(), EventSig::matches)
            && sig_matches(&self.last_event, events.last(), EventSig::matches)
            && sig_matches(&self.first_turn, turns.first(), TurnSig::matches)
            && sig_matches(&self.last_turn, turns.last(), TurnSig::matches)
    }

    fn can_extend(&self, meeting: &Meeting) -> bool {
        let events = meeting.events();
        let turns = meeting.turns();
        if events.len() < self.event_count || turns.len() < self.turn_count {
            return false;
        }
        if self.event_count == 0 && self.turn_count == 0 {
            return false;
        }
        if self.event_count > 0 {
            let first_ok = self
                .first_event
                .as_ref()
                .zip(events.first())
                .is_some_and(|(sig, ev)| sig.matches(ev));
            let last_ok = self
                .last_event
                .as_ref()
                .zip(events.get(self.event_count - 1))
                .is_some_and(|(sig, ev)| sig.matches(ev));
            if !first_ok || !last_ok {
                return false;
            }
        }
        if self.turn_count > 0 {
            let first_ok = self
                .first_turn
                .as_ref()
                .zip(turns.first())
                .is_some_and(|(sig, turn)| sig.matches(turn));
            let last_ok = self
                .last_turn
                .as_ref()
                .zip(turns.get(self.turn_count - 1))
                .is_some_and(|(sig, turn)| sig.matches(turn));
            if !first_ok || !last_ok {
                return false;
            }
        }
        if let Some(max_at) = self.max_at {
            let new_events = &events[self.event_count..];
            let new_turns = &turns[self.turn_count..];
            let events_ok = if self.unmatched_tail_turns > 0 {
                new_events.iter().all(|event| event.at > max_at)
            } else {
                new_events.iter().all(|event| event.at >= max_at)
            };
            let turns_ok = new_turns.iter().all(|turn| turn.at >= max_at);
            if !events_ok || !turns_ok {
                return false;
            }
        }
        true
    }

    fn build(room: &Path, meeting: &Meeting) -> (Self, usize) {
        let events = meeting.events();
        let turns = meeting.turns();
        let mut admitted = HashSet::new();
        let mut priority = false;
        let mut last_message_round = None;
        let mut next_message_id = 0;
        let mut max_at = None;
        let mut entries = Vec::new();
        let unmatched_tail_turns = append_discussion_slice(
            events,
            turns,
            &mut admitted,
            &mut priority,
            &mut last_message_round,
            &mut next_message_id,
            &mut max_at,
            &mut entries,
        );
        let trailing_round_placeholder =
            meeting.round() > 0 && last_message_round != Some(meeting.round());
        if trailing_round_placeholder {
            entries.push(DiscussionEntry::Round(meeting.round()));
        }
        let timeline = Arc::new(DiscussionTimeline {
            generation: next_id(),
            revision: next_id(),
            entries,
            trailing_round_placeholder,
        });
        let scanned = events.len() + turns.len();
        (
            Self {
                room: room.to_owned(),
                id: meeting.id().to_owned(),
                created: meeting.created(),
                meeting_round: meeting.round(),
                event_count: events.len(),
                first_event: events.first().map(EventSig::of),
                last_event: events.last().map(EventSig::of),
                turn_count: turns.len(),
                first_turn: turns.first().map(TurnSig::of),
                last_turn: turns.last().map(TurnSig::of),
                admitted,
                priority,
                last_message_round,
                next_message_id,
                max_at,
                unmatched_tail_turns,
                timeline,
            },
            scanned,
        )
    }

    fn extend(&mut self, meeting: &Meeting) -> usize {
        let events = meeting.events();
        let turns = meeting.turns();
        let new_events = &events[self.event_count..];
        let new_turns = &turns[self.turn_count..];
        let timeline = Arc::make_mut(&mut self.timeline);
        if timeline.trailing_round_placeholder {
            timeline.entries.pop();
            timeline.trailing_round_placeholder = false;
        }
        let unmatched = append_discussion_slice(
            new_events,
            new_turns,
            &mut self.admitted,
            &mut self.priority,
            &mut self.last_message_round,
            &mut self.next_message_id,
            &mut self.max_at,
            &mut timeline.entries,
        );
        if !new_events.is_empty() {
            self.unmatched_tail_turns = unmatched;
        } else {
            self.unmatched_tail_turns += unmatched;
        }
        let trailing_round_placeholder =
            meeting.round() > 0 && self.last_message_round != Some(meeting.round());
        if trailing_round_placeholder {
            timeline
                .entries
                .push(DiscussionEntry::Round(meeting.round()));
        }
        timeline.trailing_round_placeholder = trailing_round_placeholder;
        timeline.revision = next_id();

        self.meeting_round = meeting.round();
        self.event_count = events.len();
        self.first_event = events.first().map(EventSig::of);
        self.last_event = events.last().map(EventSig::of);
        self.turn_count = turns.len();
        self.first_turn = turns.first().map(TurnSig::of);
        self.last_turn = turns.last().map(TurnSig::of);
        new_events.len() + new_turns.len()
    }
}

fn speaker_key(speaker: Speaker) -> (u8, u8) {
    match speaker {
        Speaker::Person => (0, 0),
        Speaker::Leader => (1, 0),
        Speaker::Roomia => (2, 0),
        Speaker::Guest(seat) => (3, seat),
    }
}

/// Appends the discussion entries produced by `events` and `turns` in O(E + T), keeping each
/// utterance recorded both as a turn and an event once while interleaving event-only items with
/// legacy turns.
#[allow(clippy::too_many_arguments)]
fn append_discussion_slice(
    events: &[Event],
    turns: &[Turn],
    admitted: &mut HashSet<u8>,
    priority: &mut bool,
    last_message_round: &mut Option<u32>,
    next_message_id: &mut usize,
    max_at: &mut Option<DateTime<Utc>>,
    entries: &mut Vec<DiscussionEntry>,
) -> usize {
    let push_message = |round: u32,
                        speaker: Speaker,
                        at: DateTime<Utc>,
                        text: &str,
                        tag: Option<&'static str>,
                        last_round: &mut Option<u32>,
                        next_id: &mut usize,
                        entries: &mut Vec<DiscussionEntry>| {
        if *last_round != Some(round) {
            *last_round = Some(round);
            entries.push(DiscussionEntry::Round(round));
        }
        let id = *next_id;
        *next_id += 1;
        entries.push(DiscussionEntry::Message(DiscussionMessage {
            id,
            round,
            speaker,
            at,
            text: text.to_owned().into(),
            tag,
        }));
    };

    let mut turn_idx = 0usize;
    let mut bucket_ts: Option<DateTime<Utc>> = None;
    let mut bucket_end = 0usize;
    let mut bucket_map: HashMap<(u32, (u8, u8), &str), VecDeque<usize>> = HashMap::new();

    for event in events {
        *max_at = Some(max_at.map_or(event.at, |cur| cur.max(event.at)));
        let (speaker, text, mut label) = match &event.kind {
            EventKind::Hand { seat, action, .. } => {
                if *action == HandAction::Admit {
                    admitted.insert(*seat);
                } else {
                    admitted.remove(seat);
                }
                continue;
            }
            EventKind::Skip { seat, .. } => {
                admitted.remove(seat);
                continue;
            }
            EventKind::Speaker { speaker, text } => {
                let extra = matches!(speaker, Speaker::Guest(n) if admitted.remove(n));
                (
                    *speaker,
                    text.as_str(),
                    extra.then(|| t("meeting.chat_extra", "Extra turn")),
                )
            }
            EventKind::Priority { text } => {
                *priority = true;
                (
                    Speaker::Person,
                    text.as_str(),
                    Some(t("meeting.chat_priority", "Priority")),
                )
            }
            EventKind::CheckRequest { speaker, command } => {
                (*speaker, command.as_str(), tag(TurnKind::CheckRequest))
            }
            EventKind::CheckResult { output, .. } => (
                Speaker::Leader,
                output.as_str(),
                tag(TurnKind::CommandResult),
            ),
            EventKind::Decision { speaker, text } => {
                (*speaker, text.as_str(), tag(TurnKind::Decision))
            }
            _ => continue,
        };
        if *priority
            && speaker == Speaker::Leader
            && matches!(
                event.kind,
                EventKind::Speaker { .. } | EventKind::Decision { .. }
            )
        {
            *priority = false;
            label = label.or_else(|| Some(t("meeting.chat_noted", "Priority noted")));
        }

        while turn_idx < turns.len() && turns[turn_idx].at < event.at {
            let turn = &turns[turn_idx];
            *max_at = Some(max_at.map_or(turn.at, |cur| cur.max(turn.at)));
            push_message(
                turn.round,
                turn.speaker,
                turn.at,
                &turn.text,
                tag(turn.kind),
                last_message_round,
                next_message_id,
                entries,
            );
            turn_idx += 1;
        }

        if matches!(event.kind, EventKind::Speaker { .. })
            && turn_idx < turns.len()
            && turns[turn_idx].at == event.at
        {
            let first = &turns[turn_idx];
            if first.kind == TurnKind::Message
                && first.round == event.round
                && first.speaker == speaker
                && first.text == text
            {
                *max_at = Some(max_at.map_or(first.at, |cur| cur.max(first.at)));
                turn_idx += 1;
            } else {
                if bucket_ts != Some(event.at) {
                    bucket_ts = Some(event.at);
                    let mut end = turn_idx;
                    while end < turns.len() && turns[end].at == event.at {
                        end += 1;
                    }
                    bucket_end = end;
                    bucket_map.clear();
                    if bucket_end - turn_idx > TURN_INDEX_THRESHOLD {
                        for (offset, turn) in turns[turn_idx..bucket_end].iter().enumerate() {
                            if turn.kind == TurnKind::Message {
                                bucket_map
                                    .entry((
                                        turn.round,
                                        speaker_key(turn.speaker),
                                        turn.text.as_str(),
                                    ))
                                    .or_default()
                                    .push_back(turn_idx + offset);
                            }
                        }
                    }
                }
                let matched_idx = if bucket_map.is_empty() {
                    turns[turn_idx..bucket_end]
                        .iter()
                        .position(|turn| {
                            turn.kind == TurnKind::Message
                                && turn.round == event.round
                                && turn.speaker == speaker
                                && turn.text == text
                        })
                        .map(|offset| turn_idx + offset)
                } else {
                    bucket_map
                        .get_mut(&(event.round, speaker_key(speaker), text))
                        .and_then(|queue| {
                            while queue.front().is_some_and(|&idx| idx < turn_idx) {
                                queue.pop_front();
                            }
                            queue.pop_front()
                        })
                };
                if let Some(matched) = matched_idx {
                    for turn in &turns[turn_idx..matched] {
                        *max_at = Some(max_at.map_or(turn.at, |cur| cur.max(turn.at)));
                        push_message(
                            turn.round,
                            turn.speaker,
                            turn.at,
                            &turn.text,
                            tag(turn.kind),
                            last_message_round,
                            next_message_id,
                            entries,
                        );
                    }
                    let matched_turn = &turns[matched];
                    *max_at = Some(max_at.map_or(matched_turn.at, |cur| cur.max(matched_turn.at)));
                    turn_idx = matched + 1;
                }
            }
        }

        push_message(
            event.round,
            speaker,
            event.at,
            text,
            label,
            last_message_round,
            next_message_id,
            entries,
        );
    }

    let remaining = turns.len().saturating_sub(turn_idx);
    for turn in &turns[turn_idx..] {
        *max_at = Some(max_at.map_or(turn.at, |cur| cur.max(turn.at)));
        push_message(
            turn.round,
            turn.speaker,
            turn.at,
            &turn.text,
            tag(turn.kind),
            last_message_round,
            next_message_id,
            entries,
        );
    }
    remaining
}

#[derive(Default)]
struct DiscussionCache {
    entries: Vec<CachedDiscussion>,
}

impl DiscussionCache {
    fn get_or_update(
        &mut self,
        room: &Path,
        meeting: &Meeting,
    ) -> (Arc<DiscussionTimeline>, usize) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.same_identity(room, meeting))
        {
            let mut entry = self.entries.remove(pos);
            let scanned = if entry.exact_match(meeting) {
                0
            } else if entry.can_extend(meeting) {
                entry.extend(meeting)
            } else {
                let (rebuilt, scanned) = CachedDiscussion::build(room, meeting);
                entry = rebuilt;
                scanned
            };
            let timeline = Arc::clone(&entry.timeline);
            self.entries.push(entry);
            return (timeline, scanned);
        }
        let (entry, scanned) = CachedDiscussion::build(room, meeting);
        let timeline = Arc::clone(&entry.timeline);
        if self.entries.len() >= MAX_DISCUSSION_CACHE_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(entry);
        (timeline, scanned)
    }
}

thread_local! {
    static DISCUSSION_CACHE: RefCell<DiscussionCache> = RefCell::new(DiscussionCache::default());
}

fn discussion_timeline(room: &Path, meeting: &Meeting) -> Arc<DiscussionTimeline> {
    DISCUSSION_CACHE.with(|cache| cache.borrow_mut().get_or_update(room, meeting).0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowSplice {
    old_range: Range<usize>,
    new_count: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct WindowUpdate {
    reset: bool,
    ops: Vec<WindowSplice>,
    anchor: Option<(usize, f32)>,
}

/// Bounded viewport window over a [`DiscussionTimeline`]: opens at the latest position with at
/// most [`INITIAL_WINDOW_ROWS`] entries materialized and reveals earlier rows on demand without
/// losing the reading position.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DiscussionWindow {
    start: usize,
    total: usize,
    follow_tail: bool,
    trailing_placeholder: bool,
}

impl DiscussionWindow {
    fn open(total: usize, trailing_placeholder: bool) -> Self {
        let start = total.saturating_sub(INITIAL_WINDOW_ROWS);
        Self {
            start,
            total,
            follow_tail: true,
            trailing_placeholder,
        }
    }

    fn has_earlier(&self) -> bool {
        self.start > 0
    }

    fn earlier_count(&self) -> usize {
        self.start
    }

    fn visible_entries(&self) -> usize {
        self.total.saturating_sub(self.start)
    }

    fn list_len(&self) -> usize {
        usize::from(self.has_earlier()) + self.visible_entries()
    }

    fn entry_index(&self, list_ix: usize) -> Option<usize> {
        if self.has_earlier() {
            if list_ix == 0 {
                return None;
            }
            let idx = self.start + (list_ix - 1);
            (idx < self.total).then_some(idx)
        } else {
            let idx = self.start + list_ix;
            (idx < self.total).then_some(idx)
        }
    }

    fn show_earlier(&mut self, top: Option<(usize, f32)>) -> WindowUpdate {
        if self.start == 0 {
            return WindowUpdate {
                reset: false,
                ops: Vec::new(),
                anchor: None,
            };
        }
        let old_start = self.start;
        let new_start = old_start.saturating_sub(EARLIER_WINDOW_STEP);
        let added = old_start - new_start;
        let new_has_earlier = new_start > 0;
        self.start = new_start;
        self.follow_tail = false;

        let new_head = usize::from(new_has_earlier) + added;
        let anchor = top.map(|(top_ix, offset)| {
            if top_ix == 0 {
                (new_head, 0.0)
            } else {
                (new_head + (top_ix - 1), offset)
            }
        });
        WindowUpdate {
            reset: false,
            ops: vec![WindowSplice {
                old_range: 0..1,
                new_count: new_head,
            }],
            anchor,
        }
    }

    fn sync(
        &mut self,
        new_total: usize,
        new_trailing_placeholder: bool,
        same_prefix: bool,
    ) -> WindowUpdate {
        let stable_total = self
            .total
            .saturating_sub(usize::from(self.trailing_placeholder));
        if !same_prefix || new_total < stable_total || self.start > stable_total {
            self.start = if self.follow_tail {
                new_total.saturating_sub(INITIAL_WINDOW_ROWS)
            } else {
                self.start
                    .min(new_total.saturating_sub(INITIAL_WINDOW_ROWS))
            };
            self.total = new_total;
            self.trailing_placeholder = new_trailing_placeholder;
            return WindowUpdate {
                reset: true,
                ops: Vec::new(),
                anchor: None,
            };
        }

        let mut ops = Vec::new();
        let old_list_len = self.list_len();
        let tail_start_in_list = usize::from(self.has_earlier()) + (stable_total - self.start);
        let old_tail = tail_start_in_list..old_list_len;
        let new_tail_count = new_total - stable_total;
        if !old_tail.is_empty() || new_tail_count > 0 {
            ops.push(WindowSplice {
                old_range: old_tail,
                new_count: new_tail_count,
            });
        }

        if self.follow_tail && new_total.saturating_sub(self.start) > MAX_FOLLOW_WINDOW_ROWS {
            let old_has_earlier = self.has_earlier();
            let new_start = new_total.saturating_sub(INITIAL_WINDOW_ROWS);
            let dropped = new_start - self.start;
            ops.push(WindowSplice {
                old_range: 0..(usize::from(old_has_earlier) + dropped),
                new_count: 1,
            });
            self.start = new_start;
        }

        self.total = new_total;
        self.trailing_placeholder = new_trailing_placeholder;
        WindowUpdate {
            reset: false,
            ops,
            anchor: None,
        }
    }
}

#[derive(Clone)]
struct ResolvedParticipant {
    name: SharedString,
    role: SharedString,
    agent: Option<(SharedString, SharedString)>,
}

#[derive(Clone)]
struct ParticipantLookup {
    leader: ResolvedParticipant,
    guests: Vec<(u8, ResolvedParticipant)>,
}

impl ParticipantLookup {
    fn new(app: &RoomiaApp, room: &Path, meeting: &Meeting) -> Self {
        let catalog = app.meetings.catalog(room);
        let resolve_agent = |seat: &Seat| -> (SharedString, SharedString) {
            let program = catalog
                .and_then(|c| c.find(&seat.account, seat.model.as_deref()))
                .map_or(seat.account.as_str(), |entry| entry.program.as_str());
            (seat.account.clone().into(), program.to_owned().into())
        };
        let leader_role = t("meeting.setup_leader", "Leader");
        let leader = ResolvedParticipant {
            name: meeting
                .leader()
                .map_or(leader_role, |seat| seat.account.as_str())
                .to_owned()
                .into(),
            role: leader_role.into(),
            agent: meeting.leader().map(resolve_agent),
        };
        let guests = meeting
            .setup()
            .guests
            .iter()
            .map(|guest| {
                (
                    guest.seat,
                    ResolvedParticipant {
                        name: guest.runs_on.account.clone().into(),
                        role: guest.role.clone().into(),
                        agent: Some(resolve_agent(&guest.runs_on)),
                    },
                )
            })
            .collect();
        Self { leader, guests }
    }

    fn get(&self, speaker: Speaker) -> Option<&ResolvedParticipant> {
        match speaker {
            Speaker::Leader => Some(&self.leader),
            Speaker::Guest(n) => self
                .guests
                .iter()
                .find(|(seat, _)| *seat == n)
                .map(|(_, person)| person),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ThemeMetrics {
    text_size: f32,
}

impl ThemeMetrics {
    fn of(theme: &Theme) -> Self {
        Self {
            text_size: theme.sizes.text,
        }
    }
}

fn list_at_end(list: &ListState) -> bool {
    let count = list.item_count();
    if count == 0 || list.is_following_tail() {
        return true;
    }
    match list.is_scrolled_to_end() {
        Some(end) => end,
        None => {
            let viewport = list.viewport_bounds();
            if viewport.size.height <= px(0.) {
                let offset_y = (-f32::from(list.scroll_px_offset_for_scrollbar().y)).max(0.0);
                let max_y = f32::from(list.max_offset_for_scrollbar().y).max(0.0);
                chat::at_bottom(-offset_y, max_y)
            } else {
                match list.bounds_for_item(count - 1) {
                    Some(last_bounds) => {
                        last_bounds.bottom() <= viewport.bottom() + px(chat::BOTTOM_SLACK)
                    }
                    None => false,
                }
            }
        }
    }
}

struct DiscussionViewport {
    list: ListState,
    window: DiscussionWindow,
    synced_generation: u64,
    synced_revision: u64,
    theme_metrics: ThemeMetrics,
}

impl DiscussionViewport {
    fn new(timeline: &DiscussionTimeline, theme: &Theme, weak: WeakEntity<Self>) -> Self {
        let window =
            DiscussionWindow::open(timeline.entries.len(), timeline.trailing_round_placeholder);
        let list = ListState::new(
            window.list_len(),
            ListAlignment::Top,
            px(VIEWPORT_OVERDRAW_PX),
        )
        .with_uniform_item_height(px(ESTIMATED_ROW_HEIGHT_PX));
        if window.follow_tail {
            list.set_follow_mode(FollowMode::Tail);
        }

        let defer_scheduled = Rc::new(Cell::new(false));
        let list_for_scroll = list.clone();
        list.set_scroll_handler(move |_, window, cx| {
            // Never borrow `list` synchronously inside `scroll_handler`.
            if defer_scheduled.replace(true) {
                return;
            }
            let list = list_for_scroll.clone();
            let weak = weak.clone();
            let flag = defer_scheduled.clone();
            window.defer(cx, move |_, cx| {
                flag.set(false);
                let at_end = list_at_end(&list);
                let _ = weak.update(cx, |vp, _| {
                    vp.window.follow_tail = at_end;
                    if at_end && !vp.list.is_following_tail() {
                        vp.list.set_follow_mode(FollowMode::Tail);
                    }
                });
            });
        });

        Self {
            list,
            window,
            synced_generation: timeline.generation,
            synced_revision: timeline.revision,
            theme_metrics: ThemeMetrics::of(theme),
        }
    }

    fn apply_update(&mut self, update: WindowUpdate) {
        if update.reset {
            self.list
                .reset_with_uniform_height(self.window.list_len(), px(ESTIMATED_ROW_HEIGHT_PX));
            if self.window.follow_tail {
                self.list.set_follow_mode(FollowMode::Tail);
            } else {
                self.list.set_follow_mode(FollowMode::Normal);
            }
            return;
        }
        for op in update.ops {
            self.list.splice(op.old_range, op.new_count);
        }
        if !self.window.follow_tail {
            self.list.set_follow_mode(FollowMode::Normal);
            if let Some((item_ix, offset_px)) = update.anchor {
                self.list.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item: px(offset_px.max(0.0)),
                });
            }
        } else if !self.list.is_following_tail() {
            self.list.set_follow_mode(FollowMode::Tail);
        }
    }

    fn sync(&mut self, timeline: &DiscussionTimeline, theme: &Theme) {
        if timeline.revision != self.synced_revision {
            let same_prefix = timeline.generation == self.synced_generation;
            let update = self.window.sync(
                timeline.entries.len(),
                timeline.trailing_round_placeholder,
                same_prefix,
            );
            self.apply_update(update);
            self.synced_generation = timeline.generation;
            self.synced_revision = timeline.revision;
        }
        let metrics = ThemeMetrics::of(theme);
        if metrics != self.theme_metrics {
            self.list.remeasure();
            self.theme_metrics = metrics;
        }
    }

    fn show_earlier(&mut self) {
        let len = self.window.list_len();
        let top = if len > 0 {
            let top = self.list.logical_scroll_top();
            (top.item_ix < len).then_some((top.item_ix, f32::from(top.offset_in_item)))
        } else {
            None
        };
        let update = self.window.show_earlier(top);
        self.apply_update(update);
    }
}

#[derive(IntoElement)]
struct DiscussionList {
    room: PathBuf,
    meeting_id: String,
    timeline: Arc<DiscussionTimeline>,
    participants: Arc<ParticipantLookup>,
    theme: Arc<Theme>,
    app: Entity<RoomiaApp>,
}

impl RenderOnce for DiscussionList {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = SharedString::from(format!(
            "discussion-{}-{}",
            self.room.display(),
            self.meeting_id
        ));
        let viewport = window.use_keyed_state(key, cx, |_, cx| {
            let weak = cx.entity().downgrade();
            DiscussionViewport::new(&self.timeline, &self.theme, weak)
        });
        let (list_state, window_snapshot) = viewport.update(cx, |vp, _| {
            vp.sync(&self.timeline, &self.theme);
            (vp.list.clone(), vp.window.clone())
        });

        let room = self.room;
        let meeting_id = self.meeting_id;
        let timeline = self.timeline;
        let participants = self.participants;
        let theme = self.theme;
        let app = self.app;
        let vp_for_earlier = viewport.clone();

        list(list_state, move |ix, _, _| {
            if window_snapshot.has_earlier() && ix == 0 {
                let c = &theme.colors;
                let remaining = thousands(window_snapshot.earlier_count() as u64);
                let label = t("meeting.chat_show_earlier", "Show earlier ({count})")
                    .replace("{count}", &remaining);
                let vp = vp_for_earlier.clone();
                let app = app.clone();
                let pill = div().w_full().flex().justify_center().child(
                    div()
                        .id("meeting-show-earlier")
                        .px(px(theme.sizes.pad))
                        .py(px(theme.sizes.tiny))
                        .rounded(px(theme.radii.pill))
                        .cursor_pointer()
                        .text_size(px(theme.sizes.text_small))
                        .text_color(hsla(c.muted))
                        .border_1()
                        .border_color(hsla(c.line))
                        .hover(|style| style.bg(hsla(c.hover)))
                        .on_click(move |_, _, cx| {
                            vp.update(cx, |vp, _| vp.show_earlier());
                            app.update(cx, |_, cx| cx.notify());
                        })
                        .child(label),
                );
                return div()
                    .w_full()
                    .child(Column(div().px(px(3.)).pb(px(12.)).child(pill)))
                    .into_any_element();
            }

            let Some(entry_ix) = window_snapshot.entry_index(ix) else {
                return div().into_any_element();
            };
            let Some(entry) = timeline.entries.get(entry_ix) else {
                return div().into_any_element();
            };
            let row = match entry {
                DiscussionEntry::Round(round) => round_rule(&theme, *round),
                DiscussionEntry::Message(message) => {
                    render_discussion_row(&theme, &participants, &room, &meeting_id, message, &app)
                }
            };
            div()
                .w_full()
                .child(Column(div().px(px(3.)).pb(px(12.)).child(row)))
                .into_any_element()
        })
        .flex_1()
        .w_full()
        .min_h_0()
        .pt(px(14.))
        .pb(px(2.))
    }
}

fn render_discussion_row(
    theme: &Theme,
    participants: &ParticipantLookup,
    room: &Path,
    meeting_id: &str,
    message: &DiscussionMessage,
    app: &Entity<RoomiaApp>,
) -> Div {
    let c = &theme.colors;
    let speaker = message.speaker;
    let author = match speaker {
        Speaker::Person => ChatAuthor::You,
        Speaker::Roomia => ChatAuthor::Roomia,
        Speaker::Leader => ChatAuthor::Leader,
        Speaker::Guest(_) => ChatAuthor::Agent,
    };
    let person = participants.get(speaker);
    let agent = person
        .and_then(|p| p.agent.as_ref())
        .map(|(account, program)| (account.as_ref(), program.as_ref()));
    let badge = if speaker == Speaker::Person {
        div()
            .flex_none()
            .size(px(29.))
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(c.wash))
            .rounded_full()
            .child(icon(Icon::Person, 21., c.highlight))
            .into_any_element()
    } else {
        chat::avatar(theme, author, agent, 29., 21.)
    };
    let mut sender = div()
        .flex()
        .items_center()
        .flex_wrap()
        .min_h(px(25.))
        .gap(px(9.))
        .text_size(px(14.))
        .text_color(hsla(c.text));
    let name = div().font_weight(FontWeight::BOLD);
    if let Some(person) = person {
        let target = (room.to_owned(), meeting_id.to_owned(), speaker);
        let app = app.clone();
        sender = sender.child(
            div()
                .id(("meeting-role", message.id))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(9.))
                .cursor_pointer()
                .hover(|style| style.underline())
                .child(name.child(person.name.clone()))
                .child(
                    div()
                        .py(px(2.))
                        .text_color(hsla(c.cyan))
                        .text_size(px(12.))
                        .child(person.role.clone()),
                )
                .on_click(move |_, _, cx| {
                    let target = target.clone();
                    app.update(cx, |this, cx| {
                        this.meetings.role = Some(target);
                        cx.notify();
                    });
                }),
        );
    } else {
        let label = match speaker {
            Speaker::Person => t("leader_chat.you", "You").to_owned(),
            Speaker::Guest(n) => {
                t("meeting.setup_guest_default_role", "Guest {n}").replace("{n}", &n.to_string())
            }
            _ => "roomia".to_owned(),
        };
        sender = sender.child(name.child(label));
    }
    sender = sender
        .when_some(message.tag, |el, label| {
            el.child(
                div()
                    .text_size(px(12.))
                    .text_color(hsla(c.teal))
                    .child(label),
            )
        })
        .child(
            div()
                .text_size(px(11.5))
                .text_color(hsla(c.faint))
                .child(message.at.with_timezone(&Local).format("%H:%M").to_string()),
        );
    let size = theme.sizes.text * if speaker == Speaker::Roomia { 0.95 } else { 1. };
    let body = div()
        .min_w_0()
        .text_size(px(size))
        .line_height(px(size * 1.58))
        .text_color(hsla(c.ink))
        .when(speaker == Speaker::Person, |el| {
            el.self_start()
                .max_w_full()
                .px(px(15.))
                .py(px(10.))
                .bg(hsla(c.wash))
                .rounded(px(9.))
                .rounded_tl(px(3.))
        })
        .when(speaker == Speaker::Roomia, |el| {
            el.px(px(14.))
                .py(px(9.))
                .bg(hsla(c.quiet))
                .rounded(px(9.))
                .text_color(hsla(c.muted))
        })
        .child(message.text.clone());
    chat::message_row(badge, sender, body, 11., 4.).flex_none()
}

#[derive(IntoElement)]
struct Column(Div);

impl RenderOnce for Column {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        let width = (f32::from(window.viewport_size().width) * 0.62).clamp(660., 960.);
        self.0.w(relative(0.96)).max_w(px(width)).mx_auto()
    }
}

fn round_rule(theme: &Theme, round: u32) -> Div {
    let c = &theme.colors;
    div()
        .flex_none()
        .flex()
        .items_center()
        .mt(px(4.))
        .gap(px(10.))
        .text_color(hsla(c.highlight))
        .text_size(px(12.))
        .child(t("meeting.round", "Round {n}").replace("{n}", &round.to_string()))
        .child(div().flex_1().h(px(1.)).bg(hsla(c.line)))
}

struct Participant<'a> {
    name: &'a str,
    role: &'a str,
    seat: Option<&'a Seat>,
    guest: Option<&'a Guest>,
}

fn ensure_composer(key: &(PathBuf, String), cx: &mut Context<RoomiaApp>) {
    let exists = cx
        .try_global::<Composers>()
        .is_some_and(|composers| composers.0.contains_key(key));
    if !exists {
        let composer = Composer {
            input: LineInput::default(),
            focus: cx.focus_handle(),
            sending: false,
            attempt: None,
            error: None,
        };
        cx.default_global::<Composers>()
            .0
            .insert(key.clone(), composer);
    }
}

fn participant(meeting: &Meeting, speaker: Speaker) -> Option<Participant<'_>> {
    match speaker {
        Speaker::Leader => {
            let role = t("meeting.setup_leader", "Leader");
            Some(Participant {
                name: meeting.leader().map_or(role, |s| &s.account),
                role,
                seat: meeting.leader(),
                guest: None,
            })
        }
        Speaker::Guest(n) => {
            let guest = meeting.setup().guests.iter().find(|g| g.seat == n)?;
            Some(Participant {
                name: &guest.runs_on.account,
                role: &guest.role,
                seat: Some(&guest.runs_on),
                guest: Some(guest),
            })
        }
        _ => None,
    }
}

impl RoomiaApp {
    pub(super) fn planning_conversation(
        &self,
        room: &Path,
        meeting: &Meeting,
        title: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &self.theme.colors;
        let timeline = discussion_timeline(room, meeting);
        let participants = Arc::new(ParticipantLookup::new(self, room, meeting));
        let discussion_list = DiscussionList {
            room: room.to_owned(),
            meeting_id: meeting.id().to_owned(),
            timeline,
            participants,
            theme: Arc::clone(&self.theme),
            app: cx.entity(),
        };
        let mut pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .min_h(px(36.))
                    .py(px(4.))
                    .border_b_1()
                    .border_color(hsla(c.line))
                    .text_color(hsla(c.text))
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title.to_owned()),
                    ),
            )
            .child(discussion_list);
        if meeting.status() == Status::Running {
            pane = pane.child(self.meeting_composer(room, meeting, cx));
        }
        if let Some((path, id, speaker)) = &self.meetings.role
            && path == room
            && id == meeting.id()
            && let Some(person) = participant(meeting, *speaker)
        {
            pane = pane.child(self.role_dialog(meeting, *speaker, person, cx));
        }
        pane.into_any_element()
    }

    fn meeting_composer(&self, room: &Path, meeting: &Meeting, cx: &mut Context<Self>) -> Column {
        let key = (room.to_owned(), meeting.id().to_owned());
        ensure_composer(&key, cx);
        let composer = &cx.global::<Composers>().0[&key];
        let (before, after) = composer.input.split();
        let blank = composer.input.text().trim().is_empty();
        let sending = composer.sending;
        let error = composer.error.clone();
        let focus = composer.focus.clone();
        let theme = &self.theme;
        let c = &theme.colors;
        let placeholder = if meeting.person_joined() {
            t("meeting.composer_placeholder", "Message the meeting…")
        } else {
            t("meeting.composer_join", "Send a message to join…")
        };
        let label = if sending {
            t("meeting.composer_sending", "Sending…")
        } else {
            t("meeting.composer_send", "Send")
        };
        let send_key = key.clone();
        let click_focus = focus.clone();
        let send = button(theme, "meeting-send", label, !blank && !sending).on_click(cx.listener(
            move |this, _, _, cx| {
                this.send_priority(&send_key, cx);
            },
        ));
        let field = div()
            .id("meeting-composer")
            .track_focus(&focus)
            .flex()
            .flex_col()
            .gap(px(6.))
            .my(px(8.))
            .p(px(10.))
            .bg(hsla(c.raised))
            .border_1()
            .border_color(hsla(c.line))
            .focus(|style| style.border_color(hsla(c.accent_2)))
            .rounded(px(9.))
            .cursor_text()
            .child(Draft {
                before,
                after,
                focus: focus.clone(),
                placeholder,
                ink: c.ink,
                faint: c.faint,
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .child(icon(Icon::Person, 13., c.muted))
                    .child(t("leader_chat.you", "You"))
                    .child(
                        div()
                            .text_color(hsla(c.faint))
                            .child(t("meeting.chat_priority", "Priority")),
                    )
                    .child(div().flex_1())
                    .child(send),
            )
            .when_some(error, |el, error| {
                el.child(
                    div()
                        .text_size(px(12.))
                        .text_color(hsla(c.bad))
                        .child(error),
                )
            })
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                click_focus.focus(window, cx);
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.composer_key(&key, event, cx);
            }));
        Column(div().flex_none().child(field))
    }

    fn composer_key(
        &mut self,
        key: &(PathBuf, String),
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let m = &event.keystroke.modifiers;
        let name = event.keystroke.key.as_str();
        let paste = (m.control || m.platform) && name == "v";
        // Escape and the other shortcuts stay with the app.
        if name == "escape" || ((m.control || m.platform) && !paste) {
            return;
        }
        let pasted = paste
            .then(|| cx.read_from_clipboard().and_then(|item| item.text()))
            .flatten();
        cx.stop_propagation();
        let Some(composer) = cx.default_global::<Composers>().0.get_mut(key) else {
            return;
        };
        if composer.sending {
            return;
        }
        if paste {
            for ch in pasted.unwrap_or_default().chars() {
                let ch = match ch {
                    '\n' | '\r' | '\t' => ' ',
                    ch if ch.is_control() => continue,
                    ch => ch,
                };
                let mut buffer = [0u8; 4];
                let text = ch.encode_utf8(&mut buffer);
                composer.input.key(text, Some(text));
            }
        } else {
            let typed =
                line_input::typed(event.keystroke.key_char.as_deref(), m.control, m.platform);
            if composer.input.key(name, typed) == Outcome::Submit {
                self.send_priority(key, cx);
                return;
            }
        }
        cx.notify();
    }

    /// Writes the draft as a priority message. The draft is cleared only once it is saved.
    fn send_priority(&mut self, key: &(PathBuf, String), cx: &mut Context<Self>) {
        let Some(composer) = cx.default_global::<Composers>().0.get_mut(key) else {
            return;
        };
        let text = composer.input.text().trim().to_owned();
        if composer.sending || text.is_empty() {
            return;
        }
        let event = match &composer.attempt {
            Some((id, attempted)) if *attempted == text => id.clone(),
            _ => format!("priority-{}", Utc::now().timestamp_micros()),
        };
        composer.attempt = Some((event.clone(), text.clone()));
        composer.sending = true;
        composer.error = None;
        self.change_meeting(key, true, cx, move |meeting, now| {
            meeting.record_priority_input(Actor::Person, &event, &text, now)?;
            Ok(())
        });
    }

    /// Seats the person in the meeting, or unseats them.
    fn seat_person(&mut self, key: &(PathBuf, String), join: bool, cx: &mut Context<Self>) {
        ensure_composer(key, cx);
        self.change_meeting(key, false, cx, move |meeting, _| {
            if join {
                meeting.join_person(Actor::Person)?;
            } else {
                meeting.leave_person(Actor::Person)?;
            }
            Ok(())
        });
    }

    /// Saves `change` in the background, so the meeting goes on meanwhile. A failure shows in the
    /// message box. `sends_draft` says the change is the draft's message.
    fn change_meeting(
        &mut self,
        key: &(PathBuf, String),
        sends_draft: bool,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Meeting, DateTime<Utc>) -> anyhow::Result<()> + Send + 'static,
    ) {
        let key = key.clone();
        let (room, id) = key.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let now = Utc::now();
                    Meeting::update(&room, &id, now, |meeting| change(meeting, now))
                        .map(drop)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let saved = result.is_ok();
                if let Some(composer) = cx.default_global::<Composers>().0.get_mut(&key) {
                    if sends_draft {
                        composer.sending = false;
                        if saved {
                            composer.input = LineInput::default();
                            composer.attempt = None;
                        }
                    }
                    composer.error = result.err();
                }
                if saved {
                    this.refresh_planning(&key.0, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn role_dialog(
        &self,
        meeting: &Meeting,
        speaker: Speaker,
        person: Participant<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let (subtitle, brief) = if let Some(guest) = person.guest {
            let leader = meeting
                .leader()
                .map_or(t("meeting.setup_leader", "Leader"), |s| s.account.as_str());
            (
                t(
                    "meeting.chat_instructions",
                    "Instructions from {leader} · before the first turn",
                )
                .replace("{leader}", leader),
                guest.instructions.as_str(),
            )
        } else {
            (
                t("meeting.chat_chair", "Meeting chair").to_owned(),
                t(
                    "meeting.chat_brief",
                    "Chair every round. Hear each guest, decide on raised hands together and run any requested commands.",
                ),
            )
        };
        let mut card = modal_card(theme, 420.)
            .max_w(relative(0.7))
            .max_h(relative(0.9))
            .gap(px(8.))
            .bg(hsla(c.raised))
            .id("meeting-role-card")
            .overflow_y_scroll()
            .text_size(px(12.))
            .line_height(px(18.))
            .child(modal_title(
                theme,
                format!("{} · {}", person.name, person.role),
            ))
            .child(subtitle)
            .child(
                div()
                    .text_color(hsla(c.text))
                    .text_size(px(14.))
                    .line_height(px(21.))
                    .child(brief.to_owned()),
            );
        if let Some(seat) = person.seat {
            let model = seat
                .model
                .as_deref()
                .unwrap_or(t("meeting.setup_default_model", "Default"));
            let effort = seat
                .effort
                .map_or(t("meeting.setup_default_effort", "Default"), |e| e.name());
            let mut info = t("meeting.chat_model", "{model} · {effort} effort")
                .replace("{model}", model)
                .replace("{effort}", effort);
            if let Some(usage) = super::spending::usage(meeting)
                .of(speaker)
                .and_then(|s| s.exact())
            {
                let count = usage.input_tokens.saturating_add(usage.output_tokens);
                let tokens = if count == 1 {
                    t("meeting.chat_tokens_one", "{count} token")
                } else {
                    t("meeting.chat_tokens_many", "{count} tokens")
                };
                info.push_str(" · ");
                info.push_str(&tokens.replace("{count}", &count.to_string()));
            }
            card = card.child(info);
        }
        if person.guest.is_some() {
            card = card.child(t(
                "meeting.chat_commands",
                "Only the leader can run commands or tests.",
            ));
        }
        let close = button(
            theme,
            "meeting-role-close",
            t("meeting.chat_close", "Close"),
            false,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.meetings.role = None;
            cx.notify();
        }));
        modal_backdrop(theme, "meeting-role-backdrop")
            .bg(hsla(c.scrim))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.meetings.role = None;
                    cx.notify();
                    cx.stop_propagation();
                }),
            )
            .child(
                card.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(close),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::meeting::{NewTurn, Setup, hands::HandDecision};

    use super::*;

    fn seat(account: &str) -> Seat {
        Seat {
            account: account.into(),
            model: None,
            effort: None,
        }
    }

    fn guest(number: u8) -> Guest {
        Guest {
            seat: number,
            runs_on: seat("codex"),
            role: format!("Role {number}"),
            instructions: String::new(),
            can_edit: false,
        }
    }

    fn say(meeting: &mut Meeting, id: &str, speaker: Speaker, text: &str, at: DateTime<Utc>) {
        meeting
            .speak(
                id,
                NewTurn {
                    speaker,
                    kind: TurnKind::Message,
                    text: text.into(),
                    job: None,
                    edited: false,
                },
                at,
            )
            .unwrap();
    }

    #[test]
    fn long_discussion_opens_at_relevant_position_with_bounded_window() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        let base_time = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let created = Meeting::create(room, "Long", "Bounded discussion", base_time).unwrap();
        let id = created.id().to_owned();

        let (meeting, ()) = Meeting::update(room, &id, base_time, |m| {
            m.set_leader(seat("claude"))?;
            m.set_setup(Setup {
                guests: vec![guest(1), guest(2), guest(3)],
                ..Setup::default()
            })?;
            m.start(Actor::Person, base_time)?;

            let mut t = base_time;
            for round in 1..=650u32 {
                if round > 1 {
                    m.open_round(Actor::Leader, round, t)?;
                }
                t += TimeDelta::seconds(1);
                say(m, &format!("r{round}-l"), Speaker::Leader, "Open", t);
                if round % 50 == 0 {
                    t += TimeDelta::seconds(1);
                    m.record_priority_input(
                        Actor::Person,
                        &format!("r{round}-p"),
                        "Priority check",
                        t,
                    )?;
                    t += TimeDelta::seconds(1);
                    say(m, &format!("r{round}-l2"), Speaker::Leader, "Noted", t);
                }
                for g in 1..=3u8 {
                    t += TimeDelta::seconds(1);
                    say(
                        m,
                        &format!("r{round}-g{g}"),
                        Speaker::Guest(g),
                        &format!("Turn r{round}-g{g}"),
                        t,
                    );
                }
                if round % 100 == 0 {
                    t += TimeDelta::seconds(1);
                    m.raise_hand(&format!("r{round}-h1"), 1, "More detail", t)?;
                    m.decide_hands(
                        Actor::Leader,
                        &format!("r{round}-hd"),
                        &[HandDecision {
                            seat: 1,
                            action: HandAction::Admit,
                            note: String::new(),
                        }],
                        t,
                    )?;
                    t += TimeDelta::seconds(1);
                    say(m, &format!("r{round}-extra"), Speaker::Guest(1), "Extra", t);
                }
            }
            // Start round 651 without a message yet so a trailing round header is emitted.
            t += TimeDelta::seconds(1);
            m.open_round(Actor::Leader, 651, t)?;
            Ok(())
        })
        .unwrap();

        assert!(meeting.events().len() >= 2_600);

        let mut cache = DiscussionCache::default();
        let (timeline, scanned_first) = cache.get_or_update(room, &meeting);
        assert_eq!(
            scanned_first,
            meeting.events().len() + meeting.turns().len()
        );
        assert!(timeline.entries.len() > 3_000);
        assert!(timeline.trailing_round_placeholder);
        assert_eq!(timeline.entries.last(), Some(&DiscussionEntry::Round(651)));

        // Re-reading the unchanged meeting scans zero events.
        let (timeline_again, scanned_again) = cache.get_or_update(room, &meeting);
        assert_eq!(scanned_again, 0);
        assert_eq!(timeline_again.revision, timeline.revision);

        // Opening the discussion starts at the tail with a bounded initial window.
        let mut window =
            DiscussionWindow::open(timeline.entries.len(), timeline.trailing_round_placeholder);
        assert!(window.follow_tail);
        assert!(window.has_earlier());
        assert_eq!(window.visible_entries(), INITIAL_WINDOW_ROWS);
        assert_eq!(window.list_len(), 1 + INITIAL_WINDOW_ROWS);
        assert_eq!(window.entry_index(0), None);
        assert_eq!(window.entry_index(1), Some(window.start));
        assert_eq!(
            window.entry_index(window.list_len() - 1),
            Some(timeline.entries.len() - 1)
        );

        // Revealing earlier history expands backward in bounded steps and preserves reading anchor.
        let anchored_entry = window.entry_index(5).unwrap();
        let earlier_update = window.show_earlier(Some((5, 14.5)));
        assert!(!window.follow_tail);
        assert!(!earlier_update.reset);
        let (new_top_ix, new_offset) = earlier_update.anchor.unwrap();
        assert_eq!(new_offset, 14.5);
        assert_eq!(window.entry_index(new_top_ix), Some(anchored_entry));
        assert_eq!(
            window.visible_entries(),
            INITIAL_WINDOW_ROWS + EARLIER_WINDOW_STEP
        );

        // Appending new messages scans only the delta and keeps the same prefix generation.
        let later = base_time + TimeDelta::seconds(30_000);
        let (updated, ()) = Meeting::update(room, &id, later, |m| {
            say(m, "r651-l", Speaker::Leader, "Round 651 open", later);
            say(m, "r651-g1", Speaker::Guest(1), "Round 651 guest 1", later);
            Ok(())
        })
        .unwrap();

        let (timeline2, scanned_delta) = cache.get_or_update(room, &updated);
        assert_eq!(scanned_delta, 4); // 2 new events + 2 new turns
        assert_eq!(timeline2.generation, timeline.generation);
        assert!(!timeline2.trailing_round_placeholder);
        assert_eq!(timeline2.entries.len(), timeline.entries.len() + 2);
        // Verify incremental result matches a fresh full rebuild byte-for-byte.
        let (rebuilt, _) = CachedDiscussion::build(room, &updated);
        assert_eq!(timeline2.entries, rebuilt.timeline.entries);

        // Syncing a scrolled-up window appends only at the tail and keeps `start` untouched.
        let saved_start = window.start;
        let sync_scrolled = window.sync(
            timeline2.entries.len(),
            timeline2.trailing_round_placeholder,
            true,
        );
        assert!(!sync_scrolled.reset);
        assert_eq!(window.start, saved_start);
        assert_eq!(sync_scrolled.ops.len(), 1);

        // Syncing a tail-following window past MAX_FOLLOW_WINDOW_ROWS trims the front to stay bounded.
        let mut live_window =
            DiscussionWindow::open(timeline.entries.len(), timeline.trailing_round_placeholder);
        let sync_trimmed =
            live_window.sync(timeline.entries.len() + MAX_FOLLOW_WINDOW_ROWS, false, true);
        assert!(!sync_trimmed.reset);
        assert_eq!(sync_trimmed.ops.len(), 2);
        assert_eq!(live_window.visible_entries(), INITIAL_WINDOW_ROWS);

        // Stepping all the way back removes the "Show earlier" control cleanly.
        while window.has_earlier() {
            let first_visible = window.entry_index(1).unwrap();
            let step = window.show_earlier(Some((1, 0.0)));
            let (anchored_ix, _) = step.anchor.unwrap();
            assert_eq!(window.entry_index(anchored_ix), Some(first_visible));
        }
        assert_eq!(window.start, 0);
        assert_eq!(window.list_len(), timeline2.entries.len());
        assert_eq!(window.entry_index(0), Some(0));
    }
}
