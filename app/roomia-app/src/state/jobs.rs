//! The Jobs tab with no GPUI types: history rows, their text, the result colours and the side
//! panel with its cache of loaded details. Reads live in `job_read`.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use chrono::{DateTime, Local, Utc};
use roomia_core::{
    admission::MEMORY_WAIT,
    jobs::{BulkReview, Decision, NoDiff, ReviewState, ReviewTags, Status, Verdict, elapsed},
    models::display_name,
    vault::explain_reply::display_report,
    vault::garden::{BATCH_REASON_PREFIX, PENDING_REVIEW_REASON_PREFIX, REVIEW_REASON_PREFIX},
    view::{JobView, QuotaAttemptView, UsageChange},
    workspace::hunks::{LineNote, Unit, line_anchor},
};

use super::{
    chat_format::{self, SpanKind},
    line_input::{LineInput, Outcome},
    merge::Diff,
    room::JobState,
};
use crate::theme::{Color, Theme};

mod words {
    use roomia_i18n::t;

    pub fn no_cause() -> &'static str {
        t("jobs_state.no_cause", "no cause was recorded")
    }
    pub fn stale_job() -> &'static str {
        t(
            "jobs_state.stale_job",
            "the job's process stopped without recording a result",
        )
    }
    pub fn untitled_job() -> &'static str {
        t("room_state.untitled_job", "Untitled job")
    }
    pub fn choice_all() -> &'static str {
        t("jobs_state.choice_all", "all")
    }
    pub fn against_estimate(real: &str, estimate: &str, percent: f64) -> String {
        t(
            "jobs_state.against_estimate",
            "{real} of {estimate} estimated ({percent}%)",
        )
        .replace("{real}", real)
        .replace("{estimate}", estimate)
        .replace("{percent}", &percent.to_string())
    }
    pub fn no_estimate(real: &str) -> String {
        t("jobs_state.no_estimate", "{real}, no estimate").replace("{real}", real)
    }
    pub fn stage_provisional() -> &'static str {
        t("jobs_state.stage_provisional", "provisional")
    }
    pub fn stage_landed() -> &'static str {
        t("jobs_state.stage_landed", "landed")
    }
    pub fn status_done() -> &'static str {
        t("jobs_state.status_done", "done")
    }
    pub fn status_failed() -> &'static str {
        t("jobs_state.status_failed", "failed")
    }
    pub fn status_limit_hit() -> &'static str {
        t("jobs_state.status_limit_hit", "limit hit")
    }
    pub fn status_stopped_at_limit() -> &'static str {
        t("jobs_state.status_stopped_at_limit", "stopped at limit")
    }
    pub fn status_timeout() -> &'static str {
        t("jobs_state.status_timeout", "timeout")
    }
    pub fn status_blocked() -> &'static str {
        t("jobs_state.status_blocked", "blocked")
    }
    pub fn status_running() -> &'static str {
        t("jobs_state.status_running", "running")
    }
    pub fn status_waiting() -> &'static str {
        t("room_state.waiting", "waiting")
    }
    pub fn status_queued() -> &'static str {
        t("room_state.queued", "queued")
    }
    pub fn waiting_for_memory() -> &'static str {
        t("jobs_state.waiting_for_memory", "waiting for memory")
    }
    pub fn status_handoff() -> &'static str {
        t("room_state.handoff", "handoff")
    }
    pub fn status_merging() -> &'static str {
        t("room_state.merging", "merging")
    }
    pub fn and_more(count: usize) -> String {
        t("jobs_state.and_more", "and {count} more").replace("{count}", &count.to_string())
    }
    pub fn shell_deviations(count: usize) -> String {
        t(
            "jobs_state.shell_deviations",
            "Shell commands outside the list ({count})",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn prompt_part_task() -> &'static str {
        t("jobs_state.prompt_part.task", "Task")
    }
    pub fn prompt_part_brief_goal() -> &'static str {
        t("jobs_state.prompt_part.brief_goal", "Goal")
    }
    pub fn prompt_part_brief_decided() -> &'static str {
        t("jobs_state.prompt_part.brief_decided", "Decided")
    }
    pub fn prompt_part_brief_limits() -> &'static str {
        t("jobs_state.prompt_part.brief_limits", "Limits")
    }
    pub fn prompt_part_brief_where() -> &'static str {
        t("jobs_state.prompt_part.brief_where", "Where")
    }
    pub fn prompt_part_brief_done() -> &'static str {
        t("jobs_state.prompt_part.brief_done", "Done when")
    }
    pub fn prompt_part_call_options() -> &'static str {
        t("jobs_state.prompt_part.call_options", "Call options")
    }
    pub fn prompt_part_worktree() -> &'static str {
        t("jobs_state.prompt_part.worktree", "Worktree")
    }
    pub fn prompt_part_saved_work() -> &'static str {
        t("jobs_state.prompt_part.saved_work", "Saved work")
    }
    pub fn prompt_part_pending_work() -> &'static str {
        t("jobs_state.prompt_part.pending_work", "Pending work")
    }
    pub fn prompt_part_previous_session() -> &'static str {
        t(
            "jobs_state.prompt_part.previous_session",
            "Previous session",
        )
    }
    pub fn prompt_part_interruption() -> &'static str {
        t("jobs_state.prompt_part.interruption", "Interruption")
    }
    pub fn prompt_part_vault_pointers() -> &'static str {
        t("jobs_state.prompt_part.vault_pointers", "Vault pointers")
    }
    pub fn prompt_part_vault_draft() -> &'static str {
        t("jobs_state.prompt_part.vault_draft", "Vault draft")
    }
    pub fn prompt_part_stored_facts() -> &'static str {
        t("jobs_state.prompt_part.stored_facts", "Stored facts")
    }
    pub fn prompt_part_automatic_gate() -> &'static str {
        t("jobs_state.prompt_part.automatic_gate", "Automatic gate")
    }
    pub fn prompt_part_report() -> &'static str {
        t("jobs_state.prompt_part.report", "Report")
    }
    pub fn prompt_part_capabilities() -> &'static str {
        t("jobs_state.prompt_part.capabilities", "Capabilities")
    }
    pub fn quota_five_hour() -> &'static str {
        t("jobs_state.quota_five_hour", "5 h")
    }
    pub fn quota_weekly() -> &'static str {
        t("jobs_state.quota_weekly", "weekly")
    }
    pub fn quota_at_start(name: &str, before: f32) -> String {
        t("jobs_state.quota_at_start", "{name} {before}% at start")
            .replace("{name}", name)
            .replace("{before}", &format!("{before:.0}"))
    }
    pub fn quota_no_reading() -> &'static str {
        t("jobs_state.quota_no_reading", "no reading")
    }
    pub fn cost_line(input: &str, cached: &str, output: &str) -> String {
        t(
            "jobs_state.cost_line",
            "Tokens: {input} in · {cached} cached · {output} out",
        )
        .replace("{input}", input)
        .replace("{cached}", cached)
        .replace("{output}", output)
    }
    pub fn verdict_approved() -> &'static str {
        t("jobs_state.verdict_approved", "approved")
    }
    pub fn verdict_sent_back() -> &'static str {
        t("jobs_state.verdict_sent_back", "sent back")
    }
    pub fn verdict_rejected() -> &'static str {
        t("jobs_state.verdict_rejected", "rejected")
    }
    pub fn tag_leader_reviewed() -> &'static str {
        t("jobs_state.tag_leader_reviewed", "leader reviewed")
    }
    pub fn tag_user_reviewed() -> &'static str {
        t("jobs_state.tag_user_reviewed", "user reviewed")
    }
    pub fn tag_not_reviewed() -> &'static str {
        t("jobs_state.tag_not_reviewed", "not reviewed")
    }
    pub fn tag_auto_cleared() -> &'static str {
        t("jobs_state.tag_auto_cleared", "model checked, no person")
    }
    pub fn tag_gardener() -> &'static str {
        t("jobs_state.tag_gardener", "gardener")
    }
    pub fn no_diff_running() -> &'static str {
        t(
            "jobs_state.no_diff_running",
            "No diff yet: the job is still running.",
        )
    }
    pub fn no_diff_unchanged() -> &'static str {
        t(
            "jobs_state.no_diff_unchanged",
            "No diff: the job changed no files.",
        )
    }
    pub fn no_diff_not_kept() -> &'static str {
        t(
            "jobs_state.no_diff_not_kept",
            "No diff: roomia kept none for this job.",
        )
    }
}

/// The colour role of a review tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagKind {
    Leader,
    User,
    NotReviewed,
    /// Not reviewed by a person; the automatic reviewer cleared it (#226).
    AutoCleared,
}

impl TagKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Leader => words::tag_leader_reviewed(),
            Self::User => words::tag_user_reviewed(),
            Self::NotReviewed => words::tag_not_reviewed(),
            Self::AutoCleared => words::tag_auto_cleared(),
        }
    }

    pub fn color(self, theme: &Theme) -> Color {
        let c = &theme.colors;
        match self {
            Self::Leader => c.accent_3,
            Self::User => c.good,
            Self::NotReviewed => c.warn,
            Self::AutoCleared => c.faint,
        }
    }

    /// The tags to draw, the leader's before the user's.
    pub fn list(tags: ReviewTags) -> impl Iterator<Item = Self> {
        [
            (tags.leader, Self::Leader),
            (tags.user, Self::User),
            (tags.not_reviewed && !tags.auto_cleared, Self::NotReviewed),
            (tags.auto_cleared, Self::AutoCleared),
        ]
        .into_iter()
        .filter_map(|(on, tag)| on.then_some(tag))
    }
}

/// The tag of a job the gardener started (#255).
pub fn gardener_label() -> &'static str {
    words::tag_gardener()
}

/// Whether the job record (`jobs/ID.json`) gives a gardener's reason for the job; the job view
/// does not carry it.
pub fn is_gardener(record: &[u8]) -> bool {
    let Ok(record) = serde_json::from_slice::<serde_json::Value>(record) else {
        return false;
    };
    record["outside_plan_reason"]
        .as_str()
        .is_some_and(|reason| {
            [
                BATCH_REASON_PREFIX,
                REVIEW_REASON_PREFIX,
                PENDING_REVIEW_REASON_PREFIX,
            ]
            .iter()
            .any(|prefix| reason.starts_with(prefix))
        })
}

/// Why "Open diff" is disabled.
pub fn no_diff_reason(why: NoDiff) -> &'static str {
    match why {
        NoDiff::StillRunning => words::no_diff_running(),
        NoDiff::NothingChanged => words::no_diff_unchanged(),
        NoDiff::NotKept => words::no_diff_not_kept(),
    }
}

/// The longest line drawn, in characters: a minified file would stall the text layout.
const DIFF_LINE_CHARS: usize = 4_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    /// A file header line.
    File,
    Hunk,
    Added,
    Removed,
    Plain,
}

/// A diff split into lines once, off the UI thread, so that only visible rows cost anything.
#[derive(Debug, PartialEq)]
pub struct DiffDoc {
    pub commit: String,
    /// What Mark as reviewed and Approve hand back to core.
    pub receipt: String,
    text: String,
    lines: Vec<(Range<usize>, LineKind)>,
    /// The longest line's position, which sets the width the list scrolls sideways.
    pub longest: usize,
    /// The changes that can be picked one by one (#170): those an approval of a waiting job can
    /// leave out, or with `landed` those a revert can take back.
    pub units: Vec<Unit>,
    /// `units` are changes of a landed job.
    pub landed: bool,
}

impl DiffDoc {
    /// This diff with the changes of it that can be dropped.
    pub fn with_units(mut self, units: Vec<Unit>) -> Self {
        self.units = units;
        self
    }

    /// This diff of a landed job with the changes of it that can be reverted.
    pub fn with_landed_units(mut self, units: Vec<Unit>) -> Self {
        self.landed = true;
        self.with_units(units)
    }

    /// The change line `ix` belongs to.
    pub fn unit_at(&self, ix: usize) -> Option<&Unit> {
        self.units.iter().find(|unit| unit.covers(ix))
    }

    /// The change line `ix` is the first line of, where its keep or drop control goes.
    pub fn unit_from(&self, ix: usize) -> Option<&Unit> {
        self.units
            .iter()
            .find(|unit| unit.spans.first().is_some_and(|span| span.start == ix))
    }

