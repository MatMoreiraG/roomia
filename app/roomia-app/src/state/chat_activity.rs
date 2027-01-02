//! Pure activity folding for chat timelines: groups observed commands, file actions and
//! observed elapsed time into folded activity blocks without inventing reasoning or durations.
//! Plain data with no GPUI types.

#![allow(dead_code)]

use std::{collections::HashSet, time::Duration};

use chrono::{DateTime, Utc};
use roomia_core::chat::{ChatItem, ChatKind, CommandStatus, FileOp};

use super::chat::row_id;

/// An observed chat item paired with an optional wall-clock timestamp.
///
/// Timestamps are only attached when genuinely observed; missing timestamps stay `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedItem {
    pub item: ChatItem,
    pub observed_at: Option<DateTime<Utc>>,
}

impl ObservedItem {
    pub fn new(item: ChatItem, observed_at: Option<DateTime<Utc>>) -> Self {
        Self { item, observed_at }
    }
}

impl From<ChatItem> for ObservedItem {
    fn from(item: ChatItem) -> Self {
        Self {
            item,
            observed_at: None,
        }
    }
}

/// Aggregate status of a folded activity block, derived strictly from its observed entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityStatus {
    /// At least one observed command is still requested or running.
    Running,
    /// No command is running, and at least one command was explicitly denied.
    Denied,
    /// No command is running or denied, and at least one command failed.
    Failed,
    /// No command is running, denied or failed, and at least one command has unknown outcome.
    Unknown,
    /// Every observed entry finished cleanly (or the block holds file actions only).
    Completed,
}

/// One observed command inside a folded activity block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandActivity {
    pub id: String,
    pub job_id: String,
    pub offset: u64,
    pub command: String,
    pub status: CommandStatus,
    pub exit_code: Option<i32>,
    pub deviation: bool,
}

/// One observed file action inside a folded activity block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileActivity {
    pub id: String,
    pub job_id: String,
    pub offset: u64,
    pub path: String,
    pub op: FileOp,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
}

/// One observable action in a folded activity block.
///
/// Only observed commands and file actions are recorded; reasoning text is never invented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityEntry {
    Command(CommandActivity),
    File(FileActivity),
}

impl ActivityEntry {
    /// Stable identifier of this entry for expansion or selection state.
    pub fn id(&self) -> &str {
        match self {
            ActivityEntry::Command(cmd) => &cmd.id,
            ActivityEntry::File(file) => &file.id,
        }
    }

    /// True when this entry represents a failed, denied or unexpected command.
    pub fn is_failure(&self) -> bool {
        match self {
            ActivityEntry::Command(cmd) => {
                matches!(cmd.status, CommandStatus::Failed | CommandStatus::Denied)
            }
            ActivityEntry::File(_) => false,
        }
    }
}

/// Counts derived strictly from the entries of one [`ActivityBlock`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityCounts {
    pub commands: usize,
    pub running_commands: usize,
    pub failed_commands: usize,
    pub denied_commands: usize,
    pub unknown_commands: usize,
    pub deviations: usize,
    pub file_actions: usize,
    pub files_added: usize,
    pub files_modified: usize,
    pub files_deleted: usize,
    pub unique_files: usize,
    pub additions: u64,
    pub deletions: u64,
}

/// One folded block of consecutive observed commands, file actions and optional elapsed time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityBlock {
    /// Stable key derived from the first entry's id (`activity:<entry_id>`).
    pub id: String,
    /// Observed commands and file actions in chronological order.
    pub entries: Vec<ActivityEntry>,
    /// Derived counts for collapsed summary rendering.
    pub counts: ActivityCounts,
    /// Aggregate status across observed commands and file actions.
    pub status: ActivityStatus,
    /// Observed elapsed duration across the block, when timestamps or a turn duration exist.
    pub elapsed: Option<Duration>,
    /// True when a bare `ChatKind::Thinking` marker occurred within this run.
    /// Reasoning text is never invented or stored.
    pub saw_thinking: bool,
}

