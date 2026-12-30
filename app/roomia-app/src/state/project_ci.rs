//! Pure state of the Project tab's CI sub-tab: workflow runs, selected run's checks (jobs),
//! normalized result states, duration formatting, GitHub remote parsing and stale-result
//! rejection. No GPUI types and no I/O.

use chrono::DateTime;
use roomia_core::github::{Github, Job, WorkflowRun};

/// Normalized outcome of a workflow run or job check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiResult {
    Success,
    Failure,
    Running,
    Queued,
    Cancelled,
    Skipped,
    Neutral,
    Unknown,
}

impl CiResult {
    /// Derives a display result from GitHub Actions `status` and optional `conclusion`.
    pub fn from_github(status: &str, conclusion: Option<&str>) -> Self {
        if let Some(conclusion) = conclusion.map(str::trim).filter(|c| !c.is_empty()) {
            return match conclusion.to_ascii_lowercase().as_str() {
                "success" => Self::Success,
                "failure" | "timed_out" | "startup_failure" | "action_required" => Self::Failure,
                "cancelled" => Self::Cancelled,
                "skipped" => Self::Skipped,
                "neutral" | "stale" => Self::Neutral,
                _ => Self::Unknown,
            };
        }
        match status.trim().to_ascii_lowercase().as_str() {
            "in_progress" | "running" => Self::Running,
            "queued" | "waiting" | "requested" | "pending" => Self::Queued,
            _ => Self::Unknown,
        }
    }
}

/// One workflow run row in the CI list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CiRun {
    pub id: u64,
    pub subject: String,
    pub workflow_name: String,
    pub number: u64,
    pub git_ref: String,
    pub head_sha: String,
    pub result: CiResult,
    pub created_at: String,
    pub updated_at: String,
    pub url: String,
}

impl From<WorkflowRun> for CiRun {
    fn from(run: WorkflowRun) -> Self {
        let subject = run
            .display_title
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_else(|| run.workflow_name.trim())
            .to_owned();
        let git_ref = run
            .head_branch
            .as_deref()
            .map(str::trim)
            .filter(|branch| !branch.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| short_sha(&run.head_sha).to_owned());
        let result = CiResult::from_github(&run.status, run.conclusion.as_deref());
        Self {
            id: run.database_id,
            subject,
            workflow_name: run.workflow_name,
            number: run.number,
            git_ref,
            head_sha: run.head_sha,
            result,
            created_at: run.created_at,
            updated_at: run.updated_at,
            url: run.url,
        }
    }
}

impl CiRun {
    /// Parses `created_at` (falling back to `updated_at`) as a UTC Unix timestamp in seconds.
    pub fn timestamp(&self) -> Option<i64> {
        parse_timestamp(&self.created_at).or_else(|| parse_timestamp(&self.updated_at))
    }
}

/// One check (job) belonging to the selected workflow run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CiCheck {
    pub id: u64,
    pub name: String,
    pub result: CiResult,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub url: String,
}

impl From<Job> for CiCheck {
    fn from(job: Job) -> Self {
        let result = CiResult::from_github(&job.status, job.conclusion.as_deref());
        Self {
            id: job.database_id,
            name: job.name,
            result,
            started_at: job.started_at,
            completed_at: job.completed_at,
            url: job.url,
        }
    }
}

impl CiCheck {
    /// Elapsed duration in seconds: `completed_at - started_at`, or `now_ts - started_at` while
    /// running. `None` when timestamps are absent or unparseable.
    pub fn duration_seconds(&self, now_ts: i64) -> Option<i64> {
        let started = parse_timestamp(self.started_at.as_deref()?)?;
        if let Some(completed) = self.completed_at.as_deref().and_then(parse_timestamp) {
            return Some((completed - started).max(0));
        }
        if self.result == CiResult::Running {
            return Some((now_ts - started).max(0));
        }
        None
    }
}