    /// Line `ix` as it is in the diff, without its line end; empty past the last one.
    fn raw(&self, ix: usize) -> &str {
        self.lines
            .get(ix)
            .map_or("", |(range, _)| &self.text[range.clone()])
    }

    /// The file and line a note on line `ix` names, without the note's text. A landed job takes
    /// no notes: nothing is sent back.
    pub fn place(&self, ix: usize) -> Option<LineNote> {
        if self.landed {
            return None;
        }
        let anchor = line_anchor(|line| self.raw(line), ix)?;
        let span = self
            .unit_at(ix)?
            .spans
            .iter()
            .find(|span| (span.start..span.end).contains(&ix))?;
        Some(LineNote {
            path: span.path.clone(),
            line: anchor.line,
            removed: anchor.removed,
            text: String::new(),
        })
    }

    pub fn new(commit: String, receipt: String, text: String) -> Self {
        let mut lines = Vec::new();
        let (mut start, mut in_hunk) = (0, false);
        let (mut longest, mut longest_len) = (0, 0);
        for raw in text.split_inclusive('\n') {
            let line = raw.trim_end_matches(['\n', '\r']);
            let kind = if line.starts_with("diff --git ") {
                in_hunk = false;
                LineKind::File
            } else if line.starts_with("@@") {
                in_hunk = true;
                LineKind::Hunk
            } else if !in_hunk {
                LineKind::File
            } else if line.starts_with('+') {
                LineKind::Added
            } else if line.starts_with('-') {
                LineKind::Removed
            } else {
                LineKind::Plain
            };
            if line.len() > longest_len {
                (longest, longest_len) = (lines.len(), line.len());
            }
            lines.push((start..start + line.len(), kind));
            start += raw.len();
        }
        Self {
            commit,
            receipt,
            text,
            lines,
            longest,
            units: Vec::new(),
            landed: false,
        }
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Line `ix` as drawn: tabs widened, and cut past [`DIFF_LINE_CHARS`].
    pub fn line(&self, ix: usize) -> Option<(String, LineKind)> {
        let (range, kind) = self.lines.get(ix)?;
        let line = &self.text[range.clone()];
        let mut shown = match line.char_indices().nth(DIFF_LINE_CHARS) {
            Some((end, _)) => format!("{}…", &line[..end]),
            None => line.to_owned(),
        };
        if shown.contains('\t') {
            shown = shown.replace('\t', "    ");
        }
        Some((shown, *kind))
    }
}

/// What the user picked on one commit of one job's diff: the changes to drop, or of a landed
/// job to revert, and the notes on its lines. It outlives the diff view, so closing it loses
/// nothing.
#[derive(Debug, Default)]
pub struct Marks {
    commit: String,
    /// Picked on the diff of the landed job.
    landed: bool,
    dropped: BTreeSet<usize>,
    /// How many changes the diff has.
    units: usize,
    /// By line of the diff, so they are read in the diff's order.
    notes: BTreeMap<usize, LineNote>,
    /// The line whose note is being typed.
    editing: Option<(usize, LineNote)>,
    pub input: LineInput,
}

impl Marks {
    fn of(doc: &DiffDoc) -> Self {
        Self {
            commit: doc.commit.clone(),
            landed: doc.landed,
            units: doc.units.len(),
            ..Self::default()
        }
    }

    /// The ids of the changes to drop, as an approval takes them.
    pub fn dropped(&self) -> Vec<usize> {
        self.dropped.iter().copied().collect()
    }

    pub fn is_dropped(&self, unit: usize) -> bool {
        self.dropped.contains(&unit)
    }

    /// The ids of the changes to revert. What was dropped while the job waited for review is
    /// not a choice to revert it.
    pub fn to_revert(&self) -> Vec<usize> {
        if self.landed {
            self.dropped()
        } else {
            Vec::new()
        }
    }

    /// Nothing would land, so only a rejection makes sense.
    pub fn drops_everything(&self) -> bool {
        self.units > 0 && self.dropped.len() >= self.units
    }

    pub fn toggle_drop(&mut self, unit: usize) {
        if !self.dropped.remove(&unit) {
            self.dropped.insert(unit);
        }
    }

    /// The line notes, in the diff's order, with the one being typed as it reads now, so what
    /// is on screen is what gets sent.
    pub fn notes(&self) -> Vec<LineNote> {
        let mut notes = self.notes.clone();
        if let Some((line, note)) = &self.editing {
            let text = self.input.text().trim().to_owned();
            if text.is_empty() {
                notes.remove(line);
            } else {
                notes.insert(
                    *line,
                    LineNote {
                        text,
                        ..note.clone()
                    },
                );
            }
        }
        notes.into_values().collect()
    }

    pub fn has_note(&self, line: usize) -> bool {
        self.notes.contains_key(&line)
    }

    /// The line being written on and its `FILE:LINE`.
    pub fn editing(&self) -> Option<(usize, String)> {
        self.editing
            .as_ref()
            .map(|(line, note)| (*line, note.place()))
    }

    /// Opens the note of line `ix`, keeping what was typed on the line left behind. Returns
    /// whether the line can take a note.
    pub fn edit(&mut self, doc: &DiffDoc, ix: usize) -> bool {
        let Some(place) = doc.place(ix) else {
            return false;
        };
        if self.editing.as_ref().is_some_and(|(line, _)| *line == ix) {
            return true;
        }
        self.save_note();
        self.input = LineInput::new(self.notes.get(&ix).map_or("", |note| &note.text));
        self.editing = Some((ix, place));
        true
    }

    /// Keeps the typed note; an empty one removes the line's note.
    pub fn save_note(&mut self) {
        let Some((line, mut note)) = self.editing.take() else {
            return;
        };
        note.text = self.input.text().trim().to_owned();
        if note.text.is_empty() {
            self.notes.remove(&line);
        } else {
            self.notes.insert(line, note);
        }
        self.input = LineInput::default();
    }

    /// Leaves the line's note as it was.
    pub fn cancel_note(&mut self) {
        self.editing = None;
        self.input = LineInput::default();
    }
}

/// The diff view over the history list.
#[derive(Clone, Debug, PartialEq)]
pub enum DiffLoad {
    Loading,
    Ready(Arc<DiffDoc>),
    Failed(String),
}

/// A diff that was on screen, and the job's status then.
#[derive(Debug)]
struct Shown {
    receipt: String,
    status: Option<Status>,
}

/// Where a job's work is, when the status word does not say it (#350).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The agent stopped: reply and diff readable, not tested, not on the room branch.
    Provisional,
    /// A finished job whose work is on the room branch.
    Landed,
}

impl Stage {
    /// From the job record (`jobs/ID.json`), as the job view does not carry it. `status` is the
    /// view's, so a job whose process died is not provisional any more.
    pub fn of(status: Status, record: &[u8]) -> Option<Self> {
        let record: serde_json::Value = serde_json::from_slice(record).ok()?;
        match status {
            // The statuses in which core lets a provisional result be read.
            Status::Running | Status::Waiting | Status::Merging => {
                (record["provisional"].is_object() && record["stopping"] != true)
                    .then_some(Self::Provisional)
            }
            Status::Done => matches!(
                record["merge"]["state"].as_str(),
                Some("accepted" | "accepted_unverified" | "landed_outside")
            )
            .then_some(Self::Landed),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Provisional => words::stage_provisional(),
            Self::Landed => words::stage_landed(),
        }
    }
}

/// One line of the history list.
#[derive(Clone, Debug, PartialEq)]
pub struct JobRow {
    pub id: String,
    pub status: Status,
    pub landed_outside: bool,
    pub agent: String,
    /// Empty when the job named no model.
    pub model: String,
    pub title: String,
    /// The task's whole first line, which the text filter also searches.
    pub headline: String,
    /// Why a job that did not finish stopped, in one line.
    pub cause: Option<String>,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub merge_started: Option<DateTime<Utc>>,
    /// Core's phase text of a running or merging job: `queued behind JOBID`, `testing
    /// crates/x`, `fixing round 2 (120k tokens)`, `merging`.
    pub phase: Option<String>,
    /// Set by `job_read::history` from the job record.
    pub stage: Option<Stage>,
    /// Set like `stage`: the review tags and whether there is a diff to open.
    pub review: Option<ReviewState>,
    /// Set like `stage`: see [`is_gardener`].
    pub gardener: bool,
}

impl JobRow {
    pub fn from_view(job: &JobView) -> Self {
        Self {
            id: job.id.clone(),
            status: job.status,
            landed_outside: job.landed_outside.is_some(),
            agent: job.agent.clone(),
            model: job.model.clone().unwrap_or_default(),
            title: title(&job.full_task),
            headline: job
                .full_task
                .lines()
                .map(plain)
                .find(|line| !line.is_empty())
                .unwrap_or_default(),
            cause: job
                .error
                .as_deref()
                .filter(|_| {
                    matches!(
                        job.status,
                        Status::Failed
                            | Status::Timeout
                            | Status::LimitHit
                            | Status::StoppedAtLimit
                    )
                })
                .map(cause),
            started: job.started,
            finished: job.finished,
            merge_started: job.merge_started,
            phase: job.phase.clone(),
            stage: None,
            review: None,
            gardener: false,
        }
    }

    pub fn tags(&self) -> ReviewTags {
        self.review
            .as_ref()
            .map(|review| review.tags)
            .unwrap_or_default()
    }

    pub fn seconds(&self, now: DateTime<Utc>) -> i64 {
        elapsed(
            self.status,
            self.started,
            self.finished,
            self.merge_started,
            now,
        )
    }

    /// What the row shows as the job's state: `provisional`, with the phase text of a merging
    /// job; `landed`; else the phase text of a merging job or the status's word. A queued job
    /// that waits for memory says so.
    pub fn state_text(&self) -> Cow<'_, str> {
        let waits_for_memory = self.status == Status::Queued
            && self
                .phase
                .as_deref()
                .is_some_and(|phase| phase.starts_with(MEMORY_WAIT));
        if waits_for_memory {
            return words::waiting_for_memory().into();
        }
        let merge_phase = self
            .phase
            .as_deref()
            .filter(|phase| self.status == Status::Merging && !phase.trim().is_empty());
        match (self.stage, merge_phase) {
            (Some(stage @ Stage::Provisional), Some(phase)) => {
                format!("{} · {phase}", stage.label()).into()
            }
            (Some(stage @ Stage::Provisional), None) => stage.label().into(),
            // A landing outside the queue has its own mark on the row.
            (Some(stage @ Stage::Landed), _) if !self.landed_outside => stage.label().into(),
            (_, Some(phase)) => phase.into(),
            _ => result_label(self.status).into(),
        }
    }
}

/// How a header line that every task of one plan repeats starts, in lower case.
const HEADER_LABELS: [&str; 4] = ["project:", "repository:", "repo:", "workspace:"];

/// A job's short title: the first line of its task without markup that is not a shared header
/// such as `Project: ...` (unless there is no other), with long paths cut to the file name and
/// the phrases that many tasks share left out, so jobs can be told apart.
pub fn title(task: &str) -> String {
    let lines = || task.lines().map(plain).filter(|line| !line.is_empty());
    let is_header = |line: &String| {
        let lower = line.to_ascii_lowercase();
        HEADER_LABELS.iter().any(|label| lower.starts_with(label))
    };
    let line = lines()
        .find(|line| !is_header(line))
        .or_else(|| lines().next())
        .unwrap_or_default();
    let line = cut_boilerplate(&shorten_paths(&line));
    let line = line.trim_end_matches(['.', ':', ',', ';', ' ']);
    if line.is_empty() {
        words::untitled_job().into()
    } else {
        line.to_owned()
    }
}