impl ActivityBlock {
    /// True when at least one command failed or was denied.
    pub fn has_failures(&self) -> bool {
        self.counts.failed_commands > 0 || self.counts.denied_commands > 0
    }

    /// True when any command fell outside the expected shell commands.
    pub fn has_deviations(&self) -> bool {
        self.counts.deviations > 0
    }

    /// True when the block has failures, denials or deviations that deserve visual emphasis.
    pub fn needs_attention(&self) -> bool {
        self.has_failures() || self.has_deviations()
    }

    /// Formats the observed elapsed duration as `m:ss` or `h:mm:ss`, or `None` if unobserved.
    pub fn elapsed_display(&self) -> Option<String> {
        self.elapsed.map(format_elapsed)
    }
}

/// One row of a chat timeline after folding consecutive tool activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldedRow {
    /// A conversational message from the leader or agent.
    Message { id: String, item: ChatItem },
    /// One folded block of observed commands, file actions and optional elapsed time.
    Activity(ActivityBlock),
}

/// Folds consecutive observed commands and file actions between messages into [`ActivityBlock`]s.
///
/// Bare [`ChatKind::Thinking`] markers and [`ChatKind::Usage`] items never split an activity run
/// and never produce synthetic reasoning entries. Elapsed time is computed strictly from the
/// first and last non-decreasing `observed_at` timestamps inside each run, remaining `None` when
/// fewer than two timestamps were observed.
pub fn fold_observed(items: &[ObservedItem]) -> Vec<FoldedRow> {
    let mut rows = Vec::new();
    let mut pending = BlockBuilder::default();

    for observed in items {
        match &observed.item.kind {
            ChatKind::Command { .. } | ChatKind::FileChange { .. } => {
                pending.push(observed);
            }
            ChatKind::Thinking => {
                pending.mark_thinking(observed.observed_at);
            }
            ChatKind::Usage { .. } => {
                // Token counts are metadata and never split activity runs.
            }
            ChatKind::LeaderMessage { .. } | ChatKind::AgentMessage { .. } => {
                if let Some(block) = pending.finish(None) {
                    rows.push(FoldedRow::Activity(block));
                }
                rows.push(FoldedRow::Message {
                    id: row_id(&observed.item),
                    item: observed.item.clone(),
                });
            }
        }
    }

    if let Some(block) = pending.finish(None) {
        rows.push(FoldedRow::Activity(block));
    }

    rows
}

/// Folds consecutive commands and file actions from plain [`ChatItem`]s without timestamps.
/// Every produced [`ActivityBlock`] has `elapsed == None`.
pub fn fold_items(items: &[ChatItem]) -> Vec<FoldedRow> {
    let observed: Vec<ObservedItem> = items.iter().cloned().map(ObservedItem::from).collect();
    fold_observed(&observed)
}

/// Groups all observed commands and file actions from `items` into a single [`ActivityBlock`]
/// with an externally observed `elapsed` duration (for example, a job's measured elapsed time).
///
/// Returns `None` when `items` contains no observed commands or file actions (bare thinking
/// markers alone never fabricate an activity block).
pub fn fold_turn(items: &[ChatItem], elapsed: Option<Duration>) -> Option<ActivityBlock> {
    let mut builder = BlockBuilder::default();
    for item in items {
        match &item.kind {
            ChatKind::Command { .. } | ChatKind::FileChange { .. } => {
                builder.push(&ObservedItem::from(item.clone()));
            }
            ChatKind::Thinking => builder.mark_thinking(None),
            ChatKind::LeaderMessage { .. }
            | ChatKind::AgentMessage { .. }
            | ChatKind::Usage { .. } => {}
        }
    }
    builder.finish(elapsed)
}

/// Formats an observed duration as `m:ss` (under one hour) or `h:mm:ss`.
pub fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[derive(Default)]
struct BlockBuilder {
    entries: Vec<ActivityEntry>,
    first_at: Option<DateTime<Utc>>,
    last_at: Option<DateTime<Utc>>,
    saw_thinking: bool,
}

