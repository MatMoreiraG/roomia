//! The Merge queue card with no GPUI types: the jobs of the selected room on their way to the
//! branch (the one under test, those waiting, the parked ones), as one line and as the
//! dropdown's entries, and the cache of each job's changed files. Built from core's read-only
//! `RoomView`: the workspace queue's entries, the room's parked merges and the room's jobs for
//! titles, agents and models. Running jobs are not listed.

use std::{collections::HashMap, path::Path};

use chrono::{DateTime, Utc};
use roomia_core::{
    jobs::Status,
    room::Room,
    view::{self, ChangedFile, JobView, MergeQueueView, OutsideKind, QueuedState},
};
use roomia_i18n::t;
use serde_json::Value;

use super::{jobs::title, room::program_of};
use crate::theme::{Color, Theme};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueState {
    /// First in the queue, or in the running batch: its candidate is being tested.
    Testing,
    /// First in the queue, or in the running batch: tested (or nothing to test), moving the
    /// branch.
    Landing,
    Waiting,
    /// Landing is not possible right now; the reason.
    Parked(String),
    /// The job's work reached the branch by another route (issue 123): the landing's line,
    /// `landed outside the queue in 1a2b3c4d by leader session (claude2) at ...; gate skipped`.
    LandedOutside(String, Option<OutsideKind>),
}

impl QueueState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Testing => t("merge.state.testing", "testing"),
            Self::Landing => t("merge.state.landing", "landing"),
            Self::Waiting => t("merge.state.waiting", "waiting"),
            Self::Parked(_) => t("merge.state.parked", "parked"),
            Self::LandedOutside(..) => t("merge.state.landed_outside", "landed outside"),
        }
    }

    /// An entry the queue is working on now.
    pub fn is_head(&self) -> bool {
        matches!(self, Self::Testing | Self::Landing)
    }

    /// The merging and queued colours of the Chairs card; parked as a stopped result.
    pub fn color(&self, theme: &Theme) -> Color {
        let c = &theme.colors;
        match self {
            Self::Testing | Self::Landing => c.accent_3,
            Self::Waiting => c.muted,
            Self::Parked(_) => c.warn,
            Self::LandedOutside(_, kind) => kind_color(*kind, theme),
        }
    }
}