/// One line of text without its Markdown marks, with runs of spaces folded.
pub fn plain(line: &str) -> String {
    let mut rest = line.trim();
    loop {
        let next = rest.trim_start_matches(['#', '>']).trim_start();
        let next = ["- ", "* ", "+ ", "```"]
            .iter()
            .find_map(|mark| next.strip_prefix(mark))
            .unwrap_or(next)
            .trim_start();
        if next == rest {
            break;
        }
        rest = next;
    }
    // `[text](target)` reads as its text.
    let mut text = String::new();
    while let Some((head, tail)) = rest.split_once("](") {
        let (Some(open), Some(close)) = (head.rfind('['), tail.find(')')) else {
            break;
        };
        text.push_str(&head[..open]);
        text.push_str(&head[open + 1..]);
        rest = &tail[close + 1..];
    }
    text.push_str(rest);
    let text = text.replace('`', "").replace("**", "");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cuts `text` to `max` characters at the end of a word, ending in `…` when it was cut.
pub fn clip_words(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let end = text
        .char_indices()
        .nth(max - 1)
        .map_or(text.len(), |(at, _)| at);
    let mut head = &text[..end];
    // A single word longer than the room there is can only be cut inside.
    if !text[end..].starts_with(' ')
        && let Some(space) = head.rfind(' ')
    {
        head = &head[..space];
    }
    let head = head.trim_end_matches([' ', '.', ',', ';', ':', '·', '-', '(']);
    format!("{head}…")
}

/// Cuts the folders of each long path in `line`, keeping what tells it apart.
fn shorten_paths(line: &str) -> String {
    let short = |word: &str| {
        let core = word
            .trim_start_matches(['(', '[', '"', '\''])
            .trim_end_matches([')', ']', '"', '\'', ',', ';', ':', '.']);
        let rooted = core.starts_with(['/', '~']);
        let long = core.len() > 24 || (core.matches('/').count() >= 2 && core.contains('.'));
        if !core.contains('/') || core.contains("://") || !(rooted || long) {
            return word.to_owned();
        }
        let parts: Vec<&str> = core.split('/').filter(|part| !part.is_empty()).collect();
        let Some(&name) = parts.last() else {
            return word.to_owned();
        };
        // A name that many folders have needs its folder.
        let generic = matches!(name, "mod.rs" | "lib.rs" | "main.rs") || name.starts_with("index.");
        let kept = parts.len().saturating_sub(if generic { 2 } else { 1 });
        word.replacen(core, &parts[kept..].join("/"), 1)
    };
    line.split(' ').map(short).collect::<Vec<_>>().join(" ")
}

/// Leaves out the phrases that tasks written from one template share.
fn cut_boilerplate(line: &str) -> String {
    let mut line = line.to_owned();
    // ASCII lowering keeps every byte offset.
    let lower = line.to_ascii_lowercase();
    if lower.starts_with("in the ")
        && let Some(comma) = lower.find(", ")
        && ["project", "repository", "checkout"]
            .iter()
            .any(|word| lower[..comma].contains(word))
    {
        let mut rest = line[comma + 2..].chars();
        if let Some(first) = rest.next() {
            line = first.to_uppercase().chain(rest).collect();
        }
    }
    for marker in [
        " exactly as specified",
        " exactly as described",
        " as specified in ",
        " as described in ",
    ] {
        if let Some(at) = line.to_ascii_lowercase().find(marker)
            && line[..at].split_whitespace().count() >= 2
        {
            line.truncate(at);
        }
    }
    let lower = line.to_ascii_lowercase();
    if let Some(at) = lower.find(" of the ") {
        let mut end = at + " of the ".len();
        for word in lower[end..].split(' ').take(3) {
            end += word.len();
            if matches!(
                word.trim_end_matches(['.', ',', ':', ';']),
                "project" | "repository"
            ) {
                end -= word.len() - word.trim_end_matches(['.', ',', ':', ';']).len();
                line.replace_range(at..end, "");
                break;
            }
            end += 1;
        }
    }
    line
}

/// How `Worktree::recovery` in core starts the text it puts before the cause of a failure.
const RETAINED: &str = "Job worktree retained at ";
/// Most characters of a failure's cause.
const CAUSE_CHARS: usize = 160;

/// How core starts its note of the files a failed job left (`activity::failure_note`); the list
/// and the cause follow, each after `: `.
const LEFT_FILES: &str = "The job changed or created these files before it failed";
/// What core's errors say when it could not tell whether the job changed anything.
const UNKNOWN_CHANGES: [&str; 2] = ["could not compare changes", "could not snapshot"];

/// Where the recovery steps that start `text` end, and where what follows them starts.
fn recovery_end(text: &str) -> Option<(usize, usize)> {
    ["`.: ", " has landed.: "]
        .iter()
        .filter_map(|mark| {
            text.find(mark)
                .map(|at| (at + mark.len() - 2, at + mark.len()))
        })
        .min()
}

/// Whether a failed job's error says that its checkout was kept.
pub fn kept_checkout(error: &str) -> bool {
    error.contains(RETAINED)
}

/// Why a job failed, in one line: what follows the recovery steps of a kept checkout, without
/// markup or long paths.
pub fn cause(error: &str) -> String {
    let mut text = error.trim();
    while let Some(start) = text.find(RETAINED) {
        match recovery_end(&text[start..]) {
            Some((_, after)) => text = &text[start + after..],
            None => {
                text = text[..start].trim_end_matches([':', ' ']);
                break;
            }
        }
    }
    if text.starts_with(LEFT_FILES)
        && let Some((_, after)) = text.split_once(": ")
        && let Some((_, after)) = after.split_once(": ")
    {
        text = after;
    }
    // A note about the model list comes before the cause and is not it.
    if let Some(at) = text.find("no model list available to verify")
        && let Some(end) = text[at..].find("\".: ")
    {
        text = &text[at + end + 4..];
    }
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return words::no_cause().into();
    };
    let mut line = first.to_owned();
    // A heading says nothing without the line under it.
    if first.ends_with(':')
        && let Some(next) = lines.next()
    {
        line = format!("{first} {next}");
    }
    let line = line.replace(
        " (observed during the call; concurrent changes may be involved)",
        "",
    );
    if line == "stale job: runner exited without recording a result" {
        return words::stale_job().into();
    }
    clip_words(&shorten_paths(&plain(&line)), CAUSE_CHARS)
}

/// The whole error for the details of a failed job. With nothing to save, the git commands that
/// would save the work are left out.
pub fn technical(error: &str, nothing_to_save: bool) -> String {
    let mut rest = error.trim();
    if !nothing_to_save {
        return rest.to_owned();
    }
    let mut out = String::new();
    while let Some(start) = rest.find(RETAINED) {
        out.push_str(&rest[..start]);
        let block = &rest[start..];
        let kept = block.lines().next().unwrap_or_default();
        out.push_str(kept.trim_end_matches('.'));
        let Some((end, _)) = recovery_end(block) else {
            return out;
        };
        rest = &block[end..];
    }
    out.push_str(rest);
    out
}

/// From the job record (`jobs/ID.json`): the job changed no file and sealed no commit. False
/// when its error says that files were left, or that core could not tell.
pub fn nothing_to_save(record: &[u8]) -> bool {
    let Ok(record) = serde_json::from_slice::<serde_json::Value>(record) else {
        return false;
    };
    let error = record["error"].as_str().unwrap_or_default();
    !error.contains(LEFT_FILES)
        && !UNKNOWN_CHANGES.iter().any(|sign| error.contains(sign))
        && record["changes"]
            .as_str()
            .is_none_or(|changes| changes.trim().is_empty())
        && record["provisional"].is_null()
        && record["stop"].is_null()
        && record["merge"]["head"].is_null()
}

/// A short duration for rows and the panel: `42s`, `3m 05s`, `2h 07m`.
pub fn duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Real time against the estimate: `16m 23s of 25m estimated (66%)`.
pub fn against_estimate(seconds: i64, estimate_minutes: Option<f64>) -> String {
    let real = duration(seconds);
    match estimate_minutes.filter(|minutes| minutes.is_finite() && *minutes > 0.0) {
        Some(minutes) => {
            let estimate = duration((minutes * 60.0).round() as i64);
            let percent = (seconds.max(0) as f64 / (minutes * 60.0) * 100.0).round();
            words::against_estimate(&real, &estimate, percent)
        }
        None => words::no_estimate(&real),
    }
}

/// A moment in local time, with the date.
pub fn local_time(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// A list row's moment in local time: `12-01 14:05`.
pub fn short_time(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local).format("%m-%d %H:%M").to_string()
}

/// The report's first line: the result and, when the job did not end well, why.
pub fn outcome_line(
    status: Status,
    stage: Option<Stage>,
    landed_outside: bool,
    error: Option<&str>,
) -> String {
    let result = match stage {
        _ if landed_outside => return result_label(Status::Done).to_owned(),
        Some(Stage::Landed) => format!("{} · {}", result_label(status), Stage::Landed.label()),
        Some(stage) => stage.label().to_owned(),
        None => result_label(status).to_owned(),
    };
    let why = error.filter(|error| !error.trim().is_empty()).map(cause);
    match why {
        Some(why) => format!("{result}: {why}"),
        None => result,
    }
}

/// The labels of an agent's report.
const REPORT_LABELS: [&str; 5] = ["done", "left", "went wrong", "learned", "decisions"];

/// The label a line of a reply opens, with the text after it: `Done: x`, `- **Left:** y`,
/// `## Done`.
fn report_label(line: &str) -> Option<(usize, &str)> {
    let heading = line.trim_start().starts_with('#');
    let line = line.trim_start_matches(['#', '-', '*', ' ', '\t']);
    REPORT_LABELS.iter().enumerate().find_map(|(ix, label)| {
        let head = line.get(..label.len())?;
        if !head.eq_ignore_ascii_case(label) {
            return None;
        }
        let rest = line[label.len()..].trim_start_matches('*');
        match rest.strip_prefix(':') {
            Some(rest) => Some((ix, rest.trim_start_matches('*').trim())),
            None => (heading && rest.trim().is_empty()).then_some((ix, "")),
        }
    })
}

/// The agent's own Done and Left text from its final reply.
pub fn done_and_left(reply: &str) -> (Option<String>, Option<String>) {
    let mut found: [Vec<&str>; 2] = Default::default();
    let mut current = None;
    let reply = display_report(reply);
    // Lines of a fenced block are kept as written: no labels, headings or dropped blank lines.
    let fences: Vec<_> = chat_format::parse(reply)
        .into_iter()
        .filter(|span| matches!(span.kind, SpanKind::FencedCode { .. }))
        .map(|span| span.range)
        .collect();
    let mut offset = 0;
    for whole in reply.split_inclusive('\n') {
        let fenced = fences.iter().any(|fence| fence.contains(&offset));
        offset += whole.len();
        let line = whole.trim_end_matches(['\r', '\n']);
        let text = if fenced {
            line
        } else if let Some((label, rest)) = report_label(line) {
            current = Some(label);
            rest
        } else if line.starts_with('#') {
            current = None;
            continue;
        } else {
            line.trim_end()
        };
        if let Some(lines) = current.and_then(|label| found.get_mut(label))
            && (fenced || !text.is_empty())
        {
            lines.push(text);
        }
    }
    let [done, left] = found.map(|lines| (!lines.is_empty()).then(|| lines.join("\n")));
    (done, left)
}

/// The tokens every call of a job used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub input: u64,
    pub cached: u64,
    pub output: u64,
}

impl Cost {
    /// The sum of `(input, cached, output)` per call; `None` when there was no call.
    pub fn total(calls: impl IntoIterator<Item = (u64, u64, u64)>) -> Option<Self> {
        calls
            .into_iter()
            .fold(None, |sum, (input, cached, output)| {
                let sum: Self = sum.unwrap_or_default();
                Some(Self {
                    input: sum.input.saturating_add(input),
                    cached: sum.cached.saturating_add(cached),
                    output: sum.output.saturating_add(output),
                })
            })
    }

    pub fn line(self) -> String {
        words::cost_line(
            &tokens(self.input),
            &tokens(self.cached),
            &tokens(self.output),
        )
    }
}

/// `950`, `12.3k`, `1.2M`.
pub fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{:.1}k", count as f64 / 1e3),
        _ => format!("{:.1}M", count as f64 / 1e6),
    }
}

/// The review verdict as a line: `sent back: add a test`.
pub fn verdict_line(verdict: &Verdict) -> String {
    let decision = match verdict.decision {
        Decision::Approved => words::verdict_approved(),
        Decision::SentBack => words::verdict_sent_back(),
        Decision::Rejected => words::verdict_rejected(),
    };
    match verdict.reason.trim() {
        "" => decision.to_owned(),
        reason => format!("{decision}: {reason}"),
    }
}

