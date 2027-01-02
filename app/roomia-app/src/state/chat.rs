//! Data behind the chair chat view: the items of one job's session, scroll and follow state,
//! expanded rows, grouping for display, the one-line activity of a chair tile and the balloon
//! messages. Plain data with no GPUI types.
// The balloon messages and `scrolled_up` are used by the chair tiles, which land in a later job.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, hash_map::DefaultHasher},
    fmt,
    hash::{Hash, Hasher},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use roomia_core::{
    chat::{ChatItem, ChatKind, CommandStatus, FileOp, PromptProvenance},
    thread::{Author, Thread, Turn},
    view::{HistoryEntry, PromptPartView},
};

use super::{
    job_read::{MAX_ITEMS, MAX_TEXT_BYTES, ReadOutcome, text_bytes, trim_items},
    jobs::plain,
    leader_chat::{Earlier, LEADER_JOB, Progress},
};

mod words {
    use roomia_i18n::t;

    pub fn commands(count: usize) -> String {
        let text = if count == 1 {
            t("chat.summary.commands_one", "{count} command")
        } else {
            t("chat.summary.commands_many", "{count} commands")
        };
        text.replace("{count}", &count.to_string())
    }
    pub fn files(count: usize) -> String {
        let text = if count == 1 {
            t("chat.summary.files_one", "{count} file")
        } else {
            t("chat.summary.files_many", "{count} files")
        };
        text.replace("{count}", &count.to_string())
    }
    pub fn thinking() -> &'static str {
        t("chat.activity.thinking", "thinking •••")
    }
    pub fn denied() -> &'static str {
        t("chat.activity.denied", "Denied: {command}")
    }
    pub fn failed() -> &'static str {
        t("chat.activity.failed", "Failed: {verb} {text}")
    }
    pub fn running() -> &'static str {
        t("chat.verb.running", "Running")
    }
    pub fn running_cargo() -> &'static str {
        t("chat.verb.running_cargo", "Running cargo")
    }
    pub fn building() -> &'static str {
        t("chat.verb.building", "Building")
    }
    pub fn checking() -> &'static str {
        t("chat.verb.checking", "Checking")
    }
    pub fn testing() -> &'static str {
        t("chat.verb.testing", "Testing")
    }
    pub fn linting() -> &'static str {
        t("chat.verb.linting", "Linting")
    }
    pub fn formatting() -> &'static str {
        t("chat.verb.formatting", "Formatting")
    }
    pub fn documenting() -> &'static str {
        t("chat.verb.documenting", "Documenting")
    }
    pub fn reading() -> &'static str {
        t("chat.verb.reading", "Reading")
    }
    pub fn searching() -> &'static str {
        t("chat.verb.searching", "Searching")
    }
    pub fn listing() -> &'static str {
        t("chat.verb.listing", "Listing")
    }
    pub fn removing() -> &'static str {
        t("chat.verb.removing", "Removing")
    }
    pub fn moving() -> &'static str {
        t("chat.verb.moving", "Moving")
    }
    pub fn copying() -> &'static str {
        t("chat.verb.copying", "Copying")
    }
    pub fn creating() -> &'static str {
        t("chat.verb.creating", "Creating")
    }
    pub fn editing() -> &'static str {
        t("chat.verb.editing", "Editing")
    }
    pub fn deleting() -> &'static str {
        t("chat.verb.deleting", "Deleting")
    }
    pub fn git() -> &'static str {
        t("chat.verb.git", "Git")
    }
}

/// Shown instead of prompts, replies, commands and paths while `hide_content` is on.
pub const MASK: &str = "•••";
/// Longest line of a balloon message, in chars.
pub const BALLOON_LINE_CHARS: usize = 70;
/// Most lines of a balloon message.
pub const BALLOON_LINES: usize = 2;

/// A job turn loaded off the UI thread. Missing provenance leaves the task intact.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTurn {
    pub entry: HistoryEntry,
    pub provenance: Option<PromptProvenance>,
}

/// A partial failure while reading one exact session: readable jobs, turns and provenance
/// stay available, and each incomplete part is reported explicitly instead of dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionReadError {
    /// One or more saved turns in a durable thread file could not be parsed.
    UnreadableTurns { thread_id: String, count: usize },
    /// Prompt provenance could not be read for one job in the session.
    Provenance { job_id: String, error: String },
}

impl fmt::Display for SessionReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnreadableTurns { thread_id, count } => {
                let word = if *count == 1 { "turn" } else { "turns" };
                write!(f, "thread {thread_id} has {count} unreadable {word}")
            }
            Self::Provenance { job_id, error } => {
                write!(
                    f,
                    "could not read prompt provenance for job {job_id}: {error}"
                )
            }
        }
    }
}

impl std::error::Error for SessionReadError {}

/// Everything read for one exact session: every job (oldest first, including later jobs)
/// with its prompt provenance, every saved durable thread named by those jobs, and any
/// explicit partial-read errors.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatSession {
    pub turns: Vec<ChatTurn>,
    pub threads: Vec<Thread>,
    pub errors: Vec<SessionReadError>,
}