impl BlockBuilder {
    fn push(&mut self, observed: &ObservedItem) {
        self.record_time(observed.observed_at);
        let id = row_id(&observed.item);
        match &observed.item.kind {
            ChatKind::Command {
                command,
                status,
                exit_code,
                deviation,
            } => {
                self.entries.push(ActivityEntry::Command(CommandActivity {
                    id,
                    job_id: observed.item.job_id.clone(),
                    offset: observed.item.offset,
                    command: command.clone(),
                    status: *status,
                    exit_code: *exit_code,
                    deviation: *deviation,
                }));
            }
            ChatKind::FileChange {
                path,
                op,
                additions,
                deletions,
            } => {
                self.entries.push(ActivityEntry::File(FileActivity {
                    id,
                    job_id: observed.item.job_id.clone(),
                    offset: observed.item.offset,
                    path: path.clone(),
                    op: *op,
                    additions: *additions,
                    deletions: *deletions,
                }));
            }
            _ => {}
        }
    }

    fn mark_thinking(&mut self, at: Option<DateTime<Utc>>) {
        self.saw_thinking = true;
        self.record_time(at);
    }

    fn record_time(&mut self, at: Option<DateTime<Utc>>) {
        let Some(at) = at else {
            return;
        };
        if self.first_at.is_none() {
            self.first_at = Some(at);
        }
        self.last_at = Some(at);
    }

    fn finish(&mut self, explicit_elapsed: Option<Duration>) -> Option<ActivityBlock> {
        let entries = std::mem::take(&mut self.entries);
        let first_at = self.first_at.take();
        let last_at = self.last_at.take();
        let saw_thinking = std::mem::take(&mut self.saw_thinking);

        if entries.is_empty() {
            return None;
        }

        let id = format!("activity:{}", entries[0].id());
        let counts = summarize_counts(&entries);
        let status = derive_status(&counts);
        let elapsed = explicit_elapsed.or_else(|| observed_elapsed(first_at, last_at));

        Some(ActivityBlock {
            id,
            entries,
            counts,
            status,
            elapsed,
            saw_thinking,
        })
    }
}

pub(super) fn observed_elapsed(
    first: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
) -> Option<Duration> {
    let (first, last) = (first?, last?);
    if last <= first {
        return None;
    }
    last.signed_duration_since(first).to_std().ok()
}

fn summarize_counts(entries: &[ActivityEntry]) -> ActivityCounts {
    let mut counts = ActivityCounts::default();
    let mut paths = HashSet::new();

    for entry in entries {
        match entry {
            ActivityEntry::Command(cmd) => {
                counts.commands += 1;
                if cmd.deviation {
                    counts.deviations += 1;
                }
                match cmd.status {
                    CommandStatus::Requested | CommandStatus::Running => {
                        counts.running_commands += 1;
                    }
                    CommandStatus::Failed => counts.failed_commands += 1,
                    CommandStatus::Denied => counts.denied_commands += 1,
                    CommandStatus::Unknown => counts.unknown_commands += 1,
                    CommandStatus::Completed => {}
                }
            }
            ActivityEntry::File(file) => {
                counts.file_actions += 1;
                paths.insert(file.path.as_str());
                match file.op {
                    FileOp::Add => counts.files_added += 1,
                    FileOp::Modify => counts.files_modified += 1,
                    FileOp::Delete => counts.files_deleted += 1,
                }
                if let Some(add) = file.additions {
                    counts.additions = counts.additions.saturating_add(add);
                }
                if let Some(del) = file.deletions {
                    counts.deletions = counts.deletions.saturating_add(del);
                }
            }
        }
    }

    counts.unique_files = paths.len();
    counts
}