/// What the report shows beyond the job's record view.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// The changed files; `None` when roomia has no diff for the job.
    pub changes: Option<Diff>,
    pub verdict: Option<Verdict>,
    pub cost: Option<Cost>,
}

/// A filter of the history list that picks from a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Facet {
    State,
    Agent,
    Reviewer,
}

/// One line of a filter's list; `None` is "all".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    State(Option<Status>),
    Agent(Option<String>),
    Reviewer(Option<TagKind>),
}

impl Choice {
    pub fn label(&self) -> String {
        match self {
            Self::State(status) => status.map(result_label),
            Self::Agent(agent) => agent.as_deref(),
            Self::Reviewer(tag) => tag.map(TagKind::label),
        }
        .unwrap_or(words::choice_all())
        .to_owned()
    }
}

/// The order of the State filter's list: live jobs first, then results.
const STATE_ORDER: [Status; 12] = [
    Status::Queued,
    Status::Running,
    Status::Waiting,
    Status::Handoff,
    Status::Merging,
    Status::Review,
    Status::Done,
    Status::Blocked,
    Status::Failed,
    Status::Timeout,
    Status::LimitHit,
    Status::StoppedAtLimit,
];

/// The order of the Reviewer filter's list.
const REVIEW_ORDER: [TagKind; 4] = [
    TagKind::Leader,
    TagKind::User,
    TagKind::NotReviewed,
    TagKind::AutoCleared,
];

/// Whether `tags` pass the Reviewer filter. A job the automatic reviewer cleared counts as not
/// reviewed too: no person looked at it.
fn reviewed_as(tags: ReviewTags, tag: TagKind) -> bool {
    match tag {
        TagKind::Leader => tags.leader,
        TagKind::User => tags.user,
        TagKind::NotReviewed => tags.not_reviewed,
        TagKind::AutoCleared => tags.auto_cleared,
    }
}

/// What the history list is narrowed to. A row has to pass every filter that is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobFilters {
    pub state: Option<Status>,
    pub agent: Option<String>,
    pub reviewer: Option<TagKind>,
    /// Part of the title or the job id, in any case.
    pub text: String,
}

impl JobFilters {
    /// The positions of the rows that pass, in the list's order.
    pub fn apply(&self, rows: &[JobRow]) -> Vec<usize> {
        let text = self.text.trim().to_lowercase();
        rows.iter()
            .enumerate()
            .filter(|(_, row)| {
                self.state.is_none_or(|status| row.status == status)
                    && self.agent.as_ref().is_none_or(|agent| row.agent == *agent)
                    && self.reviewer.is_none_or(|tag| reviewed_as(row.tags(), tag))
                    && (text.is_empty()
                        || row.title.to_lowercase().contains(&text)
                        || row.headline.to_lowercase().contains(&text)
                        || row.id.to_lowercase().contains(&text))
            })
            .map(|(at, _)| at)
            .collect()
    }
}

/// A part of the report that starts collapsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fold {
    /// The technical text of a failure.
    Error,
    Task,
    Quota,
}

/// The word the panel uses for a job's result or state.
pub fn result_label(status: Status) -> &'static str {
    match status {
        Status::Done => words::status_done(),
        Status::Failed => words::status_failed(),
        Status::LimitHit => words::status_limit_hit(),
        Status::StoppedAtLimit => words::status_stopped_at_limit(),
        Status::Timeout => words::status_timeout(),
        Status::Blocked => words::status_blocked(),
        Status::Running => words::status_running(),
        Status::Waiting => words::status_waiting(),
        Status::Queued => words::status_queued(),
        Status::Handoff => words::status_handoff(),
        Status::Review => roomia_core::jobs::REVIEW_PHASE,
        Status::Merging => words::status_merging(),
    }
}

/// The dot of a row: finished results get their own colours, live jobs use the Chairs card's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dot {
    Done,
    Failed,
    /// Limit hit, stopped at a limit, or timeout.
    Stopped,
    Blocked,
    Live(JobState),
}

impl Dot {
    pub fn of(status: Status) -> Self {
        match status {
            Status::Done => Self::Done,
            Status::Failed => Self::Failed,
            Status::LimitHit | Status::StoppedAtLimit | Status::Timeout => Self::Stopped,
            Status::Blocked => Self::Blocked,
            live => JobState::of(live).map_or(Self::Failed, Self::Live),
        }
    }

    pub fn color(self, theme: &Theme) -> Color {
        let c = &theme.colors;
        match self {
            Self::Done => c.good,
            Self::Failed => c.bad,
            Self::Stopped => c.warn,
            Self::Blocked => c.neutral,
            Self::Live(state) => state_colors(theme, state).0,
        }
    }
}

/// Text and pill colours of a job state in the Chairs card; finished jobs use their dot colour.
pub fn state_colors(theme: &Theme, state: JobState) -> (Color, Color) {
    let c = &theme.colors;
    match state {
        JobState::Working => (c.accent_2, c.accent.alpha(theme.opacity.pill)),
        JobState::Waiting | JobState::Handoff => (c.warn, c.warn.alpha(theme.opacity.pill_soft)),
        JobState::Queued => (c.muted, c.hover),
        JobState::Review | JobState::Merging => (c.accent_3, c.accent.alpha(theme.opacity.pill)),
        // A result left in its chair takes its history dot colour.
        JobState::Finished(status) => {
            let colour = Dot::of(status).color(theme);
            (colour, colour.alpha(theme.opacity.pill_soft))
        }
    }
}

/// Only jobs that still hold or wait for a chair can be cancelled from the panel.
pub fn cancellable(status: Status) -> bool {
    matches!(status, Status::Running | Status::Waiting | Status::Queued)
}

/// The most shell commands the job panel lists; the rest is a count.
const DEVIATION_LINES: usize = 20;

/// The heading and lines of the shell commands outside the call's list; `None` when none.
pub fn deviation_summary(job: &JobView) -> Option<(String, Vec<String>)> {
    let found = job
        .shell_deviations
        .as_ref()
        .filter(|found| found.count > 0)?;
    let mut lines: Vec<String> = found
        .commands
        .iter()
        .take(DEVIATION_LINES)
        .cloned()
        .collect();
    let more = found.count.saturating_sub(lines.len());
    if more > 0 {
        lines.push(words::and_more(more));
    }
    Some((words::shell_deviations(found.count), lines))
}

/// One quota attempt as a line: `work · m1 · 5 h 10% → 14% · weekly 2% → 3%`.
pub fn quota_line(attempt: &QuotaAttemptView) -> String {
    let mut parts = vec![attempt.account.clone()];
    if let Some(model) = &attempt.model {
        parts.push(match attempt.effort {
            Some(effort) => format!("{} {}", display_name(model), effort.name()),
            None => display_name(model),
        });
    }
    let change = |name: &str, change: Option<UsageChange>| {
        change.map(|change| match change.after {
            Some(after) => format!("{name} {:.0}% → {after:.0}%", change.before),
            None => words::quota_at_start(name, change.before),
        })
    };
    parts.extend(change(words::quota_five_hour(), attempt.five_hour));
    parts.extend(change(words::quota_weekly(), attempt.weekly));
    if attempt.five_hour.is_none() && attempt.weekly.is_none() {
        parts.push(words::quota_no_reading().into());
    }
    parts.join(" · ")
}

/// One part of the prompt a job was sent, as its record keeps it (Memory 3.6): which
/// section it was and who wrote it. The text itself is never stored, so none is shown.
pub use roomia_core::view::PromptPartView as PromptPart;

/// The label of one prompt part; a name roomia does not know is shown as written.
pub fn prompt_part_label(name: &str) -> String {
    match name {
        "task" => words::prompt_part_task().into(),
        "brief_goal" => words::prompt_part_brief_goal().into(),
        "brief_decided" => words::prompt_part_brief_decided().into(),
        "brief_limits" => words::prompt_part_brief_limits().into(),
        "brief_where" => words::prompt_part_brief_where().into(),
        "brief_done" => words::prompt_part_brief_done().into(),
        "call_options" => words::prompt_part_call_options().into(),
        "worktree" => words::prompt_part_worktree().into(),
        "saved_work" => words::prompt_part_saved_work().into(),
        "pending_work" => words::prompt_part_pending_work().into(),
        "previous_session" => words::prompt_part_previous_session().into(),
        "interruption" => words::prompt_part_interruption().into(),
        "vault_pointers" => words::prompt_part_vault_pointers().into(),
        "vault_draft" => words::prompt_part_vault_draft().into(),
        "stored_facts" => words::prompt_part_stored_facts().into(),
        "automatic_gate" => words::prompt_part_automatic_gate().into(),
        "report" => words::prompt_part_report().into(),
        "capabilities" => words::prompt_part_capabilities().into(),
        _ => name.to_owned(),
    }
}

/// One prompt part as the panel shows it: `Goal · caller · 120 B`.
pub fn prompt_part_line(part: &PromptPart) -> String {
    format!(
        "{} · {} · {}",
        prompt_part_label(&part.name),
        part.author,
        prompt_bytes(part.bytes)
    )
}

/// `120 B`, `4.0 KiB`, `1.2 MiB`.
fn prompt_bytes(count: u64) -> String {
    match count {
        0..1_024 => format!("{count} B"),
        1_024..1_048_576 => format!("{:.1} KiB", count as f64 / 1024.0),
        _ => format!("{:.1} MiB", count as f64 / 1_048_576.0),
    }
}

/// What the panel shows of one job: its record, its final reply and where its raw log is.
#[derive(Clone, Debug, PartialEq)]
pub struct JobDetail {
    pub job: JobView,
    /// The agent's final reply (`<id>.md`), when the job wrote one.
    pub reply: Option<String>,
    /// The reply was longer than the app reads; the rest is in the file.
    pub reply_cut: bool,
    /// The raw log (`<id>.log`), when it exists.
    pub log: Option<PathBuf>,
    pub report: Report,
    /// The prompt provenance the job's record kept; `None` for a job recorded before
    /// Memory 3.6 or a record without it.
    pub prompt_parts: Option<Vec<PromptPart>>,
    /// See [`nothing_to_save`].
    pub nothing_to_save: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    Loading,
    Ready(Box<JobDetail>),
    Failed(String),
}

/// The `jobs.review_overdue_minutes` setting as a duration.
pub fn overdue_after(minutes: u64) -> chrono::Duration {
    // A year, which is past any value the settings page takes.
    chrono::Duration::minutes(minutes.min(525_600) as i64)
}

/// How a "Review all with AI" run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BulkOutcome {
    pub reviewed: usize,
    pub failed: usize,
    /// Why the first failed job got no verdict.
    pub why: Option<String>,
}

/// "Review all with AI" (#255): the reviewer picked and what it would read, shown before
/// anything runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BulkRun {
    #[default]
    Idle,
    Choosing {
        agents: Vec<String>,
        /// `None`: the automatic reviewer's choice.
        agent: Option<String>,
        /// `None` while the jobs are counted.
        plan: Option<Result<BulkReview, String>>,
    },
    Running {
        count: usize,
    },
}

impl BulkRun {
    /// A click on the button. Returns whether the jobs need counting.
    pub fn open(&mut self) -> bool {
        if *self != Self::Idle {
            return false;
        }
        *self = Self::Choosing {
            agents: Vec::new(),
            agent: None,
            plan: None,
        };
        true
    }

    /// Picks the reviewer. Returns whether the jobs need counting again: which of them it may
    /// read depends on who it is.
    pub fn pick(&mut self, picked: Option<String>) -> bool {
        match self {
            Self::Choosing { agent, plan, .. } if *agent != picked => {
                *agent = picked;
                *plan = None;
                true
            }
            _ => false,
        }
    }

    /// The count for the reviewer `picked`; one for a reviewer no longer picked is dropped.
    pub fn planned(
        &mut self,
        picked: Option<&str>,
        result: Result<(Vec<String>, BulkReview), String>,
    ) -> bool {
        let Self::Choosing {
            agents,
            agent,
            plan,
        } = self
        else {
            return false;
        };
        if agent.as_deref() != picked {
            return false;
        }
        *plan = Some(result.map(|(offered, counted)| {
            *agents = offered;
            counted
        }));
        true
    }

