//! The Jobs tab with no GPUI types: history rows, their text, the result colours and the side
//! panel with its cache of loaded details. Reads live in `job_read`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Instant,
};

use chrono::{DateTime, Local, Utc};
use roomia_core::{
    jobs::{Status, elapsed},
    view::{JobView, QuotaAttemptView, UsageChange},
};

use super::{plans::PlanSummary, room::JobState};
use crate::theme::{Color, Theme};

/// One line of the history list.
#[derive(Clone, Debug, PartialEq)]
pub struct JobRow {
    pub id: String,
    pub status: Status,
    pub agent: String,
    /// Empty when the job ran on the agent's default model.
    pub model: String,
    pub title: String,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub merge_started: Option<DateTime<Utc>>,
}

impl JobRow {
    pub fn from_view(job: &JobView) -> Self {
        Self {
            id: job.id.clone(),
            status: job.status,
            agent: job.agent.clone(),
            model: job.model.clone().unwrap_or_default(),
            title: title(&job.full_task),
            started: job.started,
            finished: job.finished,
            merge_started: job.merge_started,
        }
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
}

/// The first non-empty line of a task, with runs of spaces folded.
pub fn title(task: &str) -> String {
    task.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|| "Untitled job".into())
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
            format!("{real} of {estimate} estimated ({percent}%)")
        }
        None => format!("{real}, no estimate"),
    }
}

/// A moment in local time, with the date.
pub fn local_time(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// The word the panel uses for a job's result or state.
pub fn result_label(status: Status) -> &'static str {
    match status {
        Status::Done => "done",
        Status::Failed => "failed",
        Status::LimitHit => "limit hit",
        Status::Timeout => "timeout",
        Status::Blocked => "blocked",
        Status::Running => "running",
        Status::Waiting => "waiting",
        Status::Queued => "queued",
        Status::Handoff => "handoff",
        Status::Merging => "merging",
    }
}

/// The dot of a row: finished results get their own colours, live jobs use the Chairs card's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dot {
    Done,
    Failed,
    /// Limit hit or timeout.
    Stopped,
    Blocked,
    Live(JobState),
}

impl Dot {
    pub fn of(status: Status) -> Self {
        match status {
            Status::Done => Self::Done,
            Status::Failed => Self::Failed,
            Status::LimitHit | Status::Timeout => Self::Stopped,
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
        JobState::Merging => (c.accent_3, c.accent.alpha(theme.opacity.pill)),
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

/// One quota attempt as a line: `work · m1 · 5 h 10% → 14% · weekly 2% → 3%`.
pub fn quota_line(attempt: &QuotaAttemptView) -> String {
    let mut parts = vec![attempt.account.clone()];
    if let Some(model) = &attempt.model {
        parts.push(match attempt.effort {
            Some(effort) => format!("{model} {}", effort.name()),
            None => model.clone(),
        });
    }
    let change = |name: &str, change: Option<UsageChange>| {
        change.map(|change| match change.after {
            Some(after) => format!("{name} {:.0}% → {after:.0}%", change.before),
            None => format!("{name} {:.0}% at start", change.before),
        })
    };
    parts.extend(change("5 h", attempt.five_hour));
    parts.extend(change("weekly", attempt.weekly));
    if attempt.five_hour.is_none() && attempt.weekly.is_none() {
        parts.push("no reading".into());
    }
    parts.join(" · ")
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
}

#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    Loading,
    Ready(Box<JobDetail>),
    Failed(String),
}

/// One read of the Jobs tab: every job, newest first, and the room's saved plans.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
    pub rows: Vec<JobRow>,
    pub plans: Vec<PlanSummary>,
}

/// A line of the history list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A group's header: the plan's index in `History::plans`, `None` for jobs of no plan.
    Group(Option<usize>),
    /// A job: its index in `History::rows`.
    Job(usize),
}

/// The history grouped by plan. Each group holds its jobs newest first, and the group with the
/// newest job comes first. Jobs of no plan form a "No plan" group. With no job in any plan the
/// list is not grouped.
pub fn group(rows: &[JobRow], plans: &[PlanSummary]) -> Vec<Entry> {
    let plan_of = |row: &JobRow| plans.iter().position(|plan| plan.has_job(&row.id));
    let mut groups: Vec<(Option<usize>, Vec<usize>)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let plan = plan_of(row);
        match groups.iter_mut().find(|(key, _)| *key == plan) {
            Some((_, jobs)) => jobs.push(index),
            None => groups.push((plan, vec![index])),
        }
    }
    if groups.iter().all(|(plan, _)| plan.is_none()) {
        return (0..rows.len()).map(Entry::Job).collect();
    }
    let mut entries = Vec::with_capacity(rows.len() + groups.len());
    for (plan, jobs) in groups {
        entries.push(Entry::Group(plan));
        entries.extend(jobs.into_iter().map(Entry::Job));
    }
    entries
}

/// History rows of the selected room, the open panel and every detail loaded so far.
#[derive(Debug, Default)]
pub struct JobsTab {
    room: Option<PathBuf>,
    rows: Option<Result<Vec<JobRow>, String>>,
    plans: Vec<PlanSummary>,
    entries: Vec<Entry>,
    open: Option<String>,
    details: HashMap<String, Loaded>,
    /// A cancel in progress, by job id.
    pub cancelling: Option<String>,
    cancel_error: Option<(String, String, Instant)>,
}