impl ChatSession {
    /// True when part of the session could not be read.
    #[allow(dead_code)]
    pub fn is_partial(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Every readable durable turn across the session's saved threads, in thread and turn order.
    #[allow(dead_code)]
    pub fn durable_turns(&self) -> impl Iterator<Item = (&Thread, &Turn)> {
        self.threads
            .iter()
            .flat_map(|thread| thread.turns.iter().map(move |turn| (thread, turn)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatAuthor {
    You,
    Leader,
    Roomia,
    Agent,
}

/// Roomia records section metadata only. Never slice the original task to reconstruct it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthoredItem {
    Item(ChatItem),
    Additions {
        job_id: String,
        /// Hidden sections keep their place without revealing names or sizes.
        parts: Option<Vec<PromptPartView>>,
    },
}

impl AuthoredItem {
    /// The leader transcript uses the same prompt/reply kinds as a job log.
    #[allow(dead_code)] // Used by the rich chat renderer.
    pub fn author(&self) -> ChatAuthor {
        let Self::Item(item) = self else {
            return ChatAuthor::Roomia;
        };
        match (item.job_id == super::leader_chat::LEADER_JOB, &item.kind) {
            (true, ChatKind::LeaderMessage { .. }) => ChatAuthor::You,
            (true, _) | (false, ChatKind::LeaderMessage { .. }) => ChatAuthor::Leader,
            (false, _) => ChatAuthor::Agent,
        }
    }
}

/// The two sides of the chair preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    Leader,
    Agent,
}

/// One row of the chat as displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatRow {
    /// A single item. `id` is the key for [`ChatState::toggle`].
    Item { id: String, item: ChatItem },
    /// Two or more consecutive commands and file changes folded together. The view draws
    /// `items` under the summary only when `expanded`.
    Summary {
        id: String,
        commands: usize,
        files: usize,
        expanded: bool,
        items: Vec<ChatItem>,
    },
}

impl ChatRow {
    pub fn job_id(&self) -> &str {
        match self {
            Self::Item { item, .. } => &item.job_id,
            Self::Summary { items, .. } => &items[0].job_id,
        }
    }

    /// "3 commands, 2 files" for a summary, `None` for an item.
    #[allow(dead_code)] // The chat view draws summaries as activity folds.
    pub fn label(&self) -> Option<String> {
        match self {
            ChatRow::Summary {
                commands, files, ..
            } => Some(summary_label(*commands, *files)),
            ChatRow::Item { .. } => None,
        }
    }
}

fn summary_label(commands: usize, files: usize) -> String {
    let mut parts = Vec::new();
    if commands > 0 {
        parts.push(words::commands(commands));
    }
    if files > 0 {
        parts.push(words::files(files));
    }
    parts.join(", ")
}

fn next_timeline_revision() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Stable identity and content fingerprint for one row of a [`ChatTimeline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowEntry {
    /// Stable row key (`id` of [`ChatRow::Item`] or [`ChatRow::Summary`]).
    pub row_id: String,
    /// Stable anchor identity: `row_id` for a single item, or the first member item's stable
    /// identity for a summary fold.
    pub anchor_id: String,
    /// Content and expansion fingerprint used to detect in-place row changes without scanning
    /// the whole conversation.
    pub fingerprint: u64,
}

/// Indexed, pre-folded snapshot of a chat timeline. Rebuilt only when items, history, or
/// expansion state change — never on render.
#[derive(Debug, Clone)]
pub struct ChatTimeline {
    revision: u64,
    rows: Vec<ChatRow>,
    entries: Vec<RowEntry>,
    /// Maps every row's stable `row_id` and every folded member item's stable identity to its
    /// row index in `rows`.
    row_by_id: HashMap<String, usize>,
    /// Index of the newest `ChatKind::Thinking` row while the chat is thinking.
    thinking_row: Option<usize>,
    elapsed: HashMap<usize, std::time::Duration>,
    live_tool: Option<usize>,
    /// Snapshot of expanded row/entry/context keys matching `rows` and `entries`.
    expanded: HashSet<String>,
    /// Non-leader job ids appearing in this timeline, for link resolution.
    link_tasks: HashSet<String>,
    /// Unmasked changed file paths appearing in this timeline, for link resolution.
    link_files: HashSet<String>,
    /// Non-empty prompt additions per job id.
    additions: HashMap<String, Vec<PromptPartView>>,
    /// Authors the item kind cannot say, by row id: the saved turns of durable threads.
    authors: HashMap<String, ChatAuthor>,
}

impl ChatTimeline {
    fn empty() -> Self {
        Self {
            revision: next_timeline_revision(),
            rows: Vec::new(),
            entries: Vec::new(),
            row_by_id: HashMap::new(),
            thinking_row: None,
            elapsed: HashMap::new(),
            live_tool: None,
            expanded: HashSet::new(),
            link_tasks: HashSet::new(),
            link_files: HashSet::new(),
            additions: HashMap::new(),
            authors: HashMap::new(),
        }
    }

    fn build(
        items: &[ChatItem],
        history: &[ChatTurn],
        threads: &[Thread],
        expanded: &mut HashSet<String>,
        is_thinking: bool,
    ) -> Self {
        let (authored, authors) = collect_authored_unmasked(items, history, threads);
        let mut rows = Vec::new();
        let mut run: Vec<ChatItem> = Vec::new();
        let mut link_tasks = HashSet::new();
        let mut link_files = HashSet::new();
        let mut additions = HashMap::new();
        let mut seen_ids: HashMap<String, usize> = HashMap::new();

        for entry in authored {
            match entry {
                AuthoredItem::Additions {
                    job_id,
                    parts: Some(parts),
                } => {
                    additions.insert(job_id, parts);
                }
                AuthoredItem::Additions { parts: None, .. } => {}
                AuthoredItem::Item(item) => {
                    if let ChatKind::FileChange { path, .. } = &item.kind {
                        link_files.insert(path.clone());
                    }
                    if item.job_id != LEADER_JOB {
                        link_tasks.insert(item.job_id.clone());
                    }
                    // Usage is metadata. It must not break a tool run or hide its live tail.
                    if matches!(item.kind, ChatKind::Usage { .. }) {
                        continue;
                    }
                    if run.first().is_some_and(|first| first.job_id != item.job_id) {
                        flush_run(&mut run, &mut rows, expanded, &mut seen_ids);
                    }
                    if foldable(&item) {
                        run.push(item);
                    } else {
                        flush_run(&mut run, &mut rows, expanded, &mut seen_ids);
                        let id = unique_item_id(&item, &mut seen_ids);
                        rows.push(ChatRow::Item { id, item });
                    }
                }
            }
        }
        flush_run(&mut run, &mut rows, expanded, &mut seen_ids);

        // A row opened on its own stays open once a later command or file folds it into a block.
        if !expanded.is_empty() {
            for row in &mut rows {
                let ChatRow::Summary {
                    id: sum_id,
                    expanded: row_expanded,
                    items,
                    ..
                } = row
                else {
                    continue;
                };
                let first = row_id(&items[0]);
                let block = format!("activity:{first}");
                for id in items.iter().map(row_id) {
                    if id != first && expanded.remove(&format!("activity:{id}")) {
                        expanded.insert(block.clone());
                    }
                    if expanded.remove(&id) {
                        expanded.insert(entry_key(&id));
                        expanded.insert(block.clone());
                    }
                }
                *row_expanded = expanded.contains(sum_id.as_str());
            }
        }

        let mut thinking_row = if is_thinking {
            rows.iter().rposition(|row| {
                matches!(row, ChatRow::Item { item, .. } if matches!(item.kind, ChatKind::Thinking))
            })
        } else {
            None
        };

        // The log has no per-tool timestamps. Show the recorded job total once,
        // on its final activity row, even when messages split it into several runs.
        let mut last_tool = HashMap::new();
        for (ix, row) in rows.iter().enumerate() {
            let item = match row {
                ChatRow::Summary { items, .. } => &items[0],
                ChatRow::Item { item, .. }
                    if matches!(
                        item.kind,
                        ChatKind::Command { .. } | ChatKind::FileChange { .. }
                    ) =>
                {
                    item
                }
                _ => continue,
            };
            last_tool.insert(item.job_id.as_str(), ix);
        }
        let mut live_tool = rows
            .len()
            .checked_sub(1)
            .filter(|ix| last_tool.values().any(|n| n == ix));
        let mut elapsed = HashMap::new();
        for turn in history {
            let entry = &turn.entry;
            if entry.finished.is_some()
                && thinking_row.is_some_and(|ix| rows[ix].job_id() == entry.job_id)
            {
                thinking_row = None;
            }
            let Some(&ix) = last_tool.get(entry.job_id.as_str()) else {
                continue;
            };
            if entry.finished.is_some() && live_tool == Some(ix) {
                live_tool = None;
            }
            if let Some(duration) =
                super::chat_activity::observed_elapsed(Some(entry.started), entry.finished)
            {
                elapsed.insert(ix, duration);
            }
        }

        let mut row_by_id = HashMap::with_capacity(rows.len());
        let mut entries = Vec::with_capacity(rows.len());
        for (row_ix, row) in rows.iter().enumerate() {
            let (id, anchor_id) = match row {
                ChatRow::Item { id, item } => {
                    row_by_id.entry(id.clone()).or_insert(row_ix);
                    let raw = row_id(item);
                    if raw != *id {
                        row_by_id.entry(raw).or_insert(row_ix);
                    }
                    (id.clone(), id.clone())
                }
                ChatRow::Summary { id, items, .. } => {
                    row_by_id.entry(id.clone()).or_insert(row_ix);
                    let first = row_id(&items[0]);
                    for item in items {
                        row_by_id.entry(row_id(item)).or_insert(row_ix);
                    }
                    (id.clone(), first)
                }
            };
            let fingerprint = row_fingerprint(
                row,
                row_ix,
                thinking_row,
                elapsed.get(&row_ix).copied(),
                expanded,
                &additions,
            );
            entries.push(RowEntry {
                row_id: id,
                anchor_id,
                fingerprint,
            });
        }

        Self {
            revision: next_timeline_revision(),
            rows,
            entries,
            row_by_id,
            thinking_row,
            elapsed,
            live_tool,
            expanded: expanded.clone(),
            link_tasks,
            link_files,
            additions,
            authors,
        }
    }

    /// Who wrote a message row.
    pub fn author_of(&self, item: &ChatItem) -> ChatAuthor {
        self.authors
            .get(&row_id(item))
            .copied()
            .unwrap_or_else(|| AuthoredItem::Item(item.clone()).author())
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    #[allow(dead_code)]
    pub fn rows(&self) -> &[ChatRow] {
        &self.rows
    }

    pub fn entries(&self) -> &[RowEntry] {
        &self.entries
    }

    pub fn visible_row(&self, index: usize, hide_content: bool) -> Option<Cow<'_, ChatRow>> {
        let row = self.rows.get(index)?;
        Some(if hide_content {
            Cow::Owned(mask_row(row))
        } else {
            Cow::Borrowed(row)
        })
    }

    /// O(1) lookup of a row index by either its row id or any folded member item's stable id.
    pub fn row_index_for_id(&self, id: &str) -> Option<usize> {
        self.row_by_id.get(id).copied()
    }

    fn row_index_for_toggle(&self, id: &str) -> Option<usize> {
        self.row_by_id
            .get(id)
            .copied()
            .or_else(|| {
                id.strip_prefix("activity:")
                    .and_then(|rest| self.row_by_id.get(rest).copied())
            })
            .or_else(|| {
                id.strip_prefix("entry:")
                    .and_then(|rest| self.row_by_id.get(rest).copied())
            })
            .or_else(|| {
                id.strip_prefix("context:")
                    .and_then(|job| self.row_by_id.get(&format!("task-{job}")).copied())
            })
    }

    pub fn activity_elapsed(&self, ix: usize) -> Option<std::time::Duration> {
        self.elapsed.get(&ix).copied()
    }

    pub fn live_tool(&self) -> Option<usize> {
        self.live_tool
    }

    pub fn thinking_row(&self) -> Option<usize> {
        self.thinking_row
    }

    pub fn is_expanded(&self, id: &str) -> bool {
        self.expanded.contains(id)
    }

    pub fn link_tasks(&self) -> &HashSet<String> {
        &self.link_tasks
    }

    pub fn link_files(&self) -> &HashSet<String> {
        &self.link_files
    }

    /// Returns `Some(Some(parts))` when the job has visible additions, `Some(None)` when they
    /// exist but content is hidden, and `None` when the job has no recorded additions.
    pub fn additions_for(
        &self,
        job_id: &str,
        hide_content: bool,
    ) -> Option<Option<&[PromptPartView]>> {
        let parts = self.additions.get(job_id)?;
        Some((!hide_content).then_some(parts.as_slice()))
    }
}

/// The chat of one job.
#[derive(Debug, Clone)]
pub struct ChatState {
    pub room: PathBuf,
    pub job_id: String,
    /// The tab Back returns to.
    pub origin_tab: String,
    /// Scroll position in pixels from the top, as last reported by the view.
    pub scroll: f32,
    /// True until the user scrolls up.
    pub follow_tail: bool,
    /// Items arrived while not following.
    pub new_messages: bool,
    /// Session-only privacy toggle.
    pub hide_content: bool,
    /// Log content before the first item was skipped.
    pub earlier_history: bool,
    /// For a leader transcript, the upper bound of the next backward read.
    pub before: u64,
    /// Finished thinking markers can disappear from the rows.
    had_activity: bool,
    /// Items read from the log, capped by `trim_items`.
    items: Vec<ChatItem>,
    /// O(1) index from `event_id` to slot in `items`.
    event_index: HashMap<String, usize>,
    /// Jobs of the session: tasks, revisions and prompt provenance.
    history: Vec<ChatTurn>,
    /// Saved durable threads named by the jobs of the exact session.
    threads: Vec<Thread>,
    /// Explicit partial-read errors from the last exact-session read.
    session_errors: Vec<SessionReadError>,
    expanded: HashSet<String>,
    /// Cached, indexed timeline rebuilt only on mutations.
    timeline: Arc<ChatTimeline>,
}

impl PartialEq for ChatState {
    fn eq(&self, other: &Self) -> bool {
        self.room == other.room
            && self.job_id == other.job_id
            && self.origin_tab == other.origin_tab
            && self.scroll == other.scroll
            && self.follow_tail == other.follow_tail
            && self.new_messages == other.new_messages
            && self.hide_content == other.hide_content
            && self.earlier_history == other.earlier_history
            && self.before == other.before
            && self.had_activity == other.had_activity
            && self.items == other.items
            && self.history == other.history
            && self.threads == other.threads
            && self.session_errors == other.session_errors
            && self.expanded == other.expanded
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptStatus {
    Waiting,
    Empty,
    Activity,
    Incomplete,
    Messages,
}

impl ChatState {
    pub fn new(room: impl Into<PathBuf>, job_id: impl Into<String>, origin_tab: &str) -> Self {
        Self {
            room: room.into(),
            job_id: job_id.into(),
            origin_tab: origin_tab.to_owned(),
            scroll: 0.0,
            follow_tail: true,
            new_messages: false,
            hide_content: false,
            earlier_history: false,
            before: 0,
            had_activity: false,
            items: Vec::new(),
            event_index: HashMap::new(),
            history: Vec::new(),
            threads: Vec::new(),
            session_errors: Vec::new(),
            expanded: HashSet::new(),
            timeline: Arc::new(ChatTimeline::empty()),
        }
    }

    pub fn key(&self) -> (&Path, &str) {
        (&self.room, &self.job_id)
    }

    /// The cached, indexed timeline snapshot for bounded viewport rendering.
    pub fn timeline(&self) -> &Arc<ChatTimeline> {
        &self.timeline
    }

    /// Number of folded rows in the current timeline.
    #[allow(dead_code)]
    pub fn row_count(&self) -> usize {
        self.timeline.len()
    }

    /// O(1) lookup of a row index by stable row id or any folded member item's stable id.
    #[allow(dead_code)]
    pub fn row_index_for_id(&self, id: &str) -> Option<usize> {
        self.timeline.row_index_for_id(id)
    }

    /// Stable anchor identity for the row at `index`.
    #[allow(dead_code)]
    pub fn anchor_id_at(&self, index: usize) -> Option<&str> {
        self.timeline
            .entries
            .get(index)
            .map(|entry| entry.anchor_id.as_str())
    }

    /// O(1) lookup of a log item by its `event_id`.
    #[allow(dead_code)]
    pub fn item_by_event_id(&self, event_id: &str) -> Option<&ChatItem> {
        let &slot = self.event_index.get(event_id)?;
        self.items.get(slot)
    }

    fn rebuild_timeline(&mut self) {
        let thinking = self.is_thinking();
        self.timeline = Arc::new(ChatTimeline::build(
            &self.items,
            &self.history,
            &self.threads,
            &mut self.expanded,
            thinking,
        ));
    }

    /// Applies one read of the log. Returns whether anything changed.
    pub fn apply(&mut self, outcome: ReadOutcome) -> bool {
        let mut changed = false;
        let mut items_changed = false;
        if outcome.reset {
            changed = !self.items.is_empty() || self.earlier_history;
            items_changed = !self.items.is_empty();
            self.items.clear();
            self.event_index.clear();
            self.earlier_history = false;
            self.before = 0;
            self.had_activity = false;
        }
        if outcome.gap_before && !self.earlier_history {
            self.earlier_history = true;
            changed = true;
        }
        if !outcome.items.is_empty() {
            merge_indexed(&mut self.items, &mut self.event_index, outcome.items);
            let before_trim = self.items.len();
            let dropped = trim_items(&mut self.items, true);
            if self.items.len() != before_trim {
                rebuild_event_index(&self.items, &mut self.event_index);
            }
            if self.job_id == LEADER_JOB {
                self.before = self.before.max(dropped.unwrap_or_default());
            } else if dropped.is_some() {
                self.earlier_history = true;
            }
            changed = true;
            items_changed = true;
            if !self.follow_tail {
                self.new_messages = true;
            }
        }
        if items_changed {
            self.rebuild_timeline();
        }
        changed
    }

    /// Drops what was read from one job's log, when that file was replaced.
    pub fn forget_job(&mut self, job_id: &str) {
        let before = self.items.len();
        self.items.retain(|item| item.job_id != job_id);
        if before != self.items.len() {
            rebuild_event_index(&self.items, &mut self.event_index);
            self.rebuild_timeline();
        }
    }

    /// Whether the messages of `job_id` already say its reply file: the newest message of its log
    /// is a closing answer, or messages in a row say `reply` together. OpenCode marks none as
    /// closing, and its reply joins every message of the call. A `cut` reply is only the start of
    /// the file.
    pub fn shows_reply(&self, job_id: &str, reply: &str, cut: bool) -> bool {
        let mut closed = false;
        let mut said = Vec::new();
        for item in self.items.iter().filter(|item| item.job_id == job_id) {
            if let ChatKind::AgentMessage { text, final_ } = &item.kind {
                // An item without a place in the log is the reply file of an earlier turn.
                if item.offset != u64::MAX {
                    closed = *final_;
                }
                said.push(squash(text));
            }
        }
        let reply = squash(reply);
        closed
            || run_saying(&said, &reply, cut).is_some()
            // The messages before these are on an earlier page.
            || (self.earlier_history && !said.is_empty() && reply.ends_with(&said.concat()))
    }

    /// Build a reading window from a page and the preceding view. The later copy of
    /// a command wins, including results that arrived after the page was written.
    pub fn prepend(&self, page: Earlier) -> Self {
        let mut state = Self::new(&self.room, &self.job_id, &self.origin_tab);
        state.hide_content = self.hide_content;
        state.follow_tail = false;
        state.before = page.before;
        state.had_activity = self.had_activity;
        state.history = self.history.clone();
        state.threads = self.threads.clone();
        state.session_errors = self.session_errors.clone();
        state.items = page.items;
        rebuild_event_index(&state.items, &mut state.event_index);
        merge_indexed(&mut state.items, &mut state.event_index, self.items.clone());
        // Keep the new page and up to one page of overlap for the scroll anchor.
        let mut total = 0;
        state.items.truncate(2 * MAX_ITEMS);
        state.items.retain(|item| {
            total += text_bytes(item);
            total <= 2 * MAX_TEXT_BYTES
        });
        rebuild_event_index(&state.items, &mut state.event_index);
        state.expanded = self.expanded.clone();
        state.rebuild_timeline();
        state
    }

    pub fn transcript_status(&self, progress: Progress) -> TranscriptStatus {
        match progress {
            Progress::Waiting => TranscriptStatus::Waiting,
            Progress::Incomplete => TranscriptStatus::Incomplete,
            Progress::Complete
                if self.items.iter().any(|item| {
                    matches!(
                        item.kind,
                        ChatKind::LeaderMessage { .. } | ChatKind::AgentMessage { .. }
                    )
                }) =>
            {
                TranscriptStatus::Messages
            }
            Progress::Complete if !self.items.is_empty() || self.had_activity => {
                TranscriptStatus::Activity
            }
            Progress::Complete if self.before > 0 => TranscriptStatus::Incomplete,
            Progress::Complete => TranscriptStatus::Empty,
        }
    }

    pub fn expanded(&self) -> &HashSet<String> {
        &self.expanded
    }

    pub fn set_expanded(&mut self, expanded: HashSet<String>) {
        self.expanded = expanded;
        self.rebuild_timeline();
    }

    /// The key of the newest row.
    pub fn last_row(&self) -> Option<String> {
        self.items.last().map(row_id)
    }

    /// Whether no item was read.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Drops the thinking markers something else followed, which would draw as gaps and keep
    /// commands from folding; without `keep_newest`, the newest one too. Returns whether any
    /// was dropped.
    pub fn drop_thinking(&mut self, keep_newest: bool) -> bool {
        let newest = self
            .items
            .iter()
            .rposition(|item| !matches!(item.kind, ChatKind::Usage { .. }))
            .filter(|_| keep_newest);
        let before = self.items.len();
        let mut index = 0;
        self.items.retain(|item| {
            let keep = !matches!(item.kind, ChatKind::Thinking) || Some(index) == newest;
            index += 1;
            keep
        });
        let dropped = before != self.items.len();
        self.had_activity |= dropped;
        if dropped {
            rebuild_event_index(&self.items, &mut self.event_index);
            self.rebuild_timeline();
        }
        dropped
    }

    /// Sets the jobs and revisions of the session.
    #[cfg(test)]
    pub fn set_history(&mut self, entries: Vec<HistoryEntry>) {
        self.set_turns(
            entries
                .into_iter()
                .map(|entry| ChatTurn {
                    entry,
                    provenance: None,
                })
                .collect(),
        );
    }

    #[cfg(test)]
    pub fn set_turns(&mut self, turns: Vec<ChatTurn>) {
        self.history = turns;
        self.threads.clear();
        self.session_errors.clear();
        self.rebuild_timeline();
    }

    /// Replaces the session's job history, durable threads and partial-read errors together.
    pub fn set_session(&mut self, session: ChatSession) {
        self.history = session.turns;
        self.threads = session.threads;
        self.session_errors = session.errors;
        self.rebuild_timeline();
    }

    /// Takes a newer read of one saved thread of the session. Returns whether it changed.
    pub fn set_thread(&mut self, thread: Thread) -> bool {
        match self.threads.iter_mut().find(|old| old.id == thread.id) {
            Some(old) if *old == thread => return false,
            Some(old) => *old = thread,
            None => self.threads.push(thread),
        }
        self.rebuild_timeline();
        true
    }

    /// Every job of the exact session, oldest first, including later jobs and provenance.
    #[allow(dead_code)]
    pub fn session_turns(&self) -> &[ChatTurn] {
        &self.history
    }

    /// Saved durable threads of the exact session, in job order.
    #[allow(dead_code)]
    pub fn threads(&self) -> &[Thread] {
        &self.threads
    }

    /// Explicit partial-read errors from the last exact-session read.
    pub fn session_errors(&self) -> &[SessionReadError] {
        &self.session_errors
    }

    /// The view reports its scroll position; `at_bottom` tells whether it shows the end.
    pub fn set_scroll(&mut self, position: f32, at_bottom: bool) {
        self.scroll = position;
        self.follow_tail = at_bottom;
        if at_bottom {
            self.new_messages = false;
        }
    }

    /// The user scrolled up: stop following.
    #[cfg(test)]
    pub fn scrolled_up(&mut self) {
        self.follow_tail = false;
    }

    /// Jump to the end and follow again.
    pub fn follow(&mut self) {
        self.follow_tail = true;
        self.new_messages = false;
    }

    pub fn toggle(&mut self, id: &str) {
        let added = if self.expanded.remove(id) {
            false
        } else {
            self.expanded.insert(id.to_owned());
            true
        };
        let target = self.timeline.row_index_for_toggle(id);
        let tl = Arc::make_mut(&mut self.timeline);
        if added {
            tl.expanded.insert(id.to_owned());
        } else {
            tl.expanded.remove(id);
        }
        if let Some(row_ix) = target {
            if let ChatRow::Summary {
                id: sum_id,
                expanded,
                ..
            } = &mut tl.rows[row_ix]
            {
                *expanded = tl.expanded.contains(sum_id.as_str());
            }
            tl.entries[row_ix].fingerprint = row_fingerprint(
                &tl.rows[row_ix],
                row_ix,
                tl.thinking_row,
                tl.elapsed.get(&row_ix).copied(),
                &tl.expanded,
                &tl.additions,
            );
            tl.revision = next_timeline_revision();
        }
    }

    #[allow(dead_code)]
    pub fn is_expanded(&self, id: &str) -> bool {
        self.expanded.contains(id)
    }

    #[cfg(test)]
    pub fn toggle_hide_content(&mut self) {
        self.hide_content = !self.hide_content;
    }

    /// True while the newest item that is visible is a thinking marker.
    pub fn is_thinking(&self) -> bool {
        self.items
            .iter()
            .rev()
            .find(|item| !matches!(item.kind, ChatKind::Usage { .. }))
            .is_some_and(|item| matches!(item.kind, ChatKind::Thinking))
    }

    /// The full timeline, including separate Roomia additions for each recorded turn.
    pub fn authored_items(&self) -> Vec<AuthoredItem> {
        let (raw, _) = collect_authored_unmasked(&self.items, &self.history, &self.threads);
        if !self.hide_content {
            return raw;
        }
        raw.into_iter()
            .map(|entry| match entry {
                AuthoredItem::Item(item) => AuthoredItem::Item(mask_item(&item)),
                AuthoredItem::Additions { job_id, .. } => AuthoredItem::Additions {
                    job_id,
                    parts: None,
                },
            })
            .collect()
    }

    /// Plain log and chair previews have no row for section metadata.
    pub fn display_items(&self) -> Vec<ChatItem> {
        self.authored_items()
            .into_iter()
            .filter_map(|row| match row {
                AuthoredItem::Item(item) => Some(item),
                AuthoredItem::Additions { .. } => None,
            })
            .collect()
    }

    /// The rows to show: consecutive commands and file changes fold into one summary until
    /// expanded. A deviation or a denied command is never folded.
    pub fn rows(&self) -> Vec<ChatRow> {
        if self.hide_content {
            self.timeline.rows.iter().map(mask_row).collect()
        } else {
            self.timeline.rows.clone()
        }
    }

    /// One line for a chair tile: the newest meaningful item as verb and object, at most
    /// `width_chars` chars. Empty when there is nothing yet. Objects show as [`MASK`] while
    /// `hide_content` is on.
    pub fn activity_line(&self, width_chars: usize) -> String {
        let Some(item) = self
            .items
            .iter()
            .rev()
            .find(|item| !matches!(item.kind, ChatKind::Usage { .. }))
        else {
            return String::new();
        };
        let hide = self.hide_content;
        let object = |text: String| if hide { MASK.to_owned() } else { text };
        let line = match &item.kind {
            ChatKind::Thinking => words::thinking().to_owned(),
            ChatKind::FileChange { path, op, .. } => {
                let verb = match op {
                    FileOp::Add => words::creating(),
                    FileOp::Modify => words::editing(),
                    FileOp::Delete => words::deleting(),
                };
                format!("{verb} {}", object(base_name(path)))
            }
            ChatKind::Command {
                command, status, ..
            } => {
                let (verb, text) = describe_command(command);
                let text = object(text);
                match status {
                    CommandStatus::Denied => {
                        words::denied().replace("{command}", &object(clean_command(command)))
                    }
                    CommandStatus::Failed => words::failed()
                        .replace("{verb}", &verb)
                        .replace("{text}", &text)
                        .trim_end()
                        .to_owned(),
                    _ => format!("{verb} {text}").trim_end().to_owned(),
                }
            }
            ChatKind::AgentMessage { text, .. } | ChatKind::LeaderMessage { text } => {
                object(first_line(text))
            }
            ChatKind::Usage { .. } => String::new(),
        };
        ellipsize(&line, width_chars)
    }

    /// The last `n` messages, each cut to two lines of 70 chars, oldest first.
    pub fn recent_messages(&self, n: usize) -> Vec<(Who, String)> {
        let mut out: Vec<(Who, String)> = self
            .timeline
            .rows
            .iter()
            .rev()
            .filter_map(|row| match row {
                ChatRow::Item { item, .. } => match &item.kind {
                    ChatKind::LeaderMessage { text } => Some((Who::Leader, text.as_str())),
                    ChatKind::AgentMessage { text, .. } => Some((Who::Agent, text.as_str())),
                    _ => None,
                },
                ChatRow::Summary { .. } => None,
            })
            .take(n)
            .map(|(who, text)| {
                let shown = if self.hide_content { MASK } else { text };
                (who, balloon_text(shown))
            })
            .collect();
        out.reverse();
        out
    }
}

fn rebuild_event_index(items: &[ChatItem], index: &mut HashMap<String, usize>) {
    index.clear();
    index.reserve(items.len());
    for (slot, item) in items.iter().enumerate() {
        if let Some(id) = &item.event_id {
            index.insert(id.clone(), slot);
        }
    }
}

fn merge_indexed(
    items: &mut Vec<ChatItem>,
    index: &mut HashMap<String, usize>,
    new: Vec<ChatItem>,
) {
    for item in new {
        if let Some(id) = item.event_id.as_ref() {
            if let Some(&slot) = index.get(id) {
                items[slot] = item;
            } else {
                let slot = items.len();
                index.insert(id.clone(), slot);
                items.push(item);
            }
        } else {
            items.push(item);
        }
    }
}

/// `text` without its white space, to compare messages that were trimmed or joined.
fn squash(text: &str) -> String {
    text.split_whitespace().collect()
}

/// The first messages in a row that say `want` together, or a text that starts with it when
/// `want` is `cut`. All texts are squashed.
fn run_saying(said: &[String], want: &str, cut: bool) -> Option<Range<usize>> {
    if want.is_empty() {
        return None;
    }
    (0..said.len()).find_map(|first| {
        let mut text = String::new();
        for (at, part) in said.iter().enumerate().skip(first) {
            text.push_str(part);
            if text == want || (cut && text.starts_with(want)) {
                return Some(first..at + 1);
            }
            if !want.starts_with(&text) {
                return None;
            }
        }
        None
    })
}

/// Builds the full unmasked timeline in O(|history| + |items|) by grouping log items by `job_id`
/// once instead of scanning `items` for every turn in `history`. The saved turns of `threads`
/// follow the log of the job that carries them; their authors are returned by row id.
fn collect_authored_unmasked(
    items: &[ChatItem],
    history: &[ChatTurn],
    threads: &[Thread],
) -> (Vec<AuthoredItem>, HashMap<String, ChatAuthor>) {
    let mut authors = HashMap::new();
    if history.is_empty() {
        let items = items.iter().cloned().map(AuthoredItem::Item).collect();
        return (items, authors);
    }
    let mut saved = saved_turns(history, threads);
    let mut by_job: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, item) in items.iter().enumerate() {
        by_job.entry(item.job_id.as_str()).or_default().push(i);
    }
    let mut out = Vec::with_capacity(items.len() + history.len());
    let mut used = vec![false; items.len()];
    for ChatTurn { entry, provenance } in history {
        out.push(AuthoredItem::Item(leader_item(
            &entry.job_id,
            0,
            format!("task-{}", entry.job_id),
            entry.task.clone(),
        )));
        if let Some(parts) = provenance
            .as_ref()
            .map(|p| &p.additions)
            .filter(|parts| !parts.is_empty())
        {
            out.push(AuthoredItem::Additions {
                job_id: entry.job_id.clone(),
                parts: Some(parts.clone()),
            });
        }
        let mine = by_job
            .get(entry.job_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut revisions: Vec<_> = entry.revisions.iter().enumerate().collect();
        // Known offsets go in place; the rest go after the job's items.
        revisions.sort_by_key(|(i, r)| (r.at_offset.is_none(), r.at_offset, r.at, *i));
        let mut pending = revisions.into_iter().peekable();
        for &i in mine {
            while let Some((n, rev)) =
                pending.next_if(|(_, r)| r.at_offset.is_some_and(|o| o <= items[i].offset))
            {
                out.push(AuthoredItem::Item(revision_item(
                    entry,
                    n,
                    rev.reason.clone(),
                    rev.at_offset,
                )));
            }
            used[i] = true;
            out.push(AuthoredItem::Item(items[i].clone()));
        }
        for (n, rev) in pending {
            out.push(AuthoredItem::Item(revision_item(
                entry,
                n,
                rev.reason.clone(),
                rev.at_offset,
            )));
        }

        // A turn that only repeats the task or a reply of the log is not drawn twice.
        let mut task_open = true;
        let turns = saved.remove(entry.job_id.as_str()).unwrap_or_default();
        let mut replies: Vec<String> = Vec::new();
        if turns
            .iter()
            .any(|(_, turn)| turn_author(&turn.author) == ChatAuthor::Agent)
        {
            replies.extend(mine.iter().filter_map(|&i| match &items[i].kind {
                ChatKind::AgentMessage { text, .. } => Some(squash(text)),
                _ => None,
            }));
        }
        for (thread_id, turn) in turns {
            let author = turn_author(&turn.author);
            let text = turn.text.trim();
            if task_open
                && matches!(author, ChatAuthor::You | ChatAuthor::Leader)
                && text == entry.task.trim()
            {
                task_open = false;
                authors.insert(format!("task-{}", entry.job_id), author);
                continue;
            }
            if author == ChatAuthor::Agent
                && let Some(run) = run_saying(&replies, &squash(text), false)
            {
                replies.drain(run);
                continue;
            }
            let id = format!("turn-{thread_id}-{}", turn.id.0);
            let text = turn.text.clone();
            let kind = if author == ChatAuthor::Agent {
                // Not `final_`: the job's reply file is still shown when its log has none.
                ChatKind::AgentMessage {
                    text,
                    final_: false,
                }
            } else {
                ChatKind::LeaderMessage { text }
            };
            authors.insert(id.clone(), author);
            out.push(AuthoredItem::Item(ChatItem {
                job_id: entry.job_id.clone(),
                offset: u64::MAX,
                event_id: Some(id),
                kind,
            }));
        }
    }
    for (i, item) in items.iter().enumerate() {
        if !used[i] {
            out.push(AuthoredItem::Item(item.clone()));
        }
    }
    (out, authors)
}

/// The saved turns under the job of the session that carries each one, else under the job
/// that names the thread, oldest first.
fn saved_turns<'a>(
    history: &[ChatTurn],
    threads: &'a [Thread],
) -> HashMap<String, Vec<(&'a str, &'a Turn)>> {
    let jobs: HashSet<&str> = history
        .iter()
        .map(|turn| turn.entry.job_id.as_str())
        .collect();
    let mut out: HashMap<String, Vec<(&str, &Turn)>> = HashMap::new();
    for thread in threads {
        for turn in &thread.turns {
            let job = turn
                .job
                .as_deref()
                .filter(|job| jobs.contains(job))
                .unwrap_or(thread.id.as_str());
            out.entry(job.to_owned())
                .or_default()
                .push((thread.id.as_str(), turn));
        }
    }
    for turns in out.values_mut() {
        turns.sort_by_key(|(_, turn)| (turn.created, turn.id));
    }
    out
}

/// A word a later version wrote is shown as Roomia's rather than as a person's or agent's.
fn turn_author(author: &Author) -> ChatAuthor {
    match author {
        Author::Person => ChatAuthor::You,
        Author::Leader => ChatAuthor::Leader,
        Author::Agent => ChatAuthor::Agent,
        Author::Roomia | Author::Other(_) => ChatAuthor::Roomia,
    }
}

fn unique_item_id(item: &ChatItem, seen: &mut HashMap<String, usize>) -> String {
    let base = row_id(item);
    let count = seen.entry(base.clone()).or_insert(0);
    let occ = *count;
    *count += 1;
    if occ == 0 || item.event_id.is_some() {
        base
    } else {
        format!("{base}#{occ}")
    }
}

fn flush_run(
    run: &mut Vec<ChatItem>,
    rows: &mut Vec<ChatRow>,
    expanded: &HashSet<String>,
    seen_ids: &mut HashMap<String, usize>,
) {
    match run.len() {
        0 => {}
        1 => {
            let item = run.pop().expect("one item");
            let id = unique_item_id(&item, seen_ids);
            rows.push(ChatRow::Item { id, item });
        }
        _ => {
            let commands = run
                .iter()
                .filter(|i| matches!(i.kind, ChatKind::Command { .. }))
                .count();
            let files = run.len() - commands;
            let id = format!("group:{}", row_id(&run[0]));
            rows.push(ChatRow::Summary {
                expanded: expanded.contains(id.as_str()),
                id,
                commands,
                files,
                items: std::mem::take(run),
            });
        }
    }
}

fn mask_row(row: &ChatRow) -> ChatRow {
    match row {
        ChatRow::Item { id, item } => ChatRow::Item {
            id: id.clone(),
            item: mask_item(item),
        },
        ChatRow::Summary {
            id,
            commands,
            files,
            expanded,
            items,
        } => ChatRow::Summary {
            id: id.clone(),
            commands: *commands,
            files: *files,
            expanded: *expanded,
            items: items.iter().map(mask_item).collect(),
        },
    }
}

fn hash_chat_kind(kind: &ChatKind, state: &mut DefaultHasher) {
    std::mem::discriminant(kind).hash(state);
    match kind {
        ChatKind::LeaderMessage { text } => text.hash(state),
        ChatKind::AgentMessage { text, final_ } => {
            text.hash(state);
            final_.hash(state);
        }
        ChatKind::Command {
            command,
            status,
            exit_code,
            deviation,
        } => {
            command.hash(state);
            std::mem::discriminant(status).hash(state);
            exit_code.hash(state);
            deviation.hash(state);
        }
        ChatKind::FileChange {
            path,
            op,
            additions,
            deletions,
        } => {
            path.hash(state);
            std::mem::discriminant(op).hash(state);
            additions.hash(state);
            deletions.hash(state);
        }
        ChatKind::Thinking => {}
        ChatKind::Usage {
            input,
            cached,
            output,
        } => {
            input.hash(state);
            cached.hash(state);
            output.hash(state);
        }
    }
}

fn row_fingerprint(
    row: &ChatRow,
    row_ix: usize,
    thinking_row: Option<usize>,
    elapsed: Option<std::time::Duration>,
    expanded: &HashSet<String>,
    additions: &HashMap<String, Vec<PromptPartView>>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    elapsed.hash(&mut hasher);
    match row {
        ChatRow::Item { id, item } => {
            0u8.hash(&mut hasher);
            id.hash(&mut hasher);
            item.job_id.hash(&mut hasher);
            item.offset.hash(&mut hasher);
            item.event_id.hash(&mut hasher);
            hash_chat_kind(&item.kind, &mut hasher);
            expanded.contains(id.as_str()).hash(&mut hasher);
            if matches!(
                item.kind,
                ChatKind::Command { .. } | ChatKind::FileChange { .. }
            ) {
                expanded
                    .contains(&format!("activity:{id}"))
                    .hash(&mut hasher);
                expanded.contains(&entry_key(id)).hash(&mut hasher);
            }
            (Some(row_ix) == thinking_row).hash(&mut hasher);
            if *id == format!("task-{}", item.job_id)
                && let Some(parts) = additions.get(&item.job_id)
            {
                true.hash(&mut hasher);
                expanded
                    .contains(&format!("context:{}", item.job_id))
                    .hash(&mut hasher);
                parts.len().hash(&mut hasher);
                for part in parts {
                    part.name.hash(&mut hasher);
                    part.author.hash(&mut hasher);
                    part.bytes.hash(&mut hasher);
                }
            } else {
                false.hash(&mut hasher);
            }
        }
        ChatRow::Summary {
            id,
            commands,
            files,
            expanded: row_expanded,
            items,
        } => {
            1u8.hash(&mut hasher);
            id.hash(&mut hasher);
            commands.hash(&mut hasher);
            files.hash(&mut hasher);
            row_expanded.hash(&mut hasher);
            if let Some(first) = items.first() {
                expanded
                    .contains(&format!("activity:{}", row_id(first)))
                    .hash(&mut hasher);
            }
            for item in items {
                let item_id = row_id(item);
                item_id.hash(&mut hasher);
                expanded.contains(&entry_key(&item_id)).hash(&mut hasher);
                hash_chat_kind(&item.kind, &mut hasher);
            }
        }
    }
    hasher.finish()
}

fn leader_item(job_id: &str, offset: u64, id: String, text: String) -> ChatItem {
    ChatItem {
        job_id: job_id.to_owned(),
        offset,
        event_id: Some(id),
        kind: ChatKind::LeaderMessage { text },
    }
}

fn revision_item(entry: &HistoryEntry, n: usize, reason: String, at: Option<u64>) -> ChatItem {
    leader_item(
        &entry.job_id,
        at.unwrap_or(u64::MAX),
        format!("revision-{}-{n}", entry.job_id),
        reason,
    )
}

/// The expansion key of an entry inside a fold, apart from the key of a lone row.
pub fn entry_key(id: &str) -> String {
    format!("entry:{id}")
}

/// The key of an item for expanding it.
pub fn row_id(item: &ChatItem) -> String {
    item.event_id
        .clone()
        .unwrap_or_else(|| format!("{}:{}", item.job_id, item.offset))
}

fn foldable(item: &ChatItem) -> bool {
    match &item.kind {
        ChatKind::Command {
            status, deviation, ..
        } => !*deviation && *status != CommandStatus::Denied,
        ChatKind::FileChange { .. } => true,
        _ => false,
    }
}

/// Replaces prompts, replies, commands and paths with [`MASK`]. Roles, statuses, exit codes
/// and counts stay.
pub fn mask_item(item: &ChatItem) -> ChatItem {
    let kind = match &item.kind {
        ChatKind::LeaderMessage { .. } => ChatKind::LeaderMessage { text: MASK.into() },
        ChatKind::AgentMessage { final_, .. } => ChatKind::AgentMessage {
            text: MASK.into(),
            final_: *final_,
        },
        ChatKind::Command {
            status,
            exit_code,
            deviation,
            ..
        } => ChatKind::Command {
            command: MASK.into(),
            status: *status,
            exit_code: *exit_code,
            deviation: *deviation,
        },
        ChatKind::FileChange {
            op,
            additions,
            deletions,
            ..
        } => ChatKind::FileChange {
            path: MASK.into(),
            op: *op,
            additions: *additions,
            deletions: *deletions,
        },
        other => other.clone(),
    };
    ChatItem {
        kind,
        ..item.clone()
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn balloon_text(text: &str) -> String {
    // Markup goes before the cut, so a cut never leaves half of it. A code fence line is all
    // markup: its language name is not text.
    let lines: Vec<String> = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("```"))
        .map(plain)
        .filter(|l| !l.is_empty())
        .collect();
    let more = lines.len() > BALLOON_LINES;
    let mut cut: Vec<String> = lines
        .iter()
        .take(BALLOON_LINES)
        .map(|l| ellipsize(l, BALLOON_LINE_CHARS))
        .collect();
    if more
        && let Some(last) = cut.last_mut()
        && !last.ends_with('…')
    {
        *last = ellipsize(&format!("{last}…"), BALLOON_LINE_CHARS);
    }
    cut.join("\n")
}

/// Cuts `text` to `width` chars, ending in `…` when it was cut. Works on char boundaries.
pub fn ellipsize(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(width - 1).collect();
    out.push('…');
    out
}

fn base_name(path: &str) -> String {
    let path = path.trim().trim_matches(['"', '\'']);
    path.trim_end_matches('/')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_owned()
}

/// The command a shell wrapper runs, else the command itself.
fn unwrap_shell(command: &str) -> String {
    let mut rest = command.trim();
    loop {
        let mut pieces = rest.splitn(2, char::is_whitespace);
        let program = base_name(pieces.next().unwrap_or(""));
        let tail = pieces.next().unwrap_or("").trim_start();
        if !matches!(program.as_str(), "bash" | "sh" | "zsh" | "fish" | "dash") {
            return rest.to_owned();
        }
        // Skip flags up to the one that carries the script (`-c`, `-lc`, `-ic`).
        let mut args = tail;
        let mut found = false;
        while args.starts_with('-') {
            let mut parts = args.splitn(2, char::is_whitespace);
            let flag = parts.next().unwrap_or("");
            args = parts.next().unwrap_or("").trim_start();
            if !flag.starts_with("--") && flag.contains('c') {
                found = true;
                break;
            }
        }
        if !found {
            return rest.to_owned();
        }
        let script = args.trim();
        let inner = ['"', '\'']
            .iter()
            .find_map(|q| script.strip_prefix(*q).and_then(|s| s.strip_suffix(*q)))
            .unwrap_or(script);
        if inner.trim().is_empty() {
            return command.trim().to_owned();
        }
        rest = inner.trim();
    }
}

/// Tokens of the first real step of a command: wrappers removed, `cd x &&` skipped, env
/// assignments dropped. Flags stay for the callers to read.
fn command_tokens(command: &str) -> Vec<String> {
    let script = unwrap_shell(command);
    let step = script
        .split("&&")
        .flat_map(|s| s.split(';'))
        .map(str::trim)
        .find(|s| !s.is_empty() && !s.starts_with("cd ") && *s != "cd")
        .unwrap_or("");
    let step = step.split('|').next().unwrap_or("");
    step.split_whitespace()
        .map(|t| t.trim_matches(['"', '\'']).to_owned())
        .skip_while(|t| t.contains('=') && !t.starts_with('-') && !t.contains('/'))
        .collect()
}

/// Program and arguments with directories and flags stripped.
fn clean_command(command: &str) -> String {
    let tokens = command_tokens(command);
    let out: Vec<String> = tokens
        .iter()
        .enumerate()
        .filter(|(i, t)| *i == 0 || !t.starts_with('-'))
        .map(|(_, t)| base_name(t))
        .collect();
    let line = out.join(" ");
    if line.is_empty() {
        first_line(command)
    } else {
        line
    }
}

/// Verb and object for a command, e.g. `("Building", "roomia-core")`.
fn describe_command(command: &str) -> (String, String) {
    let tokens = command_tokens(command);
    let Some(program) = tokens.first().map(|t| base_name(t)) else {
        return (words::running().to_owned(), first_line(command));
    };
    let args = &tokens[1..];
    let positional: Vec<String> = args
        .iter()
        .filter(|t| !t.starts_with('-'))
        .map(|t| base_name(t))
        .collect();
    let first = positional.first().cloned().unwrap_or_default();
    let last = positional.last().cloned().unwrap_or_default();
    let (verb, object): (&str, String) = match program.as_str() {
        "cargo" => {
            let package = args
                .iter()
                .position(|t| t == "-p" || t == "--package")
                .and_then(|i| args.get(i + 1))
                .cloned()
                .or_else(|| {
                    args.iter()
                        .find_map(|t| t.strip_prefix("--package=").map(str::to_owned))
                });
            // The unknown cargo subcommand is shown by name; the others show no object.
            let (verb, fallback): (&str, String) = match first.as_str() {
                "build" | "b" => (words::building(), String::new()),
                "check" | "c" => (words::checking(), String::new()),
                "test" | "t" | "nextest" => (words::testing(), String::new()),
                "clippy" => (words::linting(), String::new()),
                "fmt" => (words::formatting(), String::new()),
                "run" | "r" => (words::running(), String::new()),
                "doc" => (words::documenting(), String::new()),
                _ => (words::running_cargo(), first.clone()),
            };
            (verb, package.unwrap_or(fallback))
        }
        "cat" | "head" | "tail" | "less" | "more" | "bat" | "nl" | "sed" | "awk" => {
            (words::reading(), last)
        }
        "grep" | "rg" | "ag" | "ack" => (words::searching(), first),
        "ls" | "tree" | "find" | "fd" => (words::listing(), last),
        "rm" => (words::removing(), last),
        "mv" => (words::moving(), last),
        "cp" => (words::copying(), last),
        "mkdir" => (words::creating(), last),
        "git" => (words::git(), first),
        "npm" | "pnpm" | "yarn" | "make" | "just" => (words::running(), positional.join(" ")),
        other => (words::running(), other.to_owned()),
    };
    (verb.to_owned(), object)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use roomia_core::{
        adapter::Usage,
        view::{HistoryEntry, Revision},
    };

    use super::*;

    fn cmd(id: &str, command: &str, status: CommandStatus, deviation: bool) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::Command {
                command: command.into(),
                status,
                exit_code: None,
                deviation,
            },
        }
    }