    /// A click on Start: the reviewer and the counted jobs, or `None` with nothing to read.
    pub fn start(&mut self) -> Option<(Option<String>, Vec<String>)> {
        let Self::Choosing {
            agent,
            plan: Some(Ok(plan)),
            ..
        } = self
        else {
            return None;
        };
        if plan.jobs.is_empty() {
            return None;
        }
        let run = (agent.take(), std::mem::take(&mut plan.jobs));
        *self = Self::Running { count: run.1.len() };
        Some(run)
    }

    /// Closes the choice. A run goes on.
    pub fn close(&mut self) {
        if matches!(self, Self::Choosing { .. }) {
            *self = Self::Idle;
        }
    }

    pub fn finish(&mut self) {
        if matches!(self, Self::Running { .. }) {
            *self = Self::Idle;
        }
    }
}

/// History rows of the selected room, the open panel and every detail loaded so far.
#[derive(Debug, Default)]
pub struct JobsTab {
    room: Option<PathBuf>,
    rows: Option<Result<Vec<JobRow>, String>>,
    open: Option<String>,
    details: HashMap<String, Loaded>,
    /// A cancel (Jobs panel or chair X), a chair dismiss or a review command in progress, by
    /// job id.
    pub running: Option<String>,
    pub bulk: BulkRun,
    /// The overdue jobs are being sent to the leader.
    pub asking_overdue: bool,
    command_error: Option<(String, String, Instant)>,
    /// The job whose diff covers the list, with what was read of it.
    diff: Option<(String, DiffLoad)>,
    /// The diffs that were on screen, by job id: the receipt rule.
    shown: HashMap<String, Shown>,
    /// The reason or note typed for approve, send back and reject, for the open job.
    pub note: LineInput,
    /// The dropped changes and line notes of each job's diff, by job id (#170).
    marks: HashMap<String, Marks>,
    /// The collapsed parts of the open report that were expanded.
    expanded: Vec<Fold>,
    filters: JobFilters,
    /// The box the text filter is typed in.
    filter_input: LineInput,
    /// The positions in the rows that pass the filters.
    visible: Vec<usize>,
}

impl JobsTab {
    /// Forgets everything when another room is shown, but not a bulk review in progress, which
    /// keeps another one from starting.
    pub fn show_room(&mut self, room: &Path) {
        if self.room.as_deref() != Some(room) {
            let mut bulk = std::mem::take(&mut self.bulk);
            bulk.close();
            *self = Self {
                room: Some(room.to_owned()),
                bulk,
                ..Self::default()
            };
        }
    }

    /// How many jobs have gone unreviewed for `after` and were not sent to the leader.
    pub fn overdue(&self, after: chrono::Duration, now: DateTime<Utc>) -> usize {
        self.row_list()
            .iter()
            .filter(|row| {
                row.review
                    .as_ref()
                    .is_some_and(|review| review.overdue(after, now))
            })
            .count()
    }

    /// Loaded job details kept, for the memory log.
    pub fn details_held(&self) -> usize {
        self.details.len()
    }

    pub fn rows(&self) -> Option<&Result<Vec<JobRow>, String>> {
        self.rows.as_ref()
    }

    pub fn row_list(&self) -> &[JobRow] {
        match &self.rows {
            Some(Ok(rows)) => rows,
            _ => &[],
        }
    }

    /// Applies a history read. A read for another room is dropped. Returns whether anything shown
    /// changed.
    pub fn set_rows(&mut self, room: &Path, rows: Result<Vec<JobRow>, String>) -> bool {
        if self.room.as_deref() != Some(room) || self.rows.as_ref() == Some(&rows) {
            return false;
        }
        self.rows = Some(rows);
        self.refilter();
        // A job that moved on (sent back, landed) needs its diff shown again.
        let mut shown = std::mem::take(&mut self.shown);
        shown.retain(|id, shown| shown.status == self.status_of(id));
        self.shown = shown;
        true
    }

    fn refilter(&mut self) {
        self.visible = self.filters.apply(self.row_list());
    }