/// A bypass is a warning; a hand landing after a blocked job is only noted.
pub fn kind_color(kind: Option<OutsideKind>, theme: &Theme) -> Color {
    match kind {
        Some(OutsideKind::HandLanding) => theme.colors.muted,
        _ => theme.colors.warn,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MergeEntry {
    pub id: String,
    pub title: String,
    /// Empty when the job's record is neither in the room's snapshot nor readable on disk.
    pub agent: String,
    /// The program behind the agent (`claude`, `codex`...), for its mark; empty without a record.
    pub program: String,
    /// The model the job ran on, when the record names one.
    pub model: Option<String>,
    pub state: QueueState,
    /// Core's phase text of a merging job (`queued behind JOBID`, `testing crates/x`, `fixing
    /// round 2 (120k tokens)`, `merging`), when it has one.
    pub phase: Option<String>,
    /// When the job entered the merge queue, when its record says so.
    pub since: Option<DateTime<Utc>>,
    /// What is right ahead of this entry in the workspace queue: a job id of this room, or
    /// `another room's job`.
    pub ahead: Option<String>,
    /// The sealed job head, when known: the key of its changed files.
    pub head: Option<String>,
    /// The changed files core recorded with a landing outside the queue, so they show even
    /// after the job's checkout is gone.
    pub diff: Option<Diff>,
    /// Under test or landing together with the other entries that have this set.
    pub batch: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MergeSummary {
    /// This room's jobs on their way to the branch: those under test first, then those
    /// waiting in queue order, then the parked ones, then those that landed outside the queue.
    pub entries: Vec<MergeEntry>,
    /// Entries of the workspace queue that belong to other rooms.
    pub other_rooms: usize,
    /// How many entries under test or landing belong to other rooms.
    pub testing_elsewhere: usize,
    /// How many jobs the running batch holds, of all rooms; 0 without one.
    pub batch_size: usize,
    /// The branch the queue lands on; `None` when it could not be read.
    pub branch: Option<String>,
    /// The queue could not be read.
    pub error: Option<String>,
}

impl MergeEntry {
    pub fn diff<'a>(&'a self, diffs: &'a MergeDiffs) -> Option<&'a Diff> {
        self.diff
            .as_ref()
            .or_else(|| diffs.get(self.head.as_deref()?))
    }

    /// Why the entry is where it is, on its way to `branch`: the parked or landed reason, core's
    /// phase text, or else what its place in the queue says.
    fn reason_text(&self, branch: &str) -> String {
        match (&self.state, &self.phase, &self.ahead) {
            (QueueState::Parked(reason) | QueueState::LandedOutside(reason, _), _, _) => {
                reason.clone()
            }
            (_, Some(phase), _) => phase.clone(),
            (QueueState::Testing, ..) => {
                format!("running the room's checks before merging into {branch}")
            }
            (QueueState::Landing, ..) => format!("applying the changes to {branch}"),
            (QueueState::Waiting, _, Some(ahead)) => {
                format!("waiting for {ahead} to land on {branch}")
            }
            (QueueState::Waiting, _, None) => "waiting for the merge queue to take it".into(),
        }
    }
}

impl MergeSummary {
    /// Builds the card's data. An entry whose job is not in `jobs` (an older job, finished long
    /// ago, that is parked or queued) is read from the room's own record, so this blocks on disk
    /// reads for those entries only: call it from a background read, never from a frame.
    pub fn build(queue: &Result<MergeQueueView, String>, room: &Path, jobs: &[JobView]) -> Self {
        Self::build_with(queue, room, jobs, |id| read_job(room, id))
    }

    /// [`Self::build`] with `read` standing in for the room's job record of an id.
    fn build_with(
        queue: &Result<MergeQueueView, String>,
        room: &Path,
        jobs: &[JobView],
        mut read: impl FnMut(&str) -> Option<JobView>,
    ) -> Self {
        let queue = match queue {
            Ok(queue) => queue,
            Err(error) => {
                return Self {
                    error: Some(title(error)),
                    ..Self::default()
                };
            }
        };
        let canonical = room.canonicalize().ok();
        let here = |other: &Path| other == room || canonical.as_deref() == Some(other);
        // Cache failed reads too, so repeated entries never retry within this build.
        let mut loaded: HashMap<&str, Option<JobView>> = HashMap::new();
        let ids = queue
            .entries
            .iter()
            .filter(|queued| here(&queued.room))
            .map(|queued| queued.id.as_str())
            .chain(queue.parked.iter().map(|parked| parked.id.as_str()))
            .chain(
                queue
                    .landed_outside
                    .iter()
                    .map(|outside| outside.id.as_str()),
            );
        for id in ids {
            if !jobs.iter().any(|job| job.id == id) {
                loaded.entry(id).or_insert_with(|| read(id));
            }
        }
        let job = |id: &str| {
            jobs.iter()
                .find(|job| job.id == id)
                .or_else(|| loaded.get(id).and_then(Option::as_ref))
        };
        let entry = |id: &str, state: QueueState, head: Option<String>| {
            let job = job(id);
            MergeEntry {
                id: id.to_owned(),
                title: job.map_or_else(|| id.to_owned(), |job| title(&job.full_task)),
                agent: job.map(agent).unwrap_or_default(),
                program: job
                    .map(|job| program_of(&job.agent).to_owned())
                    .unwrap_or_default(),
                model: job.and_then(|job| job.model.clone()),
                phase: job
                    .filter(|job| job.status == Status::Merging)
                    .and_then(|job| job.phase.clone())
                    .filter(|phase| !phase.trim().is_empty()),
                since: job.and_then(|job| job.merge_started),
                ahead: None,
                state,
                head,
                diff: None,
                batch: false,
            }
        };
        // Issue 123: a job the branch already holds is listed once, as landed outside.
        let outside = |id: &str| queue.landed_outside.iter().any(|landed| landed.id == id);
        let mut entries = Vec::new();
        let mut other_rooms = 0;
        let mut testing_elsewhere = 0;
        // A batch down to one entry (the others already landed) is no longer shown as one.
        let batch_size = Some(queue.entries.iter().filter(|queued| queued.batch).count())
            .filter(|size| *size > 1)
            .unwrap_or_default();
        // The queue's own entries decide what is on its way, so a job of this room is never
        // counted as another room's, whatever the job list holds.
        for (index, queued) in queue.entries.iter().enumerate() {
            let state = match queued.state {
                QueuedState::Testing if index == 0 || queued.batch => QueueState::Testing,
                QueuedState::Landing if index == 0 || queued.batch => QueueState::Landing,
                _ => QueueState::Waiting,
            };
            if here(&queued.room) {
                if outside(&queued.id) {
                    continue;
                }
                let ahead = index.checked_sub(1).map(|index| {
                    let ahead = &queue.entries[index];
                    if here(&ahead.room) {
                        ahead.id.clone()
                    } else {
                        "another room's job".to_owned()
                    }
                });
                entries.push(MergeEntry {
                    ahead,
                    batch: batch_size > 0 && queued.batch,
                    ..entry(&queued.id, state, Some(queued.head.clone()))
                });
            } else {
                other_rooms += 1;
                testing_elsewhere += usize::from(state.is_head());
            }
        }
        // A merging job not (or no longer) in the queue: between entering the merge and its
        // queue entry, or between leaving the queue and its outcome being recorded.
        for job in jobs.iter().filter(|job| job.status == Status::Merging) {
            if !entries.iter().any(|entry| entry.id == job.id) && !outside(&job.id) {
                entries.push(entry(&job.id, QueueState::Waiting, None));
            }
        }
        // Stable: the rest keep the queue's order.
        entries.sort_by_key(|entry| !entry.state.is_head());
        entries.extend(
            queue
                .parked
                .iter()
                .filter(|parked| !outside(&parked.id))
                .map(|parked| {
                    entry(
                        &parked.id,
                        QueueState::Parked(reason(&parked.reason)),
                        parked.head.clone(),
                    )
                }),
        );
        entries.extend(queue.landed_outside.iter().map(|landed| MergeEntry {
            diff: Some(Diff::Ready(landed.outside.files.clone())),
            ..entry(
                &landed.id,
                QueueState::LandedOutside(landed.outside.line(), landed.outside.kind),
                landed.head.clone(),
            )
        }));
        Self {
            entries,
            other_rooms,
            testing_elsewhere,
            batch_size,
            branch: queue.branch.clone(),
            error: None,
        }
    }

    fn count(&self, test: impl Fn(&QueueState) -> bool) -> usize {
        self.entries
            .iter()
            .filter(|entry| test(&entry.state))
            .count()
    }

    /// This room's first entry the queue is working on.
    pub fn head(&self) -> Option<&MergeEntry> {
        self.entries.iter().find(|entry| entry.state.is_head())
    }

    /// Entries waiting for their turn, this room's and the others'.
    pub fn waiting(&self) -> usize {
        let here = self.count(|state| *state == QueueState::Waiting);
        let others = self.other_rooms.saturating_sub(self.testing_elsewhere);
        here + others
    }

    pub fn parked(&self) -> usize {
        self.count(|state| matches!(state, QueueState::Parked(_)))
    }

    pub fn landed_outside(&self) -> usize {
        self.count(|state| matches!(state, QueueState::LandedOutside(..)))
    }

    /// Whether the dropdown has anything to list.
    pub fn has_items(&self) -> bool {
        !self.entries.is_empty() || self.other_rooms > 0
    }

    /// The branch the queue lands on, in words when it could not be read.
    pub fn branch(&self) -> &str {
        self.branch.as_deref().unwrap_or("the branch")
    }

    /// The dropdown's closing line about entries that belong to other rooms, when there are any.
    pub fn other_rooms_line(&self) -> Option<String> {
        let what = match self.other_rooms {
            0 => return None,
            1 => t("merge.other_rooms.one", "1 entry of another room").to_owned(),
            n => t("merge.other_rooms.many", "{count} entries of other rooms")
                .replace("{count}", &n.to_string()),
        };
        Some(match self.testing_elsewhere {
            0 => what,
            1 => t("merge.other_rooms.one_testing", "{entries}, one under test")
                .replace("{entries}", &what),
            n => t(
                "merge.other_rooms.many_testing",
                "{entries}, {count} under test",
            )
            .replace("{entries}", &what)
            .replace("{count}", &n.to_string()),
        })
    }

    /// Entries under test or landing, of this room and the others.
    fn testing(&self) -> usize {
        self.count(QueueState::is_head) + self.testing_elsewhere
    }

    /// Entries still to land: those under test and those waiting, of this room and the others,
    /// and this room's parked ones.
    pub fn queued(&self) -> usize {
        self.testing() + self.waiting() + self.parked()
    }

    /// The bar's line beside the count and the branch: `codex2 testing "Fix the panel" ·
    /// 2 waiting · 1 parked · 1 landed outside`, `4 testing together · 7 waiting` for a batch,
    /// or `no jobs waiting for main` when nothing is on its way, parked or landed outside.
    pub fn line(&self) -> String {
        if let Some(error) = &self.error {
            return t("merge.line.unreadable", "unreadable: {error}").replace("{error}", error);
        }
        let mut parts = Vec::new();
        if self.batch_size > 0 {
            let landing = self
                .head()
                .is_some_and(|entry| entry.state == QueueState::Landing);
            let text = if landing {
                t("merge.line.batch_landing", "{count} landing together")
            } else {
                t("merge.line.batch_testing", "{count} testing together")
            };
            parts.push(text.replace("{count}", &self.batch_size.to_string()));
        } else if let Some(entry) = self.head() {
            let who = if entry.agent.is_empty() {
                entry.id.as_str()
            } else {
                entry.agent.as_str()
            };
            parts.push(format!("{who} {} \"{}\"", entry.state.label(), entry.title));
        } else if self.testing_elsewhere > 0 {
            parts.push(t("merge.line.testing_elsewhere", "another room's job testing").into());
        }
        let mut add = |count: usize, text: &str| {
            if count > 0 {
                parts.push(text.replace("{count}", &count.to_string()));
            }
        };
        add(self.waiting(), t("merge.line.waiting", "{count} waiting"));
        add(self.parked(), t("merge.line.parked", "{count} parked"));
        add(
            self.landed_outside(),
            t("merge.line.landed_outside", "{count} landed outside"),
        );
        if parts.is_empty() {
            t("merge.line.empty", "no jobs waiting for {branch}").replace("{branch}", self.branch())
        } else {
            parts.join(" · ")
        }
    }

    /// The note under an entry: [`MergeEntry::reason_text`], after the batch it is in.
    pub fn why(&self, entry: &MergeEntry) -> String {
        let why = entry.reason_text(self.branch());
        if !entry.batch {
            return why;
        }
        t("merge.why.batch", "batch of {count} · {why}")
            .replace("{count}", &self.batch_size.to_string())
            .replace("{why}", &why)
    }
}

/// One job's record from the room's folder, read-only; `None` when it is gone or unreadable.
fn read_job(room: &Path, id: &str) -> Option<JobView> {
    let room = Room::open(room).ok()?;
    view::job_view(&room, id, Utc::now()).ok()
}

fn agent(job: &JobView) -> String {
    job.account.clone().unwrap_or_else(|| job.agent.clone())
}

/// A parked merge's reason as text: core stores it as a string, older records as an object.
fn reason(value: &Value) -> String {
    match value {
        Value::String(text) => title(text),
        Value::Null => "no reason recorded".into(),
        Value::Object(map) => match map.get("reason") {
            Some(Value::String(text)) => title(text),
            _ => value.to_string(),
        },
        other => other.to_string(),
    }
}

/// The changed files of one sealed job head.
#[derive(Clone, Debug, PartialEq)]
pub enum Diff {
    Loading,
    Ready(Vec<ChangedFile>),
    Failed(String),
}

impl Diff {
    /// `3 files · +120 -8`; binary files count as files without lines.
    pub fn summary(&self) -> String {
        match self {
            Self::Loading => "reading the changes...".into(),
            Self::Failed(error) => format!("changes unreadable: {error}"),
            Self::Ready(files) => {
                let added: u64 = files.iter().filter_map(|file| file.added).sum();
                let removed: u64 = files.iter().filter_map(|file| file.removed).sum();
                let count = match files.len() {
                    1 => "1 file".to_owned(),
                    n => format!("{n} files"),
                };
                format!("{count} · +{added} -{removed}")
            }
        }
    }

    /// The path of each file, in the order of [`Diff::file_lines`].
    pub fn paths(&self) -> Vec<String> {
        match self {
            Self::Ready(files) => files.iter().map(|file| file.path.clone()).collect(),
            _ => Vec::new(),
        }
    }

    /// One line per file: `+12 -3  src/main.rs`, `binary  img.png`.
    pub fn file_lines(&self) -> Vec<String> {
        let Self::Ready(files) = self else {
            return Vec::new();
        };
        files
            .iter()
            .map(|file| match (file.added, file.removed) {
                (Some(added), Some(removed)) => format!("+{added} -{removed}  {}", file.path),
                _ => format!("binary  {}", file.path),
            })
            .collect()
    }
}

/// How a piece of a changes line is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Plain,
    Added,
    Removed,
}

/// Splits a changes line (`3 files · +120 -8`, `+12 -3  src/main.rs`) into spans: each `+N`
/// is `Added`, each `-N` is `Removed`, the rest (spacing included) is `Plain`. The spans join
/// back into the original text.
pub fn diff_spans(text: &str) -> Vec<(&str, DiffKind)> {
    let kind_of = |word: &str| {
        let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
        match (word.strip_prefix('+'), word.strip_prefix('-')) {
            (Some(d), _) if digits(d) => DiffKind::Added,
            (_, Some(d)) if digits(d) => DiffKind::Removed,
            _ => DiffKind::Plain,
        }
    };
    let mut spans: Vec<(&str, DiffKind)> = Vec::new();
    let mut at = 0;
    for word in text.split(' ') {
        let end = at + word.len();
        let kind = kind_of(word);
        if kind == DiffKind::Plain {
            // Plain words and their spaces join the plain run before them.
            let to = (end + 1).min(text.len());
            match spans.last_mut() {
                Some((run, DiffKind::Plain)) => {
                    let from = at - run.len();
                    *run = &text[from..to];
                }
                _ => spans.push((&text[at..to], kind)),
            }
        } else {
            spans.push((&text[at..end], kind));
            if end < text.len() {
                spans.push((&text[end..end + 1], DiffKind::Plain));
            }
        }
        at = end + 1;
    }
    spans.retain(|(run, _)| !run.is_empty());
    spans
}

/// The changed files of the listed jobs, read only while the card is open and kept per sealed
/// head: a head never changes, so it is read once.
#[derive(Debug, Default)]
pub struct MergeDiffs {
    by_head: HashMap<String, Diff>,
}

impl MergeDiffs {
    /// The `(job id, head)` pairs not read yet, now marked as loading.
    pub fn start(&mut self, summary: &MergeSummary) -> Vec<(String, String)> {
        let mut wanted = Vec::new();
        for entry in &summary.entries {
            if entry.diff.is_none()
                && let Some(head) = &entry.head
                && !self.by_head.contains_key(head)
            {
                self.by_head.insert(head.clone(), Diff::Loading);
                wanted.push((entry.id.clone(), head.clone()));
            }
        }
        wanted
    }

    pub fn finish(&mut self, head: &str, read: Result<Vec<ChangedFile>, String>) {
        let diff = match read {
            Ok(files) => Diff::Ready(files),
            Err(error) => Diff::Failed(title(&error)),
        };
        self.by_head.insert(head.to_owned(), diff);
    }

    /// Diffs kept, for the memory log.
    pub fn held(&self) -> usize {
        self.by_head.len()
    }

    pub fn get(&self, head: &str) -> Option<&Diff> {
        self.by_head.get(head)
    }

    /// Forgets heads no listed entry names any more (landed or gone).
    pub fn retain(&mut self, summary: &MergeSummary) {
        self.by_head.retain(|head, _| {
            summary
                .entries
                .iter()
                .any(|entry| entry.head.as_deref() == Some(head.as_str()))
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use roomia_core::view::{ParkedMerge, QueueHead, QueuedMerge};
    use serde_json::json;

    use super::*;

    pub(crate) fn job(id: &str, status: Status) -> JobView {
        JobView {
            id: id.into(),
            chair: None,
            label: String::new(),
            agent: "codex2".into(),
            account: Some("work".into()),
            model: Some("gpt-9".into()),
            model_reason: None,
            effort: None,
            role: None,
            status,
            phase: None,
            waiting_on: None,
            task: String::new(),
            full_task: format!("Task {id}\nmore"),
            checkout: None,
            started: Utc::now(),
            finished: None,
            merge_started: None,
            estimate_minutes: None,
            handoff: false,
            unread: false,
            chair_freed: false,
            stale: false,
            progress: None,
            error: None,
            warnings: Vec::new(),
            message: None,
            quota_attempts: Vec::new(),
            landed_outside: None,
            shell_deviations: None,
            access: None,
            file_wait: None,
            parents: Vec::new(),
            conversation: None,
            prompt_parts: None,
        }
    }

    /// A queue of `(id, room, state)` entries, first in line first.
    pub(crate) fn queue(
        entries: &[(&str, &str, QueuedState)],
        parked: &[(&str, Value)],
    ) -> MergeQueueView {
        MergeQueueView {
            length: entries.len(),
            testing: entries
                .iter()
                .find(|(_, _, state)| *state == QueuedState::Testing)
                .map(|(id, room, _)| QueueHead {
                    id: (*id).into(),
                    room: room.into(),
                }),
            parked: parked
                .iter()
                .map(|(id, reason)| ParkedMerge {
                    id: (*id).into(),
                    reason: reason.clone(),
                    head: Some(format!("head-{id}")),
                })
                .collect(),
            landed_outside: Vec::new(),
            acknowledged_outside: Vec::new(),
            landed_outside_count: 0,
            job_records: 0,
            landed_outside_share: None,
            entries: entries
                .iter()
                .map(|(id, room, state)| QueuedMerge {
                    id: (*id).into(),
                    room: PathBuf::from(room),
                    state: *state,
                    head: format!("head-{id}"),
                    batch: false,
                })
                .collect(),
            branch: Some("main".into()),
        }
    }

    #[test]
    fn an_empty_queue_reads_empty_and_opens_nothing() {
        let summary = MergeSummary::build(&Ok(queue(&[], &[])), Path::new("/r"), &[]);
        assert_eq!(summary.line(), "no jobs waiting for main");
        assert!(!summary.has_items());
        assert_eq!(summary.other_rooms_line(), None);
        let failed = MergeSummary::build(&Err("no state\nfolder".into()), Path::new("/r"), &[]);
        assert_eq!(failed.line(), "unreadable: no state");
        assert!(!failed.has_items());
    }

    #[test]
    fn the_head_comes_first_and_parked_merges_follow() {
        let jobs = [
            job("b", Status::Merging),
            job("a", Status::Merging),
            job("run", Status::Running),
            job("p", Status::Blocked),
        ];
        let summary = MergeSummary::build(
            &Ok(queue(
                &[
                    ("a", "/r", QueuedState::Testing),
                    ("other", "/elsewhere", QueuedState::Queued),
                    ("b", "/r", QueuedState::Queued),
                ],
                &[("p", json!("dirty checkout")), ("gone", Value::Null)],
            )),
            Path::new("/r"),
            &jobs,
        );
        let shown: Vec<_> = summary
            .entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.state.label()))
            .collect();
        // The running job is not on its way to the branch.
        assert_eq!(
            shown,
            [
                ("a", "testing"),
                ("b", "waiting"),
                ("p", "parked"),
                ("gone", "parked")
            ]
        );
        assert_eq!(summary.entries[0].title, "Task a");
        assert_eq!(summary.entries[0].agent, "work");
        assert_eq!(summary.entries[0].model.as_deref(), Some("gpt-9"));
        assert_eq!(summary.entries[0].head.as_deref(), Some("head-a"));
        assert_eq!(
            summary.entries[2].state,
            QueueState::Parked("dirty checkout".into())
        );
        assert_eq!(summary.entries[2].head.as_deref(), Some("head-p"));
        assert_eq!(summary.entries[3].title, "gone");
        assert_eq!(summary.entries[3].agent, "");
        assert_eq!(summary.other_rooms, 1);
        assert_eq!(summary.waiting(), 2);
        assert_eq!(summary.queued(), 5);
        assert_eq!(
            summary.why(&summary.entries[1]),
            "waiting for another room's job to land on main"
        );
        assert_eq!(
            summary.line(),
            "work testing \"Task a\" · 2 waiting · 2 parked"
        );
        assert_eq!(
            summary.other_rooms_line().as_deref(),
            Some("1 entry of another room")
        );
        assert!(summary.has_items());
    }

    /// Issue 108: the queue's own entries say which room a job belongs to. A job of this room
    /// missing from the job list is still named (by its id) and never counted as another
    /// room's; a merging job not in the queue yet waits.
    #[test]
    fn this_rooms_entries_come_from_the_queue_not_the_job_list() {
        let summary = MergeSummary::build(
            &Ok(queue(&[("hidden", "/r", QueuedState::Landing)], &[])),
            Path::new("/r"),
            &[job("entering", Status::Merging)],
        );
        assert_eq!(summary.other_rooms, 0);
        assert_eq!(summary.testing_elsewhere, 0);
        assert_eq!(summary.head().unwrap().id, "hidden");
        assert_eq!(summary.entries[1].state, QueueState::Waiting);
        assert_eq!(summary.entries[1].head, None);
        assert_eq!(summary.line(), "hidden landing \"hidden\" · 1 waiting");
    }

    /// Issue 122: a parked entry of an older job, absent from the loaded job list, takes its
    /// title, agent and model from the job's own record in the room's `jobs` folder.
    #[test]
    fn an_entry_whose_job_is_only_on_disk_reads_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path().join(".roomia");
        let jobs = room.join("jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(room.join("sessions.json"), "{}").unwrap();
        std::fs::write(
            jobs.join("en3ct.json"),
            r#"{"id":"en3ct","status":"blocked","agent":"codex","account":"work2",
                "model":"gpt-7","task":"Fix the panel\nmore","pid":0,
                "started":"2026-12-01T10:00:00Z"}"#,
        )
        .unwrap();
        let view = Ok(queue(
            &[("queued", "/r", QueuedState::Queued)],
            &[("en3ct", json!("branch moved")), ("nofile", Value::Null)],
        ));
        let summary = MergeSummary::build(&view, &room, &[job("queued", Status::Merging)]);
        // The queue entry is in another folder than `room`, so only the parked ones are here.
        let old = summary.entries.iter().find(|e| e.id == "en3ct").unwrap();
        assert_eq!(old.title, "Fix the panel");
        assert_eq!(old.agent, "work2");
        assert_eq!(old.model.as_deref(), Some("gpt-7"));
        assert_eq!(old.state, QueueState::Parked("branch moved".into()));
        // No record anywhere: still the id, no agent.
        let none = summary.entries.iter().find(|e| e.id == "nofile").unwrap();
        assert_eq!(none.title, "nofile");
        assert_eq!(none.agent, "");
    }

    /// A job already in the list is never read from disk, and each missing one is read once.
    #[test]
    fn listed_jobs_are_not_read_again() {
        let mut asked = Vec::new();
        let summary = MergeSummary::build_with(
            &Ok(queue(
                &[("a", "/r", QueuedState::Queued)],
                &[("b", Value::Null), ("b", Value::Null)],
            )),
            Path::new("/r"),
            &[job("a", Status::Merging)],
            |id| {
                asked.push(id.to_owned());
                None
            },
        );
        assert_eq!(asked, ["b"]);
        assert_eq!(summary.entries.len(), 3);
    }

    #[test]
    fn another_rooms_head_is_named_without_its_title() {
        let jobs = [job("mine", Status::Merging)];
        let mut view = queue(
            &[
                ("theirs", "/other", QueuedState::Testing),
                ("mine", "/r", QueuedState::Queued),
            ],
            &[],
        );
        view.branch = None;
        let summary = MergeSummary::build(&Ok(view), Path::new("/r"), &jobs);
        assert_eq!(summary.testing_elsewhere, 1);
        assert_eq!(summary.waiting(), 1);
        assert_eq!(summary.line(), "another room's job testing · 1 waiting");
        assert_eq!(
            summary.other_rooms_line().as_deref(),
            Some("1 entry of another room, one under test")
        );
        assert_eq!(reason(&json!({"reason": "branch moved"})), "branch moved");
        assert_eq!(reason(&json!(3)), "3");
    }

    #[test]
    fn every_member_of_a_batch_is_testing_and_the_line_counts_them() {
        let entries = [
            ("a", "/r", QueuedState::Testing),
            ("b", "/r", QueuedState::Testing),
            ("c", "/r", QueuedState::Testing),
            ("d", "/r", QueuedState::Queued),
        ];
        let mut view = queue(&entries, &[]);
        for queued in &mut view.entries[..3] {
            queued.batch = true;
        }
        let summary = MergeSummary::build(&Ok(view.clone()), Path::new("/r"), &[]);
        let shown: Vec<_> = summary
            .entries
            .iter()
            .map(|entry| (entry.state.label(), entry.batch))
            .collect();
        assert_eq!(
            shown,
            [
                ("testing", true),
                ("testing", true),
                ("testing", true),
                ("waiting", false)
            ]
        );
        assert_eq!(summary.line(), "3 testing together · 1 waiting");
        assert_eq!(summary.queued(), 4);
        assert_eq!(
            summary.why(&summary.entries[1]),
            "batch of 3 · running the room's checks before merging into main"
        );

        // The same batch, seen from another room.
        let elsewhere = MergeSummary::build(&Ok(view), Path::new("/other"), &[]);
        assert_eq!(elsewhere.line(), "3 testing together · 1 waiting");
        assert_eq!(
            elsewhere.other_rooms_line().as_deref(),
            Some("4 entries of other rooms, 3 under test")
        );
    }

    #[test]
    fn diffs_are_read_once_per_head_and_forgotten_when_gone() {
        let jobs = [job("a", Status::Merging)];
        let summary = MergeSummary::build(
            &Ok(queue(&[("a", "/r", QueuedState::Testing)], &[])),
            Path::new("/r"),
            &jobs,
        );
        let mut diffs = MergeDiffs::default();
        assert_eq!(diffs.start(&summary), [("a".into(), "head-a".into())]);
        assert_eq!(diffs.get("head-a"), Some(&Diff::Loading));
        // Already loading: not asked again.
        assert!(diffs.start(&summary).is_empty());
        let file = |path: &str, added, removed| ChangedFile {
            path: path.into(),
            added,
            removed,
        };
        diffs.finish(
            "head-a",
            Ok(vec![
                file("src/a.rs", Some(10), Some(2)),
                file("logo.png", None, None),
            ]),
        );
        let diff = diffs.get("head-a").unwrap();
        assert_eq!(diff.summary(), "2 files · +10 -2");
        assert_eq!(diff.file_lines(), ["+10 -2  src/a.rs", "binary  logo.png"]);
        assert_eq!(diff.paths(), ["src/a.rs", "logo.png"]);
        assert!(diffs.start(&summary).is_empty());
        diffs.retain(&MergeSummary::default());
        assert_eq!(diffs.get("head-a"), None);
        diffs.finish("x", Err("no checkout\nmore".into()));
        assert_eq!(
            diffs.get("x").unwrap().summary(),
            "changes unreadable: no checkout"
        );
    }

    #[test]
    fn diff_spans_colour_added_and_removed_counts() {
        use DiffKind::*;
        assert_eq!(
            diff_spans("+12 -3"),
            [("+12", Added), (" ", Plain), ("-3", Removed)]
        );
        assert_eq!(
            diff_spans("3 files · +120 -8"),
            [
                ("3 files · ", Plain),
                ("+120", Added),
                (" ", Plain),
                ("-8", Removed)
            ]
        );
        let line = "+12 -3  src/main.rs";
        let spans = diff_spans(line);
        assert_eq!(spans.iter().map(|s| s.0).collect::<String>(), line);
        assert_eq!(spans.last(), Some(&("  src/main.rs", Plain)));
        assert_eq!(diff_spans("binary  a-b.png").len(), 1);
        assert!(
            diff_spans("reading the changes...")
                .iter()
                .all(|s| s.1 == Plain)
        );
    }
}