fn derive_status(counts: &ActivityCounts) -> ActivityStatus {
    if counts.running_commands > 0 {
        ActivityStatus::Running
    } else if counts.denied_commands > 0 {
        ActivityStatus::Denied
    } else if counts.failed_commands > 0 {
        ActivityStatus::Failed
    } else if counts.unknown_commands > 0 {
        ActivityStatus::Unknown
    } else {
        ActivityStatus::Completed
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::state::chat::{MASK, mask_item};

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + secs, 0)
            .single()
            .expect("valid timestamp")
    }

    fn cmd(
        id: &str,
        command: &str,
        status: CommandStatus,
        exit_code: Option<i32>,
        deviation: bool,
    ) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 10,
            event_id: Some(id.into()),
            kind: ChatKind::Command {
                command: command.into(),
                status,
                exit_code,
                deviation,
            },
        }
    }

    fn file(
        id: &str,
        path: &str,
        op: FileOp,
        additions: Option<u64>,
        deletions: Option<u64>,
    ) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 20,
            event_id: Some(id.into()),
            kind: ChatKind::FileChange {
                path: path.into(),
                op,
                additions,
                deletions,
            },
        }
    }

    fn agent(id: &str, text: &str) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 30,
            event_id: Some(id.into()),
            kind: ChatKind::AgentMessage {
                text: text.into(),
                final_: false,
            },
        }
    }

    fn leader(id: &str, text: &str) -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::LeaderMessage { text: text.into() },
        }
    }

    fn thinking() -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 15,
            event_id: None,
            kind: ChatKind::Thinking,
        }
    }

    fn usage() -> ChatItem {
        ChatItem {
            job_id: "j1".into(),
            offset: 25,
            event_id: None,
            kind: ChatKind::Usage {
                input: Some(100),
                cached: Some(50),
                output: Some(25),
            },
        }
    }

    #[test]
    fn groups_commands_file_actions_and_observed_elapsed_time_into_one_block() {
        let items = vec![
            ObservedItem::new(leader("t1", "Fix tests"), Some(ts(0))),
            ObservedItem::new(thinking(), Some(ts(1))),
            ObservedItem::new(
                cmd(
                    "c1",
                    "cargo check",
                    CommandStatus::Completed,
                    Some(0),
                    false,
                ),
                Some(ts(3)),
            ),
            ObservedItem::new(usage(), Some(ts(4))),
            ObservedItem::new(
                file("f1", "src/lib.rs", FileOp::Modify, Some(12), Some(4)),
                Some(ts(8)),
            ),
            ObservedItem::new(
                file("f2", "src/lib.rs", FileOp::Modify, Some(3), Some(1)),
                Some(ts(10)),
            ),
            ObservedItem::new(
                file("f3", "src/new.rs", FileOp::Add, Some(20), None),
                Some(ts(15)),
            ),
            ObservedItem::new(agent("a1", "Done."), Some(ts(16))),
        ];

        let rows = fold_observed(&items);
        assert_eq!(rows.len(), 3);
        assert!(matches!(&rows[0], FoldedRow::Message { id, .. } if id == "t1"));
        assert!(matches!(&rows[2], FoldedRow::Message { id, .. } if id == "a1"));

        let FoldedRow::Activity(block) = &rows[1] else {
            panic!("expected folded activity block");
        };
        assert_eq!(block.id, "activity:c1");
        assert_eq!(block.entries.len(), 4);
        assert!(block.saw_thinking);
        assert_eq!(block.status, ActivityStatus::Completed);
        assert!(!block.needs_attention());
        assert_eq!(block.elapsed, Some(Duration::from_secs(14)));
        assert_eq!(block.elapsed_display().as_deref(), Some("0:14"));
        assert_eq!(block.counts.commands, 1);
        assert_eq!(block.counts.file_actions, 3);
        assert_eq!(block.counts.files_added, 1);
        assert_eq!(block.counts.files_modified, 2);
        assert_eq!(block.counts.files_deleted, 0);
        assert_eq!(block.counts.unique_files, 2);
        assert_eq!(block.counts.additions, 35);
        assert_eq!(block.counts.deletions, 5);
    }

    #[test]
    fn thinking_only_never_invents_an_activity_block_or_reasoning() {
        let items = vec![
            leader("t1", "Explain"),
            thinking(),
            thinking(),
            usage(),
            agent("a1", "Here is the answer."),
        ];
        let rows = fold_items(&items);
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], FoldedRow::Message { id, .. } if id == "t1"));
        assert!(matches!(&rows[1], FoldedRow::Message { id, .. } if id == "a1"));
        assert!(fold_turn(&[thinking(), usage()], Some(Duration::from_secs(5))).is_none());
    }

    #[test]
    fn elapsed_is_none_without_two_increasing_timestamps() {
        let one_ts = vec![ObservedItem::new(
            cmd("c1", "cargo fmt", CommandStatus::Completed, Some(0), false),
            Some(ts(10)),
        )];
        let rows = fold_observed(&one_ts);
        let FoldedRow::Activity(block) = &rows[0] else {
            panic!("expected activity block");
        };
        assert_eq!(block.elapsed, None);
        assert_eq!(block.elapsed_display(), None);

        let non_increasing = vec![
            ObservedItem::new(
                cmd("c1", "cargo fmt", CommandStatus::Completed, Some(0), false),
                Some(ts(10)),
            ),
            ObservedItem::new(
                cmd(
                    "c2",
                    "cargo check",
                    CommandStatus::Completed,
                    Some(0),
                    false,
                ),
                Some(ts(10)),
            ),
        ];
        let FoldedRow::Activity(block) = &fold_observed(&non_increasing)[0] else {
            panic!("expected activity block");
        };
        assert_eq!(block.elapsed, None);
    }

    #[test]
    fn failure_denial_running_and_deviation_statuses_are_preserved() {
        let failed_turn = fold_turn(
            &[
                cmd("c1", "cargo test", CommandStatus::Failed, Some(101), false),
                file("f1", "src/a.rs", FileOp::Delete, None, Some(10)),
            ],
            Some(Duration::from_secs(65)),
        )
        .expect("activity block");
        assert_eq!(failed_turn.status, ActivityStatus::Failed);
        assert!(failed_turn.has_failures());
        assert!(!failed_turn.has_deviations());
        assert!(failed_turn.needs_attention());
        assert_eq!(failed_turn.counts.failed_commands, 1);
        assert_eq!(failed_turn.counts.files_deleted, 1);
        assert_eq!(failed_turn.elapsed_display().as_deref(), Some("1:05"));

        let denied_turn = fold_turn(
            &[
                cmd("c1", "rm -rf /", CommandStatus::Denied, None, true),
                cmd("c2", "cargo check", CommandStatus::Failed, Some(1), false),
            ],
            None,
        )
        .expect("activity block");
        assert_eq!(denied_turn.status, ActivityStatus::Denied);
        assert!(denied_turn.has_failures());
        assert!(denied_turn.has_deviations());
        assert_eq!(denied_turn.counts.denied_commands, 1);
        assert_eq!(denied_turn.counts.deviations, 1);

        let running_turn = fold_turn(
            &[
                cmd("c1", "cargo check", CommandStatus::Failed, Some(1), false),
                cmd("c2", "cargo test", CommandStatus::Running, None, false),
            ],
            Some(Duration::from_secs(3661)),
        )
        .expect("activity block");
        assert_eq!(running_turn.status, ActivityStatus::Running);
        assert_eq!(running_turn.elapsed_display().as_deref(), Some("1:01:01"));
    }

    #[test]
    fn masked_items_fold_without_leaking_commands_or_paths() {
        let masked = vec![
            mask_item(&cmd(
                "c1",
                "secret-cmd --token xyz",
                CommandStatus::Completed,
                Some(0),
                false,
            )),
            mask_item(&file(
                "f1",
                "secrets/key.pem",
                FileOp::Modify,
                Some(1),
                Some(1),
            )),
        ];
        let block = fold_turn(&masked, Some(Duration::from_secs(9))).expect("block");
        assert_eq!(block.counts.commands, 1);
        assert_eq!(block.counts.file_actions, 1);
        match &block.entries[0] {
            ActivityEntry::Command(c) => assert_eq!(c.command, MASK),
            other => panic!("expected command, got {other:?}"),
        }
        match &block.entries[1] {
            ActivityEntry::File(f) => assert_eq!(f.path, MASK),
            other => panic!("expected file, got {other:?}"),
        }
    }
}