    /// How many rows pass the filters.
    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }

    /// The row drawn at position `ix` of the filtered list.
    pub fn visible_row(&self, ix: usize) -> Option<&JobRow> {
        self.row_list().get(*self.visible.get(ix)?)
    }

    /// What a filter is set to.
    pub fn chosen(&self, facet: Facet) -> Choice {
        match facet {
            Facet::State => Choice::State(self.filters.state),
            Facet::Agent => Choice::Agent(self.filters.agent.clone()),
            Facet::Reviewer => Choice::Reviewer(self.filters.reviewer),
        }
    }

    /// A filter's list: "all", then what the room's jobs have, and the picked value even when
    /// no job has it any more.
    pub fn choices(&self, facet: Facet) -> Vec<Choice> {
        let rows = self.row_list();
        match facet {
            Facet::State => std::iter::once(None)
                .chain(
                    STATE_ORDER
                        .into_iter()
                        .filter(|status| {
                            self.filters.state == Some(*status)
                                || rows.iter().any(|row| row.status == *status)
                        })
                        .map(Some),
                )
                .map(Choice::State)
                .collect(),
            Facet::Agent => {
                let agents: BTreeSet<&str> = rows
                    .iter()
                    .map(|row| row.agent.as_str())
                    .chain(self.filters.agent.as_deref())
                    .filter(|agent| !agent.is_empty())
                    .collect();
                std::iter::once(None)
                    .chain(agents.into_iter().map(|agent| Some(agent.to_owned())))
                    .map(Choice::Agent)
                    .collect()
            }
            Facet::Reviewer => std::iter::once(None)
                .chain(
                    REVIEW_ORDER
                        .into_iter()
                        .filter(|tag| {
                            self.filters.reviewer == Some(*tag)
                                || rows.iter().any(|row| reviewed_as(row.tags(), *tag))
                        })
                        .map(Some),
                )
                .map(Choice::Reviewer)
                .collect(),
        }
    }

    /// Sets the filter a line of its list stands for. The open panel stays open, also when its
    /// row no longer passes.
    pub fn choose(&mut self, choice: Choice) {
        match choice {
            Choice::State(status) => self.filters.state = status,
            Choice::Agent(agent) => self.filters.agent = agent,
            Choice::Reviewer(tag) => self.filters.reviewer = tag,
        }
        self.refilter();
    }

    pub fn filter_input(&self) -> &LineInput {
        &self.filter_input
    }

    /// A key in the text filter's box: Enter keeps the text, Escape clears it, and both leave
    /// the box. Returns what was done and whether the text filter changed.
    pub fn type_filter(&mut self, key: &str, typed: Option<&str>) -> (Outcome, bool) {
        let outcome = self.filter_input.key(key, typed);
        if outcome == Outcome::Cancel {
            self.filter_input = LineInput::default();
        }
        let text = self.filter_input.text();
        let changed = self.filters.text != text;
        if changed {
            self.filters.text = text;
            self.refilter();
        }
        (outcome, changed)
    }

    fn status_of(&self, id: &str) -> Option<Status> {
        self.row_list()
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.status)
    }

    /// "Open diff" on the open job. Returns its id to read.
    pub fn open_diff(&mut self) -> Option<String> {
        let id = self.open.clone()?;
        self.diff = Some((id.clone(), DiffLoad::Loading));
        Some(id)
    }

    /// The open job's diff view, while it is up.
    pub fn diff(&self) -> Option<&DiffLoad> {
        match &self.diff {
            Some((id, load)) if self.open.as_deref() == Some(id.as_str()) => Some(load),
            _ => None,
        }
    }

    /// Applies a diff read. One for another room, job or a closed view is dropped, so its
    /// receipt counts for nothing: nobody saw it.
    pub fn set_diff(&mut self, room: &Path, id: &str, doc: Result<DiffDoc, String>) -> bool {
        if self.room.as_deref() != Some(room)
            || self.diff.as_ref().is_none_or(|(open, _)| open != id)
        {
            return false;
        }
        let load = match doc {
            Ok(doc) => {
                let shown = Shown {
                    receipt: doc.receipt.clone(),
                    status: self.status_of(id),
                };
                self.shown.insert(id.to_owned(), shown);
                // What was picked names lines and changes of one commit only.
                let marks = self.marks.entry(id.to_owned()).or_default();
                // A job can land the very commit it waited with: the picks mean something else.
                if marks.commit != doc.commit
                    || marks.landed != doc.landed
                    || marks.units != doc.units.len()
                {
                    *marks = Marks::of(&doc);
                }
                DiffLoad::Ready(Arc::new(doc))
            }
            Err(error) => DiffLoad::Failed(error),
        };
        self.diff = Some((id.to_owned(), load));
        true
    }

    /// Back to the list. Returns whether the diff view was up.
    pub fn close_diff(&mut self) -> bool {
        self.diff.take().is_some()
    }

    /// The receipt of the diff of `id` that was on screen.
    pub fn receipt(&self, id: &str) -> Option<&str> {
        self.shown.get(id).map(|shown| shown.receipt.as_str())
    }

    /// What was picked on the diff of `id`.
    pub fn marks(&self, id: &str) -> Option<&Marks> {
        self.marks.get(id)
    }

    /// The diff on screen, once read, and what was picked on it.
    pub fn marked_diff(&mut self) -> Option<(Arc<DiffDoc>, &mut Marks)> {
        let id = self.open.as_deref()?;
        let doc = match &self.diff {
            Some((diff, DiffLoad::Ready(doc))) if diff == id => doc.clone(),
            _ => return None,
        };
        Some((doc, self.marks.get_mut(id)?))
    }

    /// Forgets what was picked, after a decision used it.
    pub fn clear_marks(&mut self, id: &str) {
        self.marks.remove(id);
    }

    pub fn open(&self) -> Option<&str> {
        self.open.as_deref()
    }

    /// A click on a row: opens its panel, or closes it when it is already open. Returns the id
    /// to load when the panel needs a read.
    pub fn toggle(&mut self, id: &str) -> Option<String> {
        self.diff = None;
        self.note = LineInput::default();
        self.expanded.clear();
        if self.open.as_deref() == Some(id) {
            self.open = None;
            return None;
        }
        self.open = Some(id.to_owned());
        // Opening a panel again retries a read that failed.
        if matches!(self.details.get(id), Some(Loaded::Failed(_))) {
            self.details.remove(id);
        }
        self.load_if_needed()
    }

    pub fn close(&mut self) {
        self.open = None;
        self.diff = None;
        self.note = LineInput::default();
        self.expanded.clear();
    }

    pub fn expanded(&self, fold: Fold) -> bool {
        self.expanded.contains(&fold)
    }

    /// A click on a collapsed part's heading.
    pub fn toggle_fold(&mut self, fold: Fold) {
        if self.expanded(fold) {
            self.expanded.retain(|open| *open != fold);
        } else {
            self.expanded.push(fold);
        }
    }

    /// The open job's id when its detail is missing or older than its row (a running job that
    /// has since finished). Marks it loading, so one read runs at a time.
    pub fn load_if_needed(&mut self) -> Option<String> {
        let id = self.open.clone()?;
        let row = self.row_list().iter().find(|row| row.id == id);
        let current = match self.details.get(&id) {
            None => false,
            Some(Loaded::Loading) => true,
            Some(Loaded::Failed(_)) => true,
            Some(Loaded::Ready(detail)) => row.is_none_or(|row| {
                row.status == detail.job.status
                    && row.finished == detail.job.finished
                    && row.landed_outside == detail.job.landed_outside.is_some()
            }),
        };
        if current {
            return None;
        }
        self.details.insert(id.clone(), Loaded::Loading);
        Some(id)
    }

    /// Applies a detail read. A read for another room is dropped. Returns whether the open panel
    /// changed.
    pub fn set_detail(&mut self, room: &Path, id: &str, detail: Result<JobDetail, String>) -> bool {
        if self.room.as_deref() != Some(room) {
            return false;
        }
        let loaded = match detail {
            Ok(detail) => Loaded::Ready(Box::new(detail)),
            Err(error) => Loaded::Failed(error),
        };
        self.details.insert(id.to_owned(), loaded);
        self.open.as_deref() == Some(id)
    }

    pub fn detail(&self, id: &str) -> Option<&Loaded> {
        self.details.get(id)
    }

    /// Starts a job command unless one is running. Returns the id to run it on.
    pub fn start_command(&mut self, id: &str) -> Option<String> {
        if self.running.is_some() {
            return None;
        }
        self.command_error = None;
        self.running = Some(id.to_owned());
        Some(id.to_owned())
    }

    /// Whether a command on another job keeps one on `id` from starting.
    pub fn busy_elsewhere(&self, id: &str) -> bool {
        self.running.as_deref().is_some_and(|running| running != id)
    }

    /// A failure stays visible for `visible_for` (`jobs.cancel_error_visible_s`).
    pub fn finish_command(
        &mut self,
        id: &str,
        result: Result<(), String>,
        now: Instant,
        visible_for: std::time::Duration,
    ) {
        if self.running.as_deref() == Some(id) {
            self.running = None;
        }
        if let Err(message) = result {
            self.command_error = Some((id.to_owned(), message, now + visible_for));
        }
    }

    pub fn command_error(&self, id: &str, now: Instant) -> Option<&str> {
        match &self.command_error {
            Some((job, message, until)) if job == id && now < *until => Some(message),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::{adapter::Effort, workspace::hunks::Span};

    use super::*;

    fn view(id: &str, status: Status, finished: Option<DateTime<Utc>>) -> JobView {
        let started = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .to_utc();
        JobView {
            id: id.into(),
            chair: None,
            label: String::new(),
            agent: "codex".into(),
            account: None,
            model: None,
            model_reason: None,
            effort: None,
            role: None,
            status,
            phase: None,
            waiting_on: None,
            task: String::new(),
            full_task: "\n  Fix   the   panel  \nmore".into(),
            checkout: None,
            started,
            finished,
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

    fn detail(job: JobView) -> JobDetail {
        JobDetail {
            job,
            reply: None,
            reply_cut: false,
            log: None,
            nothing_to_save: false,
            report: Report::default(),
            prompt_parts: None,
        }
    }

    #[test]
    fn the_outcome_line_says_why_a_job_did_not_end_well() {
        assert_eq!(outcome_line(Status::Done, None, false, None), "done");
        assert_eq!(
            outcome_line(Status::Done, Some(Stage::Landed), false, None),
            "done · landed"
        );
        assert_eq!(
            outcome_line(
                Status::Failed,
                None,
                false,
                Some("\n tests failed \nlong log")
            ),
            "failed: tests failed"
        );
        assert_eq!(
            outcome_line(Status::Blocked, None, true, Some("conflict")),
            "done"
        );
    }

    #[test]
    fn done_and_left_come_from_the_agents_own_report() {
        let reply = "Intro\nDone: added the row.\nsecond line\n\n- **Done:** the test\n\
                     Went wrong: no shell\nLeft: run the tests";
        assert_eq!(
            done_and_left(reply),
            (
                Some("added the row.\nsecond line\nthe test".into()),
                Some("run the tests".into())
            )
        );
        assert_eq!(
            done_and_left("## Done\n- a\n## Other\nb"),
            (Some("- a".into()), None)
        );
        assert_eq!(done_and_left("Doneness is high. é"), (None, None));
    }

    #[test]
    fn claim_markers_stay_out_of_done_and_left() {
        let reply = "Done: fixed.\nLeft: nothing\n@@claim One.\n@@quote src/a.rs 1-2";
        assert_eq!(
            done_and_left(reply),
            (Some("fixed.".into()), Some("nothing".into()))
        );
        let example = "Done: documented.\n```\n@@claim Example\n@@quote x 1-2\n```";
        assert_eq!(
            done_and_left(example).0.as_deref(),
            Some("documented.\n```\n@@claim Example\n@@quote x 1-2\n```")
        );
    }

    #[test]
    fn done_keeps_fenced_code_as_written() {
        let reply = "Done: added.\n```sh\n# build\n\nleft: x  \n```\nLeft: nothing";
        assert_eq!(
            done_and_left(reply),
            (
                Some("added.\n```sh\n# build\n\nleft: x  \n```".into()),
                Some("nothing".into())
            )
        );
    }

    #[test]
    fn cost_and_verdict_read_as_lines() {
        assert_eq!(Cost::total([]), None);
        let cost = Cost::total([(900, 1_000_000, 10), (400, 200_000, 2_000)]).unwrap();
        assert_eq!(cost.line(), "Tokens: 1.3k in · 1.2M cached · 2.0k out");
        let mut verdict = Verdict {
            decision: Decision::SentBack,
            reason: "add a test".into(),
        };
        assert_eq!(verdict_line(&verdict), "sent back: add a test");
        verdict = Verdict {
            decision: Decision::Approved,
            reason: " ".into(),
        };
        assert_eq!(verdict_line(&verdict), "approved");
    }

    #[test]
    fn folded_parts_start_closed_for_every_job() {
        let mut tab = JobsTab::default();
        tab.toggle("a1");
        assert!(!tab.expanded(Fold::Task) && !tab.expanded(Fold::Quota));
        tab.toggle_fold(Fold::Task);
        assert!(tab.expanded(Fold::Task) && !tab.expanded(Fold::Quota));
        tab.toggle_fold(Fold::Task);
        assert!(!tab.expanded(Fold::Task));
        tab.toggle_fold(Fold::Quota);
        tab.toggle("a2");
        assert!(!tab.expanded(Fold::Quota));
        tab.toggle_fold(Fold::Quota);
        tab.close();
        assert!(!tab.expanded(Fold::Quota));
    }

    #[test]
    fn rows_use_the_first_task_line_and_the_real_duration() {
        let job = view("a1", Status::Running, None);
        let row = JobRow::from_view(&job);
        assert_eq!(row.title, "Fix the panel");
        assert_eq!(row.model, "");
        let now = job.started + TimeDelta::seconds(185);
        assert_eq!(duration(row.seconds(now)), "3m 05s");
        let done = JobRow::from_view(&view(
            "a2",
            Status::Done,
            Some(job.started + TimeDelta::seconds(42)),
        ));
        assert_eq!(duration(done.seconds(now)), "42s");
        assert_eq!(title("  \n\n"), "Untitled job");
    }

    #[test]
    fn gardener_jobs_are_told_by_their_reason_prefix() {
        let record = |reason: String| {
            serde_json::to_vec(&serde_json::json!({ "outside_plan_reason": reason })).unwrap()
        };
        for prefix in [
            BATCH_REASON_PREFIX,
            REVIEW_REASON_PREFIX,
            PENDING_REVIEW_REASON_PREFIX,
        ] {
            assert!(is_gardener(&record(format!("{prefix}x"))), "{prefix}");
        }
        assert!(!is_gardener(&record("standalone: fix a typo".into())));
        assert!(!is_gardener(b"{}"));
        assert!(!is_gardener(b"not json"));
    }

    #[test]
    fn durations_and_estimates_read_naturally() {
        assert_eq!(duration(-5), "0s");
        assert_eq!(duration(59), "59s");
        assert_eq!(duration(60), "1m 00s");
        assert_eq!(duration(7_620), "2h 07m");
        assert_eq!(
            against_estimate(983, Some(25.0)),
            "16m 23s of 25m 00s estimated (66%)"
        );
        assert_eq!(against_estimate(30, None), "30s, no estimate");
        assert_eq!(against_estimate(30, Some(0.0)), "30s, no estimate");
    }

    #[test]
    fn dots_follow_results_and_live_jobs_match_the_chairs_card() {
        let theme = Theme::default();
        let c = &theme.colors;
        assert_eq!(Dot::of(Status::Done).color(&theme), c.good);
        assert_eq!(Dot::of(Status::Failed).color(&theme), c.bad);
        assert_eq!(Dot::of(Status::LimitHit).color(&theme), c.warn);
        assert_eq!(Dot::of(Status::Timeout).color(&theme), c.warn);
        assert_eq!(Dot::of(Status::Blocked).color(&theme), c.neutral);
        for status in [
            Status::Done,
            Status::Failed,
            Status::Timeout,
            Status::Blocked,
        ] {
            let chair = state_colors(&theme, JobState::Finished(status)).0;
            assert_eq!(chair, Dot::of(status).color(&theme));
        }
        for (status, state) in [
            (Status::Running, JobState::Working),
            (Status::Queued, JobState::Queued),
            (Status::Waiting, JobState::Waiting),
            (Status::Merging, JobState::Merging),
        ] {
            assert_eq!(Dot::of(status), Dot::Live(state));
            assert_eq!(Dot::of(status).color(&theme), state_colors(&theme, state).0);
        }
        assert!(cancellable(Status::Running) && cancellable(Status::Queued));
        assert!(!cancellable(Status::Done) && !cancellable(Status::Merging));
        assert_eq!(result_label(Status::LimitHit), "limit hit");
    }

    #[test]
    fn state_text_shows_phase_for_merging_jobs() {
        let mut job = view("a1", Status::Merging, None);
        job.phase = Some("testing crates/x".into());
        let row = JobRow::from_view(&job);
        assert_eq!(row.state_text(), "testing crates/x");

        job.phase = Some("queued behind JOB123".into());
        let row = JobRow::from_view(&job);
        assert_eq!(row.state_text(), "queued behind JOB123");

        job.phase = Some("fixing round 2 (120k tokens)".into());
        let row = JobRow::from_view(&job);
        assert_eq!(row.state_text(), "fixing round 2 (120k tokens)");

        job.phase = Some("merging".into());
        let row = JobRow::from_view(&job);
        assert_eq!(row.state_text(), "merging");

        // Empty phase falls back to status label
        job.phase = Some("".into());
        let row = JobRow::from_view(&job);
        assert_eq!(row.state_text(), "merging");

        // No phase falls back to status label
        job.phase = None;
        let row = JobRow::from_view(&job);
        assert_eq!(row.state_text(), "merging");

        let mut job = view("a2", Status::Queued, None);
        assert_eq!(JobRow::from_view(&job).state_text(), "queued");
        job.phase = Some("waiting for memory: needs 1536 MB".into());
        assert_eq!(JobRow::from_view(&job).state_text(), "waiting for memory");
    }

    #[test]
    fn provisional_and_landed_rows_read_apart() {
        let waiting = br#"{"provisional":{"at":"2026-12-01T10:00:00Z"}}"#;
        let landed = br#"{"merge":{"state":"accepted"}}"#;
        for status in [Status::Running, Status::Waiting, Status::Merging] {
            assert_eq!(Stage::of(status, waiting), Some(Stage::Provisional));
        }
        for status in [
            Status::Queued,
            Status::Review,
            Status::Done,
            Status::Blocked,
        ] {
            assert_eq!(Stage::of(status, waiting), None, "status: {status:?}");
        }
        let stopping = br#"{"provisional":{},"stopping":true}"#;
        assert_eq!(Stage::of(Status::Running, stopping), None);
        assert_eq!(Stage::of(Status::Done, landed), Some(Stage::Landed));
        let cancelled = br#"{"merge":{"state":"cancelled"}}"#;
        assert_eq!(Stage::of(Status::Done, cancelled), None);

        let mut job = view("a1", Status::Merging, None);
        job.phase = Some("queued behind JOB123".into());
        let mut row = JobRow::from_view(&job);
        row.stage = Some(Stage::Provisional);
        assert_eq!(row.state_text(), "provisional · queued behind JOB123");
        row.status = Status::Running;
        assert_eq!(row.state_text(), "provisional");
        row.status = Status::Done;
        row.stage = Some(Stage::Landed);
        assert_eq!(row.state_text(), "landed");
        row.landed_outside = true;
        assert_eq!(row.state_text(), "done");
    }

    #[test]
    fn state_text_shows_status_label_for_non_merging_jobs() {
        for (status, label) in [
            (Status::Done, "done"),
            (Status::Failed, "failed"),
            (Status::Running, "running"),
            (Status::Waiting, "waiting"),
            (Status::Queued, "queued"),
            (Status::Handoff, "handoff"),
            (Status::LimitHit, "limit hit"),
            (Status::StoppedAtLimit, "stopped at limit"),
            (Status::Timeout, "timeout"),
            (Status::Blocked, "blocked"),
        ] {
            let job = view("a1", status, None);
            let row = JobRow::from_view(&job);
            assert_eq!(row.state_text(), label, "status: {status:?}");
        }
    }

    #[test]
    fn quota_lines_show_the_change_around_each_attempt() {
        let started = Utc::now();
        let mut attempt = QuotaAttemptView {
            account: "work".into(),
            model: Some("m1".into()),
            effort: Some(Effort::High),
            started,
            finished: None,
            five_hour: Some(UsageChange {
                before: 17.0,
                after: Some(44.0),
            }),
            weekly: Some(UsageChange {
                before: 2.0,
                after: None,
            }),
        };
        assert_eq!(
            quota_line(&attempt),
            "work · M1 high · 5 h 17% → 44% · weekly 2% at start"
        );
        attempt.five_hour = None;
        attempt.weekly = None;
        attempt.model = None;
        assert_eq!(quota_line(&attempt), "work · no reading");
    }

    #[test]
    fn deviation_summary_is_empty_for_none_and_cut_at_twenty() {
        use roomia_core::expected_shell::ShellDeviations;

        let mut job = view("n1", Status::Done, None);
        assert_eq!(deviation_summary(&job), None);
        let found = |count: usize| ShellDeviations {
            count,
            commands: (0..count.min(30)).map(|n| format!("cmd {n}")).collect(),
        };
        job.shell_deviations = Some(found(0));
        assert_eq!(deviation_summary(&job), None);
        job.shell_deviations = Some(found(1));
        assert_eq!(
            deviation_summary(&job),
            Some((
                "Shell commands outside the list (1)".to_owned(),
                vec!["cmd 0".to_owned()]
            ))
        );
        job.shell_deviations = Some(found(25));
        let (heading, lines) = deviation_summary(&job).unwrap();
        assert_eq!(heading, "Shell commands outside the list (25)");
        assert_eq!(lines.len(), 21);
        assert_eq!(lines[19], "cmd 19");
        assert_eq!(lines[20], "and 5 more");
    }

    fn rows(rows: Vec<JobRow>) -> Result<Vec<JobRow>, String> {
        Ok(rows)
    }

    #[test]
    fn a_new_read_replaces_the_list_and_an_error_clears_it() {
        let row = |id: &str| JobRow::from_view(&view(id, Status::Done, None));
        let list = vec![row("n1"), row("n2")];
        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        assert!(tab.set_rows(room, rows(list.clone())));
        assert_eq!(tab.row_list().len(), 2);
        assert!(!tab.set_rows(room, rows(list)));
        assert!(tab.set_rows(room, Err("unreadable".into())));
        assert!(tab.row_list().is_empty());
    }

    fn filter_row(id: &str, status: Status, agent: &str, task: &str, tags: ReviewTags) -> JobRow {
        let mut job = view(id, status, None);
        job.agent = agent.into();
        job.full_task = task.into();
        let mut row = JobRow::from_view(&job);
        row.review = Some(ReviewState {
            tags,
            auto: None,
            no_diff: None,
            asked_leader: false,
            unreviewed_since: None,
            rejected_by: None,
            next_step: None,
            revertible: false,
        });
        row
    }

    #[test]
    fn only_jobs_unreviewed_past_the_setting_and_not_yet_sent_are_overdue() {
        let room = Path::new("/room");
        let now = Utc::now();
        let row = |id: &str, minutes: Option<i64>, asked: bool| {
            let mut row = filter_row(id, Status::Done, "codex", "Task", ReviewTags::default());
            let review = row.review.as_mut().expect("a review state");
            review.unreviewed_since = minutes.map(|minutes| now - TimeDelta::minutes(minutes));
            review.asked_leader = asked;
            row
        };
        let mut tab = JobsTab::default();
        tab.show_room(room);
        tab.set_rows(
            room,
            rows(vec![
                row("old", Some(61), false),
                row("edge", Some(60), false),
                row("new", Some(59), false),
                row("sent", Some(600), true),
                row("seen", None, false),
            ]),
        );
        assert_eq!(tab.overdue(overdue_after(60), now), 2);
        assert_eq!(tab.overdue(overdue_after(5), now), 3);
        assert_eq!(tab.overdue(overdue_after(u64::MAX), now), 0);
    }

    #[test]
    fn a_bulk_review_shows_its_count_before_it_starts() {
        let counted = |jobs: &[&str]| {
            Ok((
                vec!["claude".to_owned()],
                BulkReview {
                    jobs: jobs.iter().map(|job| (*job).to_owned()).collect(),
                    tokens: 900,
                    skipped: 1,
                },
            ))
        };
        let mut run = BulkRun::default();
        assert!(run.open());
        assert!(!run.open());
        // Nothing starts before the count is on screen.
        assert_eq!(run.start(), None);
        assert!(run.pick(Some("claude".into())));
        assert!(!run.pick(Some("claude".into())));
        // The count of the reviewer picked before arrives late.
        assert!(!run.planned(None, counted(&["a1"])));
        assert_eq!(run.start(), None);
        assert!(run.planned(Some("claude"), counted(&[])));
        assert_eq!(run.start(), None, "nothing to read");
        assert!(run.planned(Some("claude"), counted(&["a1", "b2"])));
        assert_eq!(
            run.start(),
            Some((Some("claude".into()), vec!["a1".into(), "b2".into()]))
        );
        assert_eq!(run, BulkRun::Running { count: 2 });

        // Another room keeps the run, so a second one cannot start.
        let mut tab = JobsTab {
            bulk: run,
            ..JobsTab::default()
        };
        tab.show_room(Path::new("/b"));
        assert!(!tab.bulk.open());
        tab.bulk.close();
        assert_eq!(tab.bulk, BulkRun::Running { count: 2 });
        tab.bulk.finish();
        assert!(tab.bulk.open());
        tab.show_room(Path::new("/c"));
        assert_eq!(tab.bulk, BulkRun::Idle);
    }

    fn filter_rows() -> Vec<JobRow> {
        let leader = ReviewTags {
            leader: true,
            ..ReviewTags::default()
        };
        let both = ReviewTags {
            user: true,
            ..leader
        };
        let nobody = ReviewTags {
            not_reviewed: true,
            ..ReviewTags::default()
        };
        let model = ReviewTags {
            auto_cleared: true,
            ..nobody
        };
        vec![
            filter_row("ab1", Status::Done, "codex", "Fix the panel", leader),
            filter_row("cd2", Status::Done, "claude", "Draw the PANEL", both),
            filter_row("ef3", Status::Failed, "codex", "Read the log", nobody),
            filter_row("gh4", Status::Done, "codex", "Sort rows", model),
            filter_row(
                "ij5",
                Status::Running,
                "claude",
                "Tidy up",
                ReviewTags::default(),
            ),
        ]
    }

    fn shown(tab: &JobsTab) -> Vec<&str> {
        (0..tab.visible_len())
            .filter_map(|ix| tab.visible_row(ix))
            .map(|row| row.id.as_str())
            .collect()
    }

    #[test]
    fn each_filter_narrows_the_list_and_together_they_all_apply() {
        let list = filter_rows();
        let pass = |filters: JobFilters| -> Vec<&str> {
            filters
                .apply(&list)
                .into_iter()
                .map(|at| list[at].id.as_str())
                .collect()
        };
        let none = JobFilters::default();
        assert_eq!(pass(none.clone()), ["ab1", "cd2", "ef3", "gh4", "ij5"]);
        let state = |status| JobFilters {
            state: Some(status),
            ..none.clone()
        };
        assert_eq!(pass(state(Status::Done)), ["ab1", "cd2", "gh4"]);
        assert_eq!(pass(state(Status::Queued)), Vec::<&str>::new());
        let agent = JobFilters {
            agent: Some("claude".into()),
            ..none.clone()
        };
        assert_eq!(pass(agent), ["cd2", "ij5"]);
        let reviewer = |tag| JobFilters {
            reviewer: Some(tag),
            ..none.clone()
        };
        assert_eq!(pass(reviewer(TagKind::Leader)), ["ab1", "cd2"]);
        assert_eq!(pass(reviewer(TagKind::User)), ["cd2"]);
        assert_eq!(pass(reviewer(TagKind::NotReviewed)), ["ef3", "gh4"]);
        assert_eq!(pass(reviewer(TagKind::AutoCleared)), ["gh4"]);
        let text = |text: &str| JobFilters {
            text: text.into(),
            ..none.clone()
        };
        assert_eq!(pass(text("  panel ")), ["ab1", "cd2"]);
        assert_eq!(pass(text("EF3")), ["ef3"]);
        assert_eq!(pass(text("   ")).len(), 5);
        let all = JobFilters {
            state: Some(Status::Done),
            agent: Some("codex".into()),
            reviewer: Some(TagKind::Leader),
            text: "fix".into(),
        };
        assert_eq!(pass(all.clone()), ["ab1"]);
        let miss = JobFilters {
            text: "draw".into(),
            ..all
        };
        assert_eq!(pass(miss), Vec::<&str>::new());
    }

    #[test]
    fn filter_lists_offer_what_the_jobs_have_and_keep_the_picked_value() {
        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        tab.set_rows(room, rows(filter_rows()));
        let labels = |tab: &JobsTab, facet| -> Vec<String> {
            tab.choices(facet).iter().map(Choice::label).collect()
        };
        assert_eq!(
            labels(&tab, Facet::State),
            ["all", "running", "done", "failed"]
        );
        assert_eq!(labels(&tab, Facet::Agent), ["all", "claude", "codex"]);
        assert_eq!(
            labels(&tab, Facet::Reviewer),
            [
                "all",
                "leader reviewed",
                "user reviewed",
                "not reviewed",
                "model checked, no person"
            ]
        );
        assert_eq!(tab.chosen(Facet::State).label(), "all");

        tab.choose(Choice::State(Some(Status::Running)));
        assert_eq!(tab.chosen(Facet::State).label(), "running");
        assert_eq!(shown(&tab), ["ij5"]);

        // The job finished: the list is filtered again, and the picked state stays on offer.
        let mut finished = filter_rows();
        finished[4].status = Status::Done;
        assert!(tab.set_rows(room, rows(finished)));
        assert!(shown(&tab).is_empty());
        assert_eq!(
            labels(&tab, Facet::State),
            ["all", "running", "done", "failed"]
        );
        tab.choose(Choice::State(None));
        assert_eq!(tab.visible_len(), 5);
        assert_eq!(labels(&tab, Facet::State), ["all", "done", "failed"]);
    }

    #[test]
    fn typing_filters_the_list_and_escape_clears_the_text() {
        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        tab.set_rows(room, rows(filter_rows()));
        tab.toggle("ab1");
        assert_eq!(tab.type_filter("l", Some("l")), (Outcome::Edited, true));
        tab.type_filter("o", Some("o"));
        tab.type_filter("g", Some("g"));
        assert_eq!(shown(&tab), ["ef3"]);
        // The open panel stays when its row is filtered out.
        assert_eq!(tab.open(), Some("ab1"));
        assert_eq!(tab.row_list().len(), 5);
        assert_eq!(tab.type_filter("left", None), (Outcome::Edited, false));
        assert_eq!(tab.type_filter("enter", None), (Outcome::Submit, false));
        assert_eq!(shown(&tab), ["ef3"]);
        assert_eq!(tab.type_filter("escape", None), (Outcome::Cancel, true));
        assert_eq!(tab.filter_input().text(), "");
        assert_eq!(tab.visible_len(), 5);

        // Another room starts with no filters.
        tab.choose(Choice::Agent(Some("claude".into())));
        tab.show_room(Path::new("/b"));
        assert_eq!(tab.chosen(Facet::Agent), Choice::Agent(None));
        assert_eq!(tab.visible_len(), 0);
    }

    #[test]
    fn the_panel_toggles_loads_once_and_reloads_a_finished_job() {
        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        let running = view("a1", Status::Running, None);
        assert!(tab.set_rows(room, rows(vec![JobRow::from_view(&running)])));
        assert!(!tab.set_rows(room, rows(vec![JobRow::from_view(&running)])));
        assert!(!tab.set_rows(Path::new("/other"), rows(Vec::new())));

        assert_eq!(tab.toggle("a1").as_deref(), Some("a1"));
        assert_eq!(tab.open(), Some("a1"));
        assert_eq!(tab.detail("a1"), Some(&Loaded::Loading));
        // A load in flight is not started again.
        assert_eq!(tab.load_if_needed(), None);
        assert!(tab.set_detail(room, "a1", Ok(detail(running.clone()))));
        assert_eq!(tab.load_if_needed(), None);

        // Clicking the same row closes; opening again uses the cache.
        assert_eq!(tab.toggle("a1"), None);
        assert_eq!(tab.open(), None);
        assert_eq!(tab.toggle("a1"), None);
        assert_eq!(tab.open(), Some("a1"));

        // The job finished: the row moved on, so the panel reads it again.
        let done = view("a1", Status::Done, Some(running.started));
        tab.set_rows(room, rows(vec![JobRow::from_view(&done)]));
        assert_eq!(tab.load_if_needed().as_deref(), Some("a1"));
        assert!(!tab.set_detail(Path::new("/other"), "a1", Err("x".into())));
        assert!(tab.set_detail(room, "a1", Ok(detail(done))));
        assert_eq!(tab.load_if_needed(), None);

        tab.close();
        assert_eq!(tab.open(), None);
        assert!(!tab.set_detail(room, "a1", Err("late".into())));

        // Another room starts clean.
        tab.show_room(Path::new("/b"));
        assert!(tab.rows().is_none());
        assert!(tab.detail("a1").is_none());
    }

    #[test]
    fn prompt_parts_map_to_labels_and_lines() {
        for (name, label) in [
            ("task", "Task"),
            ("brief_goal", "Goal"),
            ("brief_decided", "Decided"),
            ("brief_limits", "Limits"),
            ("brief_where", "Where"),
            ("brief_done", "Done when"),
            ("call_options", "Call options"),
            ("worktree", "Worktree"),
            ("saved_work", "Saved work"),
            ("pending_work", "Pending work"),
            ("previous_session", "Previous session"),
            ("interruption", "Interruption"),
            ("vault_pointers", "Vault pointers"),
            ("vault_draft", "Vault draft"),
            ("stored_facts", "Stored facts"),
            ("automatic_gate", "Automatic gate"),
            ("report", "Report"),
            ("capabilities", "Capabilities"),
        ] {
            assert_eq!(prompt_part_label(name), label, "{name}");
        }
        assert_eq!(prompt_part_label("something_new"), "something_new");
        let part = PromptPart {
            name: "brief_goal".into(),
            author: "caller".into(),
            bytes: 120,
        };
        assert_eq!(prompt_part_line(&part), "Goal · caller · 120 B");
        assert_eq!(
            prompt_part_line(&PromptPart {
                name: "task".into(),
                author: "job".into(),
                bytes: 5 * 1024,
            }),
            "Task · job · 5.0 KiB"
        );
    }

    #[test]
    fn a_receipt_counts_only_for_a_diff_on_screen_and_until_the_job_moves_on() {
        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        let waiting = JobRow::from_view(&view("a1", Status::Review, None));
        tab.set_rows(room, rows(vec![waiting.clone()]));
        tab.toggle("a1");
        let doc = || {
            Ok(DiffDoc::new(
                "c1".into(),
                "r1".into(),
                "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-\told\n+new\n".into(),
            ))
        };

        // A read that ends after the view closed gives nothing.
        assert_eq!(tab.open_diff().as_deref(), Some("a1"));
        assert!(tab.close_diff());
        assert!(!tab.set_diff(room, "a1", doc()));
        assert_eq!(tab.receipt("a1"), None);

        tab.open_diff();
        assert!(tab.set_diff(room, "a1", doc()));
        assert_eq!(tab.receipt("a1"), Some("r1"));
        let Some(DiffLoad::Ready(diff)) = tab.diff() else {
            panic!("no diff");
        };
        let kinds: Vec<_> = (0..diff.len())
            .filter_map(|ix| diff.line(ix))
            .map(|(_, kind)| kind)
            .collect();
        use LineKind::{Added, File, Hunk, Removed};
        assert_eq!(kinds, [File, File, File, Hunk, Removed, Added]);
        assert_eq!(diff.line(4).unwrap().0, "-    old");

        let running = JobRow {
            status: Status::Running,
            ..waiting
        };
        tab.set_rows(room, rows(vec![running]));
        assert_eq!(tab.receipt("a1"), None);
    }

    #[test]
    fn dropped_changes_and_line_notes_stay_with_the_commit_they_were_picked_on() {
        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        tab.set_rows(
            room,
            rows(vec![JobRow::from_view(&view("a1", Status::Review, None))]),
        );
        tab.toggle("a1");
        let unit = |id, start, end| Unit {
            id,
            header: Some("@@".into()),
            whole: None,
            spans: vec![Span {
                path: "x".into(),
                start,
                end,
            }],
        };
        let doc = |commit: &str| {
            let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n\
                        @@ -9 +9 @@\n-nine\n+9\n";
            Ok(DiffDoc::new(commit.into(), "r1".into(), text.into())
                .with_units(vec![unit(1, 3, 6), unit(2, 6, 9)]))
        };
        tab.open_diff();
        assert!(tab.set_diff(room, "a1", doc("c1")));

        let (diff, marks) = tab.marked_diff().unwrap();
        assert_eq!(diff.unit_from(6).map(|unit| unit.id), Some(2));
        assert_eq!(diff.unit_from(4), None);
        // A header line takes no note.
        assert!(!marks.edit(&diff, 3));
        assert!(marks.edit(&diff, 5));
        assert_eq!(marks.editing(), Some((5, "x:1".into())));
        marks.input = LineInput::new(" keep the old name ");
        // Moving to another line keeps what was typed.
        assert!(marks.edit(&diff, 7));
        assert!(marks.has_note(5));
        // The line being typed counts as it reads now.
        marks.input = LineInput::new("why?");
        assert_eq!(marks.notes().len(), 2);
        marks.cancel_note();
        assert_eq!(marks.notes().len(), 1);
        assert_eq!(marks.notes()[0].text, "keep the old name");
        marks.toggle_drop(2);
        assert_eq!(marks.dropped(), [2]);
        assert!(!marks.drops_everything());
        marks.toggle_drop(1);
        assert!(marks.drops_everything());
        marks.toggle_drop(1);

        // The same commit shown again keeps them.
        assert!(tab.close_diff());
        tab.open_diff();
        assert!(tab.set_diff(room, "a1", doc("c1")));
        assert_eq!(tab.marks("a1").unwrap().dropped(), [2]);
        assert_eq!(tab.marks("a1").unwrap().notes().len(), 1);
        // An emptied note goes away.
        let (diff, marks) = tab.marked_diff().unwrap();
        assert!(marks.edit(&diff, 5));
        marks.input = LineInput::default();
        marks.save_note();
        assert!(marks.notes().is_empty());

        // Another commit starts clean: its lines and changes are others.
        assert!(tab.set_diff(room, "a1", doc("c2")));
        assert_eq!(tab.marks("a1").unwrap().dropped(), Vec::<usize>::new());
        tab.clear_marks("a1");
        assert!(tab.marks("a1").is_none());
    }

    #[test]
    fn only_changes_picked_on_the_landed_diff_are_reverted() {
        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        tab.set_rows(
            room,
            rows(vec![JobRow::from_view(&view("a1", Status::Done, None))]),
        );
        tab.toggle("a1");
        let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n";
        let doc = || DiffDoc::new("c1".into(), "r1".into(), text.into());
        let units = || {
            vec![Unit {
                id: 1,
                header: Some("@@ -1 +1 @@".into()),
                whole: None,
                spans: vec![Span {
                    path: "x".into(),
                    start: 3,
                    end: 6,
                }],
            }]
        };
        tab.open_diff();
        // Dropped while the job waited: the same commit, once landed, starts clean.
        assert!(tab.set_diff(room, "a1", Ok(doc().with_units(units()))));
        let (_, marks) = tab.marked_diff().unwrap();
        marks.toggle_drop(1);
        assert!(marks.to_revert().is_empty());

        assert!(tab.set_diff(room, "a1", Ok(doc().with_landed_units(units()))));
        let (diff, marks) = tab.marked_diff().unwrap();
        assert!(marks.to_revert().is_empty());
        marks.toggle_drop(1);
        assert_eq!(marks.to_revert(), [1]);
        // A landed job takes no line notes.
        assert!(!marks.edit(&diff, 5));
    }

    #[test]
    fn one_cancel_at_a_time_and_its_error_expires() {
        const CANCEL_ERROR_FOR: std::time::Duration = std::time::Duration::from_secs(8);
        let now = Instant::now();
        let mut tab = JobsTab::default();
        assert_eq!(tab.start_command("a1").as_deref(), Some("a1"));
        assert_eq!(tab.start_command("a2"), None);
        assert!(tab.busy_elsewhere("a2") && !tab.busy_elsewhere("a1"));
        tab.finish_command("a1", Err("no longer running".into()), now, CANCEL_ERROR_FOR);
        assert_eq!(tab.running, None);
        assert!(!tab.busy_elsewhere("a2"));
        assert_eq!(tab.command_error("a1", now), Some("no longer running"));
        assert_eq!(tab.command_error("a2", now), None);
        assert_eq!(tab.command_error("a1", now + CANCEL_ERROR_FOR), None);
        assert!(tab.start_command("a1").is_some());
        assert_eq!(tab.command_error("a1", now), None);
    }

    #[test]
    fn titles_cut_shared_boilerplate_and_long_paths() {
        assert_eq!(
            title(
                "Implement module src/util/retry.js exactly as specified in docs/retry.md of \
                 the Node.js project at /home/u/app.\nMore"
            ),
            "Implement module retry.js"
        );
        assert_eq!(
            title("## In the repository at /home/u/app, fix `crates/core/src/mod.rs`:"),
            "Fix src/mod.rs"
        );
        assert_eq!(
            title("Add tests of the Node.js project for [the queue](docs/q.md)."),
            "Add tests for the queue"
        );
        assert_eq!(title("Allow read and/or write"), "Allow read and/or write");
        assert_eq!(
            title("**Project:** calculadora, a small one.\n\nWrite the lexer."),
            "Write the lexer"
        );
        assert_eq!(title("Project: calculadora"), "Project: calculadora");
        assert_eq!(title("```\n"), "Untitled job");
    }

    #[test]
    fn clipping_ends_on_a_word() {
        assert_eq!(clip_words("Fix the panel", 20), "Fix the panel");
        assert_eq!(clip_words("Fix the panel", 11), "Fix the…");
        assert_eq!(clip_words("Fix the panel", 8), "Fix the…");
        assert_eq!(clip_words("ééééé", 3), "éé…");
        assert_eq!(clip_words("Fix", 0), "");
    }

    #[test]
    fn a_failure_cause_comes_without_the_recovery_steps() {
        let recovery = "Job worktree retained at /w/a/checkout on roomia/a/work.\n\
                        Inspect it with `git -C /w/a/checkout status`.\n\
                        Release it with `git -C /p update-ref -d refs/x abc`.";
        let error = format!("{recovery}: copilot CLI exited:\n/usr/lib/a/b/copilot was killed");
        assert_eq!(cause(&error), "copilot CLI exited: copilot was killed");
        let pending = format!(
            "{recovery}\nThe branch also holds the work of job b at c: merge it only once that \
             job has landed.: sandbox unavailable"
        );
        assert_eq!(cause(&pending), "sandbox unavailable");
        assert_eq!(cause(recovery), "no cause was recorded");
        let left = format!("{recovery}: {LEFT_FILES}, so a usable result may exist: a.rs: killed");
        assert_eq!(cause(&left), "killed");
        assert_eq!(
            cause(
                "senior role violation (observed during the call; concurrent changes may be \
                   involved):\nwrite outside the role's edit scope: /p/.roomia/board.md\nUndo"
            ),
            "senior role violation: write outside the role's edit scope: board.md"
        );
        assert_eq!(technical(&error, false), error);
        assert_eq!(
            technical(&error, true),
            "Job worktree retained at /w/a/checkout on roomia/a/work: copilot CLI exited:\n\
             /usr/lib/a/b/copilot was killed"
        );
    }

    #[test]
    fn a_record_without_changes_has_nothing_to_save() {
        assert!(nothing_to_save(br#"{"status":"failed"}"#));
        assert!(!nothing_to_save(br#"{"changes":"src/a.rs"}"#));
        assert!(!nothing_to_save(
            br#"{"error":"could not snapshot the job worktree"}"#
        ));
        assert!(!nothing_to_save(br#"{"merge":{"head":"abc"}}"#));
        assert!(!nothing_to_save(b"half"));
    }
}