impl JobsTab {
    /// Forgets everything when another room is shown.
    pub fn show_room(&mut self, room: &Path) {
        if self.room.as_deref() != Some(room) {
            *self = Self {
                room: Some(room.to_owned()),
                ..Self::default()
            };
        }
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

    pub fn plans(&self) -> &[PlanSummary] {
        &self.plans
    }

    /// The list's lines: plan headers and jobs (`group`).
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Applies a history read. A read for another room is dropped. Returns whether anything shown
    /// changed.
    pub fn set_rows(&mut self, room: &Path, history: Result<History, String>) -> bool {
        if self.room.as_deref() != Some(room) {
            return false;
        }
        let (rows, plans) = match history {
            Ok(history) => (Ok(history.rows), history.plans),
            Err(error) => (Err(error), Vec::new()),
        };
        if self.rows.as_ref() == Some(&rows) && self.plans == plans {
            return false;
        }
        self.entries = match &rows {
            Ok(rows) => group(rows, &plans),
            Err(_) => Vec::new(),
        };
        self.rows = Some(rows);
        self.plans = plans;
        true
    }

    pub fn open(&self) -> Option<&str> {
        self.open.as_deref()
    }

    /// A click on a row: opens its panel, or closes it when it is already open. Returns the id
    /// to load when the panel needs a read.
    pub fn toggle(&mut self, id: &str) -> Option<String> {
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
                row.status == detail.job.status && row.finished == detail.job.finished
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

    /// Starts a cancel unless one is running. Returns the id to cancel.
    pub fn start_cancel(&mut self, id: &str) -> Option<String> {
        if self.cancelling.is_some() {
            return None;
        }
        self.cancel_error = None;
        self.cancelling = Some(id.to_owned());
        Some(id.to_owned())
    }

    /// A failure stays visible for `visible_for` (`jobs.cancel_error_visible_s`).
    pub fn finish_cancel(
        &mut self,
        id: &str,
        result: Result<(), String>,
        now: Instant,
        visible_for: std::time::Duration,
    ) {
        if self.cancelling.as_deref() == Some(id) {
            self.cancelling = None;
        }
        if let Err(message) = result {
            self.cancel_error = Some((id.to_owned(), message, now + visible_for));
        }
    }

    pub fn cancel_error(&self, id: &str, now: Instant) -> Option<&str> {
        match &self.cancel_error {
            Some((job, message, until)) if job == id && now < *until => Some(message),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::adapter::Effort;

    use super::*;
    use crate::state::plans::tests as plan_tests;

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
            effort: None,
            role: None,
            status,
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
            stale: false,
            progress: None,
            error: None,
            quota_attempts: Vec::new(),
        }
    }

    fn detail(job: JobView) -> JobDetail {
        JobDetail {
            job,
            reply: None,
            reply_cut: false,
            log: None,
        }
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
            "work · m1 high · 5 h 17% → 44% · weekly 2% at start"
        );
        attempt.five_hour = None;
        attempt.weekly = None;
        attempt.model = None;
        assert_eq!(quota_line(&attempt), "work · no reading");
    }

    fn rows(rows: Vec<JobRow>) -> Result<History, String> {
        Ok(History {
            rows,
            plans: Vec::new(),
        })
    }

    #[test]
    fn history_groups_by_plan_with_the_newest_group_first() {
        let row = |id: &str| JobRow::from_view(&view(id, Status::Done, None));
        // Newest first, as the history comes.
        let list = [row("n1"), row("p1a"), row("p2a"), row("n2"), row("p1b")];
        let summary = |id: &str, jobs: &[&str]| {
            let tasks = jobs
                .iter()
                .enumerate()
                .map(|(n, job)| plan_tests::task(n + 1, Some(*job)))
                .collect();
            let done = |_: &str| Some(plan_tests::facts(Status::Done));
            PlanSummary::build(&plan_tests::plan(id, tasks), done)
        };
        let plans = [summary("p2", &["p2a"]), summary("p1", &["p1a", "p1b"])];
        assert_eq!(
            group(&list, &plans),
            [
                Entry::Group(None),
                Entry::Job(0),
                Entry::Job(3),
                Entry::Group(Some(1)),
                Entry::Job(1),
                Entry::Job(4),
                Entry::Group(Some(0)),
                Entry::Job(2)
            ]
        );
        // No job in any plan: a plain list, no "No plan" header.
        assert_eq!(group(&list[..1], &plans), [Entry::Job(0)]);
        assert_eq!(group(&list, &[]).len(), list.len());
        assert!(group(&[], &plans).is_empty());

        let room = Path::new("/room");
        let mut tab = JobsTab::default();
        tab.show_room(room);
        let history = History {
            rows: list.to_vec(),
            plans: plans.to_vec(),
        };
        assert!(tab.set_rows(room, Ok(history.clone())));
        assert_eq!(tab.entries().len(), 8);
        assert_eq!(tab.plans()[1].progress(), "2/2");
        assert!(!tab.set_rows(room, Ok(history)));
        assert!(tab.set_rows(room, Err("unreadable".into())));
        assert!(tab.entries().is_empty() && tab.plans().is_empty());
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
    fn one_cancel_at_a_time_and_its_error_expires() {
        const CANCEL_ERROR_FOR: std::time::Duration = std::time::Duration::from_secs(8);
        let now = Instant::now();
        let mut tab = JobsTab::default();
        assert_eq!(tab.start_cancel("a1").as_deref(), Some("a1"));
        assert_eq!(tab.start_cancel("a2"), None);
        tab.finish_cancel("a1", Err("no longer running".into()), now, CANCEL_ERROR_FOR);
        assert_eq!(tab.cancelling, None);
        assert_eq!(tab.cancel_error("a1", now), Some("no longer running"));
        assert_eq!(tab.cancel_error("a2", now), None);
        assert_eq!(tab.cancel_error("a1", now + CANCEL_ERROR_FOR), None);
        assert!(tab.start_cancel("a1").is_some());
        assert_eq!(tab.cancel_error("a1", now), None);
    }
}