/// Short elapsed time for a check row: `42s`, `3m 12s`, or `1h 04m`.
pub fn format_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        let mins = seconds / 60;
        let secs = seconds % 60;
        if secs == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {secs:02}s")
        }
    } else {
        let hours = seconds / 3600;
        let mins = (seconds % 3600) / 60;
        format!("{hours}h {mins:02}m")
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn parse_timestamp(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

/// Extracts a `github.com` `owner/repository` from `git remote -v` output.
/// Prefers `origin` when it points to `github.com`; otherwise returns the first valid
/// `github.com` remote. Never returns credentials or non-GitHub hosts.
pub fn parse_github_repository(remotes: &str) -> Option<String> {
    let mut fallback = None;
    for line in remotes.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(repo) = github_owner_repo(url) else {
            continue;
        };
        if name == "origin" {
            return Some(repo);
        }
        if fallback.is_none() {
            fallback = Some(repo);
        }
    }
    fallback
}

fn github_owner_repo(url: &str) -> Option<String> {
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_port.split(':').next().unwrap_or(host_port);
        (host, path)
    } else {
        let (left, path) = url.split_once(':')?;
        if left.contains(['/', '\\']) {
            return None;
        }
        let host = left.rsplit('@').next().unwrap_or(left);
        (host, path)
    };
    if !matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com" | "ssh.github.com"
    ) {
        return None;
    }
    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    Github::new(trimmed).ok()?;
    Some(trimmed.to_owned())
}

/// Load status of the workflow runs list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RunsStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed(String),
}

/// Load status of the selected run's jobs (checks).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum JobsStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed(String),
}

/// Pure state for the CI sub-tab: runs list, selection, selected run's checks, and generation
/// counters that drop stale background replies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectCiState {
    runs: Vec<CiRun>,
    runs_status: RunsStatus,
    runs_gen: u64,
    selected_run_id: Option<u64>,
    jobs: Vec<CiCheck>,
    jobs_status: JobsStatus,
    jobs_gen: u64,
}