    fn file(id: &str, path: &str, op: FileOp) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::FileChange {
                path: path.into(),
                op,
                additions: None,
                deletions: None,
            },
        }
    }

    fn agent(id: &str, text: &str) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::AgentMessage {
                text: text.into(),
                final_: false,
            },
        }
    }

    fn plain(kind: ChatKind) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 0,
            event_id: None,
            kind,
        }
    }

    fn usage() -> ChatItem {
        plain(ChatKind::Usage {
            input: None,
            cached: None,
            output: None,
        })
    }

    fn read(items: Vec<ChatItem>) -> ReadOutcome {
        ReadOutcome {
            items,
            ..ReadOutcome::default()
        }
    }

    fn state() -> ChatState {
        ChatState::new("/room", "j1", "chairs")
    }

    fn running(command: &str) -> ChatItem {
        cmd("c", command, CommandStatus::Running, false)
    }

    fn line_of(item: ChatItem, width: usize) -> String {
        let mut s = state();
        s.apply(read(vec![item]));
        s.activity_line(width)
    }

    #[test]
    fn transcript_status_distinguishes_waiting_empty_activity_and_incomplete() {
        use TranscriptStatus::*;
        let mut state = ChatState::new("/room", LEADER_JOB, "");
        assert_eq!(state.transcript_status(Progress::Waiting), Waiting);
        assert_eq!(state.transcript_status(Progress::Complete), Empty);
        state.before = 10;
        assert_eq!(state.transcript_status(Progress::Complete), Incomplete);
        state.apply(read(vec![plain(ChatKind::Thinking)]));
        state.drop_thinking(false);
        assert_eq!(state.transcript_status(Progress::Complete), Activity);
        state.apply(read(vec![agent("a", "answer")]));
        assert_eq!(state.transcript_status(Progress::Incomplete), Incomplete);
        assert_eq!(state.transcript_status(Progress::Complete), Messages);
        state.apply(ReadOutcome {
            reset: true,
            ..Default::default()
        });
        assert_eq!(state.transcript_status(Progress::Complete), Empty);
    }

    #[test]
    fn earlier_pages_keep_the_latest_copy_and_bound_the_reading_window() {
        let mut live = ChatState::new("/room", LEADER_JOB, "");
        live.apply(read(vec![agent("same", "latest"), agent("last", "end")]));
        live.hide_content = true;
        let mut history = live.prepend(Earlier {
            items: vec![agent("first", "old"), agent("same", "stale")],
            before: 7,
        });
        assert!(history.hide_content && !history.follow_tail && !history.new_messages);
        assert_eq!(history.items.len(), 3);
        assert_eq!(history.items[1], live.items[0]);
        assert_eq!(history.before, 7);
        for page in 0..4 {
            history = history.prepend(Earlier {
                items: (0..MAX_ITEMS)
                    .map(|n| agent(&format!("{page}-{n}"), "text"))
                    .collect(),
                before: 0,
            });
            assert!(history.items.len() <= 2 * MAX_ITEMS);
            assert_eq!(row_id(&history.items[0]), format!("{page}-0"));
        }
        let text = "x".repeat(32 * 1024);
        for page in 0..4 {
            history = history.prepend(Earlier {
                items: (0..64)
                    .map(|n| agent(&format!("long-{page}-{n}"), &text))
                    .collect(),
                before: 0,
            });
            assert!(history.items.iter().map(text_bytes).sum::<usize>() <= 2 * MAX_TEXT_BYTES);
        }
        assert_eq!(live.items.len(), 2);
    }

    #[test]
    fn merges_in_place_by_event_id_and_reset_clears() {
        let mut s = state();
        s.apply(read(vec![
            cmd("c1", "ls", CommandStatus::Requested, false),
            agent("a1", "hi"),
        ]));
        s.apply(read(vec![cmd("c1", "ls", CommandStatus::Completed, false)]));
        let items = s.display_items();
        assert_eq!(items.len(), 2);
        assert!(matches!(
            items[0].kind,
            ChatKind::Command {
                status: CommandStatus::Completed,
                ..
            }
        ));
        s.apply(ReadOutcome {
            items: vec![agent("a2", "new")],
            reset: true,
            gap_before: true,
        });
        assert_eq!(s.display_items().len(), 1);
        assert!(s.earlier_history);
        s.apply(ReadOutcome {
            reset: true,
            ..ReadOutcome::default()
        });
        assert!(s.display_items().is_empty());
        assert!(!s.earlier_history);
    }

    #[test]
    fn keeps_the_item_and_byte_caps() {
        let mut s = state();
        let many = (0..600).map(|i| agent(&format!("a{i}"), "x")).collect();
        s.apply(read(many));
        assert_eq!(s.display_items().len(), 500);
        let big = "y".repeat(1024 * 1024);
        s.apply(read(vec![
            agent("b1", &big),
            agent("b2", &big),
            agent("b3", &big),
        ]));
        let items = s.display_items();
        assert!(items.len() < 500);
        assert_eq!(row_id(items.last().unwrap()), "b3");
    }

    #[test]
    fn summary_groups_runs_and_keeps_deviations_and_denials_visible() {
        let mut s = state();
        s.apply(read(vec![
            cmd("c1", "ls", CommandStatus::Completed, false),
            cmd("c2", "ls", CommandStatus::Completed, false),
            file("f1", "/a/b.rs", FileOp::Modify),
            cmd("c3", "curl x", CommandStatus::Completed, true),
            cmd("c4", "rm x", CommandStatus::Denied, false),
            cmd("c5", "ls", CommandStatus::Completed, false),
            agent("a1", "done"),
        ]));
        let rows = s.rows();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].label().as_deref(), Some("2 commands, 1 file"));
        assert!(matches!(&rows[1], ChatRow::Item { id, .. } if id == "c3"));
        assert!(matches!(&rows[2], ChatRow::Item { id, .. } if id == "c4"));
        assert!(matches!(&rows[3], ChatRow::Item { id, .. } if id == "c5"));
        s.toggle("group:c1");
        assert!(matches!(
            &s.rows()[0],
            ChatRow::Summary { expanded: true, items, .. } if items.len() == 3
        ));
        s.toggle("group:c1");
        assert!(!s.is_expanded("group:c1"));
    }

    #[test]
    fn only_the_final_activity_gets_the_recorded_job_duration() {
        let mut s = state();
        s.apply(read(vec![
            cmd("c1", "ls", CommandStatus::Completed, false),
            agent("a1", "progress"),
            cmd("c2", "pwd", CommandStatus::Completed, false),
            usage(),
            cmd("c3", "ls", CommandStatus::Running, false),
        ]));
        assert_eq!(s.timeline().live_tool(), Some(2));
        assert_eq!(s.timeline().activity_elapsed(2), None);
        s.apply(read(vec![plain(ChatKind::Thinking)]));
        assert!(s.timeline().thinking_row().is_some());
        let mut job = history().pop().unwrap();
        job.revisions.clear();
        job.finished = Some(job.started + chrono::Duration::seconds(65));
        s.set_history(vec![job]);
        assert_eq!(s.timeline().thinking_row(), None);
        assert_eq!(s.timeline().live_tool(), None);
        assert_eq!(s.timeline().activity_elapsed(1), None);
        assert_eq!(
            s.timeline().activity_elapsed(3),
            Some(std::time::Duration::from_secs(65))
        );
    }

    fn history() -> Vec<HistoryEntry> {
        let rev = |offset, reason: &str| Revision {
            at: Utc::now(),
            at_offset: offset,
            reason: reason.into(),
        };
        let entry = |job: &str, task: &str, revisions| HistoryEntry {
            job_id: job.into(),
            task: task.into(),
            log_path: "/log".into(),
            started: Utc::now(),
            finished: None,
            usage: Usage::default(),
            revisions,
        };
        vec![
            entry("j0", "first task", vec![]),
            entry(
                "j1",
                "second task",
                vec![rev(None, "late"), rev(Some(100), "fix it")],
            ),
        ]
    }

    #[test]
    fn transcript_distinguishes_you_from_the_leader_even_when_hidden() {
        let id = super::super::leader_chat::LEADER_JOB;
        let mut s = ChatState::new("/room", id, "");
        let mut reply = agent("reply", "answer");
        reply.job_id = id.into();
        s.apply(read(vec![
            leader_item(id, 0, "prompt".into(), "question".into()),
            reply,
        ]));
        s.hide_content = true;
        let rows = s.authored_items();
        assert_eq!(
            rows.iter().map(AuthoredItem::author).collect::<Vec<_>>(),
            [ChatAuthor::You, ChatAuthor::Leader]
        );
        assert!(
            matches!(&rows[0], AuthoredItem::Item(ChatItem {kind: ChatKind::LeaderMessage {text}, ..}) if text == MASK)
        );
        assert!(
            matches!(&rows[1], AuthoredItem::Item(ChatItem {kind: ChatKind::AgentMessage {text, ..}, ..}) if text == MASK)
        );
    }

    #[test]
    fn only_the_recorded_turn_gets_separate_maskable_additions() {
        let mut s = state();
        let part = PromptPartView {
            name: "worktree".into(),
            author: "roomia".into(),
            bytes: 123,
        };
        s.set_turns(
            history()
                .into_iter()
                .map(|entry| ChatTurn {
                    provenance: (entry.job_id == "j1").then(|| PromptProvenance {
                        caller: vec![],
                        additions: vec![part.clone()],
                    }),
                    entry,
                })
                .collect(),
        );
        s.apply(read(vec![agent("reply", "answer")]));
        let rows = s.authored_items();
        use ChatAuthor::{Agent, Leader, Roomia};
        assert_eq!(
            rows.iter().map(AuthoredItem::author).collect::<Vec<_>>(),
            [Leader, Leader, Roomia, Agent, Leader, Leader]
        );
        assert!(
            matches!(&rows[1], AuthoredItem::Item(ChatItem {kind: ChatKind::LeaderMessage {text}, ..}) if text == "second task")
        );
        assert_eq!(
            rows[2],
            AuthoredItem::Additions {
                job_id: "j1".into(),
                parts: Some(vec![part])
            }
        );
        s.hide_content = true;
        assert_eq!(
            s.authored_items()[2],
            AuthoredItem::Additions {
                job_id: "j1".into(),
                parts: None
            }
        );
        assert!(s.recent_messages(6).iter().all(|(_, text)| text == MASK));
        s.hide_content = false;
        assert_eq!(s.authored_items(), rows);
    }

    #[test]
    fn history_prepends_tasks_and_places_revisions() {
        let mut s = state();
        let mut a = agent("a1", "one");
        a.offset = 50;
        let mut b = agent("a2", "two");
        b.offset = 150;
        s.apply(read(vec![a, b]));
        s.set_history(history());
        let texts: Vec<String> = s
            .display_items()
            .iter()
            .map(|i| match &i.kind {
                ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => {
                    text.clone()
                }
                _ => String::new(),
            })
            .collect();
        assert_eq!(
            texts,
            ["first task", "second task", "one", "fix it", "two", "late"]
        );
        let recent = s.recent_messages(2);
        assert_eq!(recent[0].0, Who::Agent);
        assert_eq!(recent[1], (Who::Leader, "late".into()));
    }

    #[test]
    fn activity_line_per_kind() {
        assert_eq!(state().activity_line(40), "");
        assert_eq!(
            line_of(file("f", "/x/src/center.rs", FileOp::Modify), 40),
            "Editing center.rs"
        );
        assert_eq!(
            line_of(file("f", "a/new.rs", FileOp::Add), 40),
            "Creating new.rs"
        );
        assert_eq!(
            line_of(
                running("bash -lc 'cargo build -p roomia-core --release'"),
                40
            ),
            "Building roomia-core"
        );
        assert_eq!(
            line_of(running("sh -c \"cd /x && cat -n /a/b/jobs.rs\""), 40),
            "Reading jobs.rs"
        );
        assert_eq!(line_of(plain(ChatKind::Thinking), 40), "thinking •••");
        assert_eq!(
            line_of(
                cmd("c", "/usr/bin/rm -rf /x/y", CommandStatus::Denied, false),
                40
            ),
            "Denied: rm y"
        );
        assert_eq!(
            line_of(
                cmd("c", "cargo test -p core", CommandStatus::Failed, false),
                40
            ),
            "Failed: Testing core"
        );
        assert_eq!(line_of(agent("a", "\nAll done.\nmore"), 40), "All done.");
    }

    #[test]
    fn activity_line_skips_usage_and_truncates_on_chars() {
        let mut s = state();
        s.apply(read(vec![
            file("f", "weird_ñame_ñame.rs", FileOp::Modify),
            usage(),
        ]));
        assert_eq!(s.activity_line(40), "Editing weird_ñame_ñame.rs");
        assert_eq!(s.activity_line(10), "Editing w…");
        assert_eq!(s.activity_line(0), "");
        s.apply(read(vec![cmd(
            "d",
            "rm -rf build",
            CommandStatus::Denied,
            false,
        )]));
        assert!(s.activity_line(9).starts_with("Denied: "));
    }

    #[test]
    fn is_thinking_until_something_visible_follows() {
        let mut s = state();
        assert!(!s.is_thinking());
        s.apply(read(vec![plain(ChatKind::Thinking)]));
        assert!(s.is_thinking());
        s.apply(read(vec![usage()]));
        assert!(s.is_thinking());
        s.apply(read(vec![agent("a", "hi")]));
        assert!(!s.is_thinking());
    }

    #[test]
    fn old_thinking_markers_are_dropped() {
        let thinking = |id: &str| ChatItem {
            event_id: Some(id.into()),
            ..plain(ChatKind::Thinking)
        };
        let mut s = state();
        assert!(s.is_empty());
        s.apply(read(vec![
            thinking("t1"),
            cmd("c1", "ls", CommandStatus::Completed, false),
            thinking("t2"),
            cmd("c2", "ls", CommandStatus::Completed, false),
            thinking("t3"),
        ]));
        assert!(s.drop_thinking(true));
        assert!(s.is_thinking());
        assert_eq!(s.rows().len(), 2);
        assert!(!s.drop_thinking(true));
        assert!(s.drop_thinking(false));
        assert!(!s.is_thinking());
        assert_eq!(s.rows().len(), 1);
    }

    #[test]
    fn balloon_drops_markup_before_the_cut() {
        let long = "z".repeat(80);
        let text = balloon_text(&format!("```rust\n## **{long}**\n- run `it`\n```"));
        assert_eq!(
            text,
            format!("{}\nrun it", ellipsize(&long, BALLOON_LINE_CHARS))
        );
    }

    #[test]
    fn balloon_trims_to_two_lines_of_70_chars() {
        let mut s = state();
        let long = "z".repeat(100);
        s.apply(read(vec![
            agent("a", "old"),
            agent("b", &format!("{long}\nsecond\nthird")),
        ]));
        let got = s.recent_messages(1);
        assert_eq!(got.len(), 1);
        let lines: Vec<&str> = got[0].1.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].chars().count(), 70);
        assert!(lines[1].ends_with('…'));
        assert_eq!(s.recent_messages(5).len(), 2);
    }

    #[test]
    fn masking_hides_content_and_keeps_roles_and_statuses() {
        let mut s = state();
        s.apply(read(vec![
            agent("a", "secret reply"),
            cmd("c", "cat secrets", CommandStatus::Failed, false),
            file("f", "/etc/passwd", FileOp::Delete),
        ]));
        s.toggle_hide_content();
        let items = s.display_items();
        assert!(matches!(&items[0].kind, ChatKind::AgentMessage { text, .. } if text == MASK));
        assert!(matches!(
            &items[1].kind,
            ChatKind::Command { command, status: CommandStatus::Failed, .. } if command == MASK
        ));
        assert!(matches!(
            &items[2].kind,
            ChatKind::FileChange { path, op: FileOp::Delete, .. } if path == MASK
        ));
        assert_eq!(s.activity_line(40), "Deleting •••");
        assert_eq!(s.recent_messages(1)[0].1, MASK);
        s.toggle_hide_content();
        assert!(matches!(
            &s.display_items()[0].kind,
            ChatKind::AgentMessage { text, .. } if text == "secret reply"
        ));
    }

    #[test]
    fn set_session_preserves_later_jobs_durable_turns_provenance_and_errors() {
        use roomia_core::thread::{Author, DeliveryState, NewTurn, OperationId, ThreadId};

        let dir = tempfile::tempdir().unwrap();
        let thread_id = ThreadId::new("j1").unwrap();
        Thread::append(
            dir.path(),
            &thread_id,
            NewTurn {
                operation: OperationId::new("op-1").unwrap(),
                author: Author::Person,
                text: "follow up".into(),
                state: DeliveryState::Completed,
                strict: false,
                job: Some("j1".into()),
            },
            Utc::now(),
        )
        .unwrap();
        let thread = Thread::load(dir.path(), &thread_id).unwrap().unwrap();

        let part = PromptPartView {
            name: "worktree".into(),
            author: "roomia".into(),
            bytes: 42,
        };
        let mut turns: Vec<ChatTurn> = history()
            .into_iter()
            .map(|entry| ChatTurn {
                provenance: (entry.job_id == "j1").then(|| PromptProvenance {
                    caller: vec![],
                    additions: vec![part.clone()],
                }),
                entry,
            })
            .collect();
        turns.push(ChatTurn {
            entry: HistoryEntry {
                job_id: "j2".into(),
                task: "later task".into(),
                log_path: "/log2".into(),
                started: Utc::now(),
                finished: None,
                usage: Usage::default(),
                revisions: vec![],
            },
            provenance: None,
        });
        let errors = vec![
            SessionReadError::UnreadableTurns {
                thread_id: "j1".into(),
                count: 1,
            },
            SessionReadError::Provenance {
                job_id: "j2".into(),
                error: "missing record".into(),
            },
        ];
        let session = ChatSession {
            turns: turns.clone(),
            threads: vec![thread.clone()],
            errors: errors.clone(),
        };
        assert!(session.is_partial());
        let durable: Vec<_> = session.durable_turns().collect();
        assert_eq!(durable.len(), 1);
        assert_eq!(durable[0].0.id, thread_id);
        assert_eq!(durable[0].1.text, "follow up");
        assert_eq!(errors[0].to_string(), "thread j1 has 1 unreadable turn");
        assert_eq!(
            errors[1].to_string(),
            "could not read prompt provenance for job j2: missing record"
        );

        let mut s = state();
        s.set_session(session);
        assert_eq!(s.session_turns(), turns.as_slice());
        assert_eq!(s.threads(), std::slice::from_ref(&thread));
        assert_eq!(s.session_errors(), errors.as_slice());
        assert!(s.authored_items().iter().any(|row| {
            matches!(
                row,
                AuthoredItem::Item(ChatItem {
                    job_id,
                    kind: ChatKind::LeaderMessage { text },
                    ..
                }) if job_id == "j2" && text == "later task"
            )
        }));
        assert!(s.authored_items().contains(&AuthoredItem::Additions {
            job_id: "j1".into(),
            parts: Some(vec![part]),
        }));

        // Replacing turns directly clears stale threads and partial-read errors.
        s.set_turns(Vec::new());
        assert!(s.threads().is_empty());
        assert!(s.session_errors().is_empty());
    }

    #[test]
    fn follow_tail_and_new_messages() {
        let mut s = state();
        assert!(s.follow_tail && !s.new_messages);
        s.apply(read(vec![agent("a", "1")]));
        assert!(!s.new_messages);
        s.scrolled_up();
        assert!(!s.follow_tail);
        s.apply(read(vec![agent("b", "2")]));
        assert!(s.new_messages);
        s.set_scroll(10.0, false);
        assert!(s.new_messages);
        s.set_scroll(99.0, true);
        assert!(s.follow_tail && !s.new_messages);
        s.scrolled_up();
        s.apply(read(vec![agent("c", "3")]));
        s.follow();
        assert!(s.follow_tail && !s.new_messages);
        assert_eq!(s.key(), (Path::new("/room"), "j1"));
    }

    #[test]
    fn timeline_indexes_stable_identities_across_long_history() {
        let mut s = ChatState::new("/room", "j119", "chairs");
        let mut turns = Vec::new();
        let mut items = Vec::new();
        for n in 0..120usize {
            let job = format!("j{n}");
            turns.push(ChatTurn {
                entry: HistoryEntry {
                    job_id: job.clone(),
                    task: format!("task {n}"),
                    log_path: format!("/log/{n}").into(),
                    started: Utc::now(),
                    finished: None,
                    usage: Usage::default(),
                    revisions: if n % 10 == 0 {
                        vec![Revision {
                            at: Utc::now(),
                            at_offset: Some(15),
                            reason: format!("rev {n}"),
                        }]
                    } else {
                        Vec::new()
                    },
                },
                provenance: (n % 2 == 0).then(|| PromptProvenance {
                    caller: vec![],
                    additions: vec![PromptPartView {
                        name: "context".into(),
                        author: "roomia".into(),
                        bytes: 64,
                    }],
                }),
            });
            items.push(ChatItem {
                job_id: job.clone(),
                offset: 10,
                event_id: Some(format!("c{n}-1")),
                kind: ChatKind::Command {
                    command: "ls".into(),
                    status: CommandStatus::Completed,
                    exit_code: Some(0),
                    deviation: false,
                },
            });
            items.push(ChatItem {
                job_id: job.clone(),
                offset: 12,
                event_id: Some(format!("f{n}-1")),
                kind: ChatKind::FileChange {
                    path: format!("src/file_{n}.rs"),
                    op: FileOp::Modify,
                    additions: Some(1),
                    deletions: Some(0),
                },
            });
            items.push(ChatItem {
                job_id: job,
                offset: 20,
                event_id: Some(format!("a{n}")),
                kind: ChatKind::AgentMessage {
                    text: format!("reply {n}"),
                    final_: true,
                },
            });
        }
        s.set_turns(turns);
        s.apply(read(items));

        let rev = s.timeline().revision();
        assert_eq!(s.row_count(), s.rows().len());
        assert_eq!(s.timeline().revision(), rev);

        // O(1) lookup hits tasks, revisions, folded member items, and messages alike.
        assert_eq!(s.row_index_for_id("task-j0"), Some(0));
        let summary_ix = s.row_index_for_id("c0-1").expect("first command");
        assert_eq!(s.row_index_for_id("f0-1"), Some(summary_ix));
        assert_eq!(s.row_index_for_id("group:c0-1"), Some(summary_ix));
        assert_eq!(s.anchor_id_at(summary_ix), Some("c0-1"));
        assert!(s.row_index_for_id("revision-j0-0").is_some());
        assert!(s.row_index_for_id("task-j119").is_some());
        assert!(s.row_index_for_id("a119").is_some());
        assert_eq!(s.timeline().link_tasks().len(), 120);
        assert_eq!(s.timeline().link_files().len(), 120);
        assert!(
            s.timeline()
                .additions_for("j0", false)
                .is_some_and(|p| p.is_some())
        );
        assert!(
            s.timeline()
                .additions_for("j0", true)
                .is_some_and(|p| p.is_none())
        );
        assert!(s.timeline().additions_for("j1", false).is_none());

        // Event index resolves in place and updates without duplicating rows.
        assert!(s.item_by_event_id("a50").is_some());
        let rows_before = s.row_count();
        s.apply(read(vec![ChatItem {
            job_id: "j50".into(),
            offset: 20,
            event_id: Some("a50".into()),
            kind: ChatKind::AgentMessage {
                text: "updated reply 50".into(),
                final_: true,
            },
        }]));
        assert_eq!(s.row_count(), rows_before);
        assert!(s.timeline().revision() > rev);
        assert!(matches!(
            s.item_by_event_id("a50").map(|i| &i.kind),
            Some(ChatKind::AgentMessage { text, .. }) if text == "updated reply 50"
        ));
    }

    #[test]
    fn toggle_updates_only_the_targeted_row_fingerprint() {
        let mut s = state();
        s.set_turns(vec![ChatTurn {
            entry: HistoryEntry {
                job_id: "j1".into(),
                task: "task one".into(),
                log_path: "/log".into(),
                started: Utc::now(),
                finished: None,
                usage: Usage::default(),
                revisions: vec![],
            },
            provenance: Some(PromptProvenance {
                caller: vec![],
                additions: vec![PromptPartView {
                    name: "worktree".into(),
                    author: "roomia".into(),
                    bytes: 32,
                }],
            }),
        }]);
        s.apply(read(vec![
            cmd("c1", "ls", CommandStatus::Completed, false),
            cmd("c2", "pwd", CommandStatus::Completed, false),
            cmd("c3", "curl x", CommandStatus::Completed, true),
            agent("a1", "done"),
        ]));
        // Rows: 0=task-j1, 1=group:c1(c1,c2), 2=c3, 3=a1.
        assert_eq!(s.row_count(), 4);
        let fingerprints = |s: &ChatState| -> Vec<u64> {
            s.timeline()
                .entries()
                .iter()
                .map(|entry| entry.fingerprint)
                .collect()
        };

        let before = fingerprints(&s);
        let rev0 = s.timeline().revision();
        s.toggle("context:j1");
        let after_context = fingerprints(&s);
        assert!(s.timeline().revision() > rev0);
        assert_ne!(after_context[0], before[0]);
        assert_eq!(after_context[1..], before[1..]);

        s.toggle("activity:c1");
        let after_activity = fingerprints(&s);
        assert_eq!(after_activity[0], after_context[0]);
        assert_ne!(after_activity[1], after_context[1]);
        assert_eq!(after_activity[2..], after_context[2..]);

        s.toggle(&entry_key("c2"));
        let after_entry = fingerprints(&s);
        assert_eq!(after_entry[0], after_activity[0]);
        assert_ne!(after_entry[1], after_activity[1]);
        assert_eq!(after_entry[2..], after_activity[2..]);

        s.toggle("c3");
        let after_cmd = fingerprints(&s);
        assert_eq!(after_cmd[..2], after_entry[..2]);
        assert_ne!(after_cmd[2], after_entry[2]);
        assert_eq!(after_cmd[3], after_entry[3]);
    }

    #[test]
    fn prepend_preserves_stable_identities_and_carries_expanded_into_folds() {
        let mut live = ChatState::new("/room", LEADER_JOB, "");
        live.apply(read(vec![
            ChatItem {
                job_id: LEADER_JOB.into(),
                ..cmd("current", "cargo check", CommandStatus::Completed, false)
            },
            ChatItem {
                job_id: LEADER_JOB.into(),
                ..agent("m1", "looks good")
            },
        ]));
        live.toggle("current");
        assert!(live.is_expanded("current"));

        let earlier = live.prepend(Earlier {
            items: vec![
                ChatItem {
                    job_id: LEADER_JOB.into(),
                    ..agent("m0", "earlier reply")
                },
                ChatItem {
                    job_id: LEADER_JOB.into(),
                    ..cmd("previous", "git status", CommandStatus::Completed, false)
                },
            ],
            before: 12,
        });
        // Rows: 0=m0, 1=group:previous(previous, current), 2=m1.
        assert_eq!(earlier.row_count(), 3);
        assert_eq!(earlier.row_index_for_id("m0"), Some(0));
        assert_eq!(earlier.row_index_for_id("previous"), Some(1));
        assert_eq!(earlier.row_index_for_id("current"), Some(1));
        assert_eq!(earlier.row_index_for_id("m1"), Some(2));
        assert!(earlier.is_expanded("activity:previous"));
        assert!(earlier.is_expanded(&entry_key("current")));
        assert!(!earlier.is_expanded("current"));
    }

    #[test]
    fn event_index_stays_consistent_after_trim_and_drop_thinking() {
        let mut s = state();
        let mut batch: Vec<ChatItem> = (0..520)
            .map(|i| agent(&format!("a{i}"), &format!("msg {i}")))
            .collect();
        batch.push(ChatItem {
            event_id: Some("t1".into()),
            ..plain(ChatKind::Thinking)
        });
        s.apply(read(batch));
        // Oldest items were trimmed by MAX_ITEMS.
        assert!(s.item_by_event_id("a0").is_none());
        assert!(s.item_by_event_id("a519").is_some());
        assert!(s.item_by_event_id("t1").is_some());

        assert!(s.drop_thinking(false));
        assert!(s.item_by_event_id("t1").is_none());
        assert!(s.item_by_event_id("a519").is_some());

        let len_before = s.row_count();
        s.apply(read(vec![agent("a519", "revised")]));
        assert_eq!(s.row_count(), len_before);
        assert!(matches!(
            s.item_by_event_id("a519").map(|i| &i.kind),
            Some(ChatKind::AgentMessage { text, .. }) if text == "revised"
        ));
    }

    #[test]
    fn duplicate_offset_items_without_event_id_get_unique_stable_row_ids() {
        let mut s = state();
        let make = |text: &str| ChatItem {
            job_id: "j1".into(),
            offset: 42,
            event_id: None,
            kind: ChatKind::AgentMessage {
                text: text.into(),
                final_: false,
            },
        };
        s.apply(read(vec![make("first"), make("second")]));
        let entries = s.timeline().entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].row_id, "j1:42");
        assert_eq!(entries[1].row_id, "j1:42#1");
        assert_eq!(s.row_index_for_id("j1:42"), Some(0));
        assert_eq!(s.row_index_for_id("j1:42#1"), Some(1));
    }

    #[test]
    fn a_reply_the_log_already_says_is_not_shown_again() {
        let mut s = state();
        s.apply(read(vec![
            agent("p1", "Looking."),
            agent("p2", "All  done"),
        ]));
        // OpenCode joins the messages of a call and marks none as closing.
        assert!(s.shows_reply("j1", "Looking.\nAll done\n", false));
        assert!(s.shows_reply("j1", "All done", false));
        assert!(!s.shows_reply("j1", "All", false));
        assert!(s.shows_reply("j1", "Looking.\nAll d", true));
        assert!(!s.shows_reply("j1", "Something else", false));
        assert!(!s.shows_reply("j2", "All done", false));
        // With older messages left out, the end of the reply is what can be compared.
        let longer = "Before.\nLooking.\nAll done";
        assert!(!s.shows_reply("j1", longer, false));
        s.earlier_history = true;
        assert!(s.shows_reply("j1", longer, false));

        let mut closing = agent("a", "answer");
        closing.kind = ChatKind::AgentMessage {
            text: "answer".into(),
            final_: true,
        };
        s.apply(read(vec![closing]));
        assert!(s.shows_reply("j1", "Something else", false));
        // The closing answer of an earlier turn does not stand for the next one.
        s.apply(read(vec![agent("b", "next turn")]));
        assert!(!s.shows_reply("j1", "Something else", false));
    }

    #[test]
    fn durable_turns_keep_their_authors_and_do_not_repeat_the_log() {
        let turn = |id: u64, author: &str, text: &str| {
            format!(
                r#"{{"id":{id},"operation":"op-{id}","author":"{author}","text":"{text}","state":"completed"}}"#
            )
        };
        let turns = [
            turn(1, "person", "do it"),
            turn(2, "agent", "done"),
            turn(3, "person", "more"),
            turn(4, "leader", "from the leader"),
            turn(5, "roomia", "note"),
            turn(6, "agent", "saved answer"),
        ]
        .join(",");
        let thread: Thread =
            serde_json::from_str(&format!(r#"{{"id":"j1","turns":[{turns}]}}"#)).unwrap();
        let mut state = ChatState::new("/room", "j1", "chairs");
        state.set_session(ChatSession {
            turns: vec![ChatTurn {
                entry: HistoryEntry {
                    job_id: "j1".into(),
                    task: "do it".into(),
                    log_path: "/room/j1.log".into(),
                    started: Default::default(),
                    finished: None,
                    usage: Default::default(),
                    revisions: Vec::new(),
                },
                provenance: None,
            }],
            threads: vec![thread],
            errors: Vec::new(),
        });
        state.apply(ReadOutcome {
            items: vec![ChatItem {
                job_id: "j1".into(),
                offset: 0,
                event_id: Some("a".into()),
                kind: ChatKind::AgentMessage {
                    text: "done".into(),
                    final_: true,
                },
            }],
            ..ReadOutcome::default()
        });
        let timeline = state.timeline();
        let authors: Vec<ChatAuthor> = timeline
            .rows()
            .iter()
            .filter_map(|row| match row {
                ChatRow::Item { item, .. } => Some(timeline.author_of(item)),
                ChatRow::Summary { .. } => None,
            })
            .collect();
        use ChatAuthor::{Agent, Leader, Roomia, You};
        assert_eq!(authors, [You, Agent, You, Leader, Roomia, Agent]);

        state.forget_job("j1");
        assert!(state.is_empty());
    }
}