impl ProjectCiState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears runs, selection and jobs, invalidating every in-flight request.
    pub fn reset(&mut self) {
        self.runs.clear();
        self.runs_status = RunsStatus::Idle;
        self.runs_gen = self.runs_gen.wrapping_add(1);
        self.selected_run_id = None;
        self.jobs.clear();
        self.jobs_status = JobsStatus::Idle;
        self.jobs_gen = self.jobs_gen.wrapping_add(1);
    }

    /// Starts a workflow runs load and returns the generation token that tags the reply.
    pub fn begin_runs_load(&mut self) -> u64 {
        self.runs_gen = self.runs_gen.wrapping_add(1);
        self.runs_status = RunsStatus::Loading;
        self.runs_gen
    }

    /// Applies a workflow runs reply. Stale replies (generation mismatch) are dropped.
    pub fn apply_runs(
        &mut self,
        generation: u64,
        result: Result<Vec<WorkflowRun>, String>,
    ) -> bool {
        if generation != self.runs_gen {
            return false;
        }
        match result {
            Ok(runs) => {
                self.runs = runs.into_iter().map(CiRun::from).collect();
                self.runs_status = RunsStatus::Ready;
                if let Some(selected) = self.selected_run_id
                    && !self.runs.iter().any(|run| run.id == selected)
                {
                    self.clear_selection();
                }
            }
            Err(error) => {
                self.runs_status = RunsStatus::Failed(error);
            }
        }
        true
    }

    /// Selects a run by its `database_id`. Returns `Some(jobs_gen)` when jobs should be fetched.
    pub fn select_run(&mut self, run_id: u64) -> Option<u64> {
        if !self.runs.iter().any(|run| run.id == run_id) {
            return None;
        }
        if self.selected_run_id == Some(run_id)
            && matches!(self.jobs_status, JobsStatus::Loading | JobsStatus::Ready)
        {
            return None;
        }
        self.selected_run_id = Some(run_id);
        self.jobs.clear();
        self.jobs_gen = self.jobs_gen.wrapping_add(1);
        self.jobs_status = JobsStatus::Loading;
        Some(self.jobs_gen)
    }

    /// Selects a run by list index. Returns `Some((run_id, jobs_gen))` when jobs should be fetched.
    pub fn select_index(&mut self, index: usize) -> Option<(u64, u64)> {
        let run_id = self.runs.get(index)?.id;
        let generation = self.select_run(run_id)?;
        Some((run_id, generation))
    }

    /// Moves selection down one row. Returns `Some((run_id, jobs_gen))` when jobs should be fetched.
    pub fn select_next(&mut self) -> Option<(u64, u64)> {
        if self.runs.is_empty() {
            return None;
        }
        let next = match self.selected_index() {
            Some(ix) => (ix + 1).min(self.runs.len() - 1),
            None => 0,
        };
        self.select_index(next)
    }

    /// Moves selection up one row. Returns `Some((run_id, jobs_gen))` when jobs should be fetched.
    pub fn select_prev(&mut self) -> Option<(u64, u64)> {
        if self.runs.is_empty() {
            return None;
        }
        let prev = match self.selected_index() {
            Some(ix) => ix.saturating_sub(1),
            None => 0,
        };
        self.select_index(prev)
    }

    /// Forces a fresh jobs fetch for the currently selected run (e.g. on Refresh or Retry).
    pub fn reload_selected_jobs(&mut self) -> Option<(u64, u64)> {
        let run_id = self.selected_run_id?;
        self.jobs_gen = self.jobs_gen.wrapping_add(1);
        self.jobs_status = JobsStatus::Loading;
        Some((run_id, self.jobs_gen))
    }

    /// Clears the selected run and its jobs, invalidating any in-flight jobs load.
    pub fn clear_selection(&mut self) {
        self.selected_run_id = None;
        self.jobs.clear();
        self.jobs_status = JobsStatus::Idle;
        self.jobs_gen = self.jobs_gen.wrapping_add(1);
    }

    /// Applies a jobs reply for `run_id`. Drops stale replies if the generation or selected run
    /// no longer matches.
    pub fn apply_jobs(
        &mut self,
        generation: u64,
        run_id: u64,
        result: Result<Vec<Job>, String>,
    ) -> bool {
        if generation != self.jobs_gen || self.selected_run_id != Some(run_id) {
            return false;
        }
        match result {
            Ok(jobs) => {
                self.jobs = jobs.into_iter().map(CiCheck::from).collect();
                self.jobs_status = JobsStatus::Ready;
            }
            Err(error) => {
                self.jobs_status = JobsStatus::Failed(error);
            }
        }
        true
    }

    pub fn runs(&self) -> &[CiRun] {
        &self.runs
    }

    pub fn runs_status(&self) -> &RunsStatus {
        &self.runs_status
    }

    pub fn selected_run_id(&self) -> Option<u64> {
        self.selected_run_id
    }

    pub fn selected_index(&self) -> Option<usize> {
        let id = self.selected_run_id?;
        self.runs.iter().position(|run| run.id == id)
    }

    pub fn selected_run(&self) -> Option<&CiRun> {
        let id = self.selected_run_id?;
        self.runs.iter().find(|run| run.id == id)
    }

    pub fn jobs(&self) -> &[CiCheck] {
        &self.jobs
    }

    pub fn jobs_status(&self) -> &JobsStatus {
        &self.jobs_status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_run(
        id: u64,
        title: &str,
        branch: Option<&str>,
        conclusion: Option<&str>,
    ) -> WorkflowRun {
        WorkflowRun {
            database_id: id,
            display_title: title.into(),
            workflow_name: "CI".into(),
            number: id,
            attempt: 1,
            head_branch: branch.map(str::to_owned),
            head_sha: "0123456789abcdef".into(),
            event: "push".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:01:00Z".into(),
            status: if conclusion.is_some() {
                "completed".into()
            } else {
                "in_progress".into()
            },
            conclusion: conclusion.map(str::to_owned),
            url: format!("https://github.com/example/project/actions/runs/{id}"),
        }
    }

    fn sample_job(id: u64, name: &str, status: &str, conclusion: Option<&str>) -> Job {
        Job {
            database_id: id,
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(str::to_owned),
            started_at: Some("2026-01-01T00:00:00Z".into()),
            completed_at: Some("2026-01-01T00:01:15Z".into()),
            url: format!("https://github.com/example/project/actions/runs/1/job/{id}"),
            steps: Vec::new(),
        }
    }

    #[test]
    fn maps_github_status_and_conclusion_to_result() {
        assert_eq!(
            CiResult::from_github("completed", Some("success")),
            CiResult::Success
        );
        assert_eq!(
            CiResult::from_github("completed", Some("failure")),
            CiResult::Failure
        );
        assert_eq!(
            CiResult::from_github("completed", Some("timed_out")),
            CiResult::Failure
        );
        assert_eq!(
            CiResult::from_github("completed", Some("cancelled")),
            CiResult::Cancelled
        );
        assert_eq!(
            CiResult::from_github("completed", Some("skipped")),
            CiResult::Skipped
        );
        assert_eq!(
            CiResult::from_github("completed", Some("neutral")),
            CiResult::Neutral
        );
        assert_eq!(
            CiResult::from_github("in_progress", None),
            CiResult::Running
        );
        assert_eq!(
            CiResult::from_github("in_progress", Some("")),
            CiResult::Running
        );
        assert_eq!(CiResult::from_github("queued", None), CiResult::Queued);
        assert_eq!(CiResult::from_github("completed", None), CiResult::Unknown);
    }

    #[test]
    fn converts_run_subject_and_ref_fallbacks() {
        let run = CiRun::from(sample_run(
            10,
            "Fix build\n\nMore details",
            Some("main"),
            Some("success"),
        ));
        assert_eq!(run.subject, "Fix build");
        assert_eq!(run.git_ref, "main");
        assert_eq!(run.result, CiResult::Success);

        let detached = CiRun::from(sample_run(11, "", None, None));
        assert_eq!(detached.subject, "CI");
        assert_eq!(detached.git_ref, "0123456");
        assert_eq!(detached.result, CiResult::Running);
    }

    #[test]
    fn computes_and_formats_check_duration() {
        let done = CiCheck::from(sample_job(1, "build", "completed", Some("success")));
        assert_eq!(done.duration_seconds(999_999), Some(75));
        assert_eq!(format_duration(75), "1m 15s");
        assert_eq!(format_duration(42), "42s");
        assert_eq!(format_duration(120), "2m");
        assert_eq!(format_duration(3720), "1h 02m");

        let running = CiCheck::from(Job {
            completed_at: None,
            ..sample_job(2, "test", "in_progress", None)
        });
        let started = parse_timestamp("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(running.duration_seconds(started + 30), Some(30));
    }

    #[test]
    fn parses_github_remotes_with_origin_priority() {
        let remotes = "\
upstream\thttps://github.com/org/upstream.git (fetch)\n\
origin\tgit@github.com:me/fork.git (fetch)\n\
origin\tgit@github.com:me/fork.git (push)\n";
        assert_eq!(parse_github_repository(remotes).as_deref(), Some("me/fork"));

        let ssh = "upstream\tssh://git@ssh.github.com:443/org/repo.git (fetch)\n";
        assert_eq!(parse_github_repository(ssh).as_deref(), Some("org/repo"));

        let other = "origin\thttps://gitlab.com/org/repo.git (fetch)\n";
        assert_eq!(parse_github_repository(other), None);
    }

    #[test]
    fn drops_stale_runs_and_jobs_replies() {
        let mut state = ProjectCiState::new();
        let gen1 = state.begin_runs_load();
        let gen2 = state.begin_runs_load();
        assert!(!state.apply_runs(
            gen1,
            Ok(vec![sample_run(1, "Old", Some("main"), Some("success"))])
        ));
        assert!(state.runs().is_empty());

        assert!(state.apply_runs(
            gen2,
            Ok(vec![
                sample_run(10, "First", Some("main"), Some("success")),
                sample_run(20, "Second", Some("feat"), Some("failure")),
            ])
        ));
        assert_eq!(state.runs().len(), 2);
        assert_eq!(*state.runs_status(), RunsStatus::Ready);

        let jgen1 = state.select_run(10).unwrap();
        let jgen2 = state.select_run(20).unwrap();
        // Reply for previous run is dropped.
        assert!(!state.apply_jobs(
            jgen1,
            10,
            Ok(vec![sample_job(1, "old", "completed", Some("success"))])
        ));
        assert!(state.jobs().is_empty());
        // Reply for current run is applied.
        assert!(state.apply_jobs(
            jgen2,
            20,
            Ok(vec![sample_job(2, "test", "completed", Some("failure"))])
        ));
        assert_eq!(state.jobs().len(), 1);
        assert_eq!(state.jobs()[0].name, "test");
        assert_eq!(*state.jobs_status(), JobsStatus::Ready);

        // Refresh that drops run 20 clears selection and jobs.
        let gen3 = state.begin_runs_load();
        assert!(state.apply_runs(
            gen3,
            Ok(vec![sample_run(10, "First", Some("main"), Some("success"))])
        ));
        assert_eq!(state.selected_run_id(), None);
        assert!(state.jobs().is_empty());
    }
}
