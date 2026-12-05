//! What the centre shows for the selected room, built from core's read-only `RoomView`.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use roomia_core::{
    jobs::Status,
    leaders::LastSession,
    view::{JobView, LeaderView, RoomView},
};

#[derive(Clone, Debug, PartialEq)]
pub struct RoomDetails {
    pub room: PathBuf,
    pub name: String,
    pub workspace: PathBuf,
    pub trusted: bool,
    pub profile: Option<String>,
    pub leader: Leader,
    pub chairs_total: usize,
    pub chairs_busy: usize,
    /// One slot per chair, then any seated job whose chair is beyond the configured count.
    pub chairs: Vec<Chair>,
    /// Jobs that are not finished: seated, queued, handed off or waiting to merge.
    pub jobs: Vec<JobLine>,
    /// Accounts core could not read (for example a config folder that is gone), with the reason.
    /// The rest of the room is still shown.
    pub account_issues: Vec<(String, String)>,
    /// Accounts the Start control offers (`leader::lead_choices`); filled by `read::room`.
    pub lead_choices: Vec<super::leader::StartChoice>,
    /// Leaders of this room that run outside this window (`existing::read`); filled by
    /// `read::room`.
    pub existing: Vec<super::existing::ExistingLeader>,
    pub last_session: Option<LastSession>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Leader {
    /// `[posture] leader` names this account.
    Configured { account: String, program: String },
    /// No leader is configured for the room.
    None,
    /// The leader setting could not be read.
    Problem(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chair {
    pub number: usize,
    pub job: Option<JobLine>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Working,
    Waiting,
    Queued,
    Handoff,
    Merging,
}

impl JobState {
    fn of(status: Status) -> Option<Self> {
        Some(match status {
            Status::Running => Self::Working,
            Status::Waiting => Self::Waiting,
            Status::Queued => Self::Queued,
            Status::Handoff => Self::Handoff,
            Status::Merging => Self::Merging,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Queued => "queued",
            Self::Handoff => "handoff",
            Self::Merging => "merging",
        }
    }

    pub fn seated(self) -> bool {
        matches!(self, Self::Working | Self::Waiting)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct JobLine {
    pub id: String,
    pub chair: Option<usize>,
    /// Account or instance name, as the user named it.
    pub agent: String,
    /// The program behind the agent (`claude`, `codex`...), for its hue.
    pub program: String,
    pub model: Option<String>,
    pub state: JobState,
    pub task: String,
    pub elapsed_seconds: i64,
    pub estimate_minutes: Option<f64>,
    pub progress: Option<String>,
}

impl RoomDetails {
    pub fn from_view(view: &RoomView, now: DateTime<Utc>) -> Self {
        let profile = view.profile.as_ref().map(|profile| match profile {
            Ok(profile) => profile.label.clone(),
            Err(error) => format!("unreadable: {error}"),
        });
        let leader = match (&view.leader, &view.leader_issue) {
            (_, Some(issue)) => Leader::Problem(issue.clone()),
            (
                Some(LeaderView {
                    account, adapter, ..
                }),
                None,
            ) => Leader::Configured {
                account: account.clone(),
                program: adapter.clone(),
            },
            (None, None) => Leader::None,
        };
        let mut details = Self::new(
            view.room.clone(),
            view.project.clone(),
            view.workspace.clone(),
            view.trusted,
            profile,
            leader,
            view.chairs.total,
            &view.jobs,
            now,
        );
        details.account_issues = view
            .account_issues
            .iter()
            .map(|issue| (issue.account.clone(), issue.error.clone()))
            .collect();
        details
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        room: PathBuf,
        name: String,
        workspace: PathBuf,
        trusted: bool,
        profile: Option<String>,
        leader: Leader,
        chairs_total: usize,
        jobs: &[JobView],
        now: DateTime<Utc>,
    ) -> Self {
        let mut jobs: Vec<JobLine> = jobs
            .iter()
            .filter_map(|job| {
                Some(JobLine {
                    state: JobState::of(job.status)?,
                    id: job.id.clone(),
                    chair: job.chair,
                    agent: job.account.clone().unwrap_or_else(|| job.agent.clone()),
                    program: program_of(&job.agent).to_owned(),
                    model: job.model.clone(),
                    task: job.task.clone(),
                    elapsed_seconds: job.elapsed(now),
                    estimate_minutes: job.estimate_minutes,
                    progress: job.progress.clone(),
                })
            })
            .collect();
        jobs.sort_by(|a, b| {
            b.state
                .seated()
                .cmp(&a.state.seated())
                .then(a.chair.cmp(&b.chair))
                .then(b.elapsed_seconds.cmp(&a.elapsed_seconds))
                .then_with(|| a.id.cmp(&b.id))
        });

        let seated = |number: usize| {
            jobs.iter()
                .find(|job| job.state.seated() && job.chair == Some(number))
                .cloned()
        };
        let mut chairs: Vec<Chair> = (1..=chairs_total)
            .map(|number| Chair {
                number,
                job: seated(number),
            })
            .collect();
        chairs.extend(
            jobs.iter()
                .filter(|job| job.state.seated())
                .filter_map(|job| {
                    job.chair
                        .filter(|&chair| chair > chairs_total)
                        .map(|c| (c, job))
                })
                .map(|(number, job)| Chair {
                    number,
                    job: Some(job.clone()),
                }),
        );
        let chairs_busy = chairs.iter().filter(|chair| chair.job.is_some()).count();
        Self {
            room,
            name,
            workspace,
            trusted,
            profile,
            leader,
            chairs_total,
            chairs_busy,
            chairs,
            jobs,
            account_issues: Vec::new(),
            lead_choices: Vec::new(),
            existing: Vec::new(),
            last_session: None,
        }
    }
}

/// The program behind an instance name: `claude2` is `claude`, `codex-review` is `codex`. Names
/// that do not start with a known program are returned as they are.
pub fn program_of(agent: &str) -> &str {
    const PROGRAMS: [&str; 9] = [
        "claude", "codex", "opencode", "copilot", "local", "agy", "gemini", "cursor", "devin",
    ];
    PROGRAMS
        .into_iter()
        .find(|program| agent.starts_with(program))
        .unwrap_or(agent)
}

/// `02:14`, `1:02:14` past an hour.
pub fn clock(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// A path for display, with the home folder shown as `~`.
pub fn short_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(rest) = path.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    fn job(
        id: &str,
        status: Status,
        chair: Option<usize>,
        minutes: i64,
        now: DateTime<Utc>,
    ) -> JobView {
        JobView {
            id: id.into(),
            chair,
            label: String::new(),
            agent: "codex2".into(),
            account: Some("work".into()),
            model: Some("gpt".into()),
            effort: None,
            role: None,
            status,
            waiting_on: None,
            task: format!("task {id}"),
            started: now - TimeDelta::minutes(minutes),
            finished: None,
            merge_started: None,
            estimate_minutes: Some(5.0),
            handoff: false,
            unread: false,
            stale: false,
            progress: None,
        }
    }

    fn details(chairs: usize, jobs: &[JobView], now: DateTime<Utc>) -> RoomDetails {
        RoomDetails::new(
            "/w/p/.roomia".into(),
            "p".into(),
            "/w/p".into(),
            true,
            None,
            Leader::None,
            chairs,
            jobs,
            now,
        )
    }

    #[test]
    fn keeps_unfinished_jobs_seated_first() {
        let now = Utc::now();
        let jobs = [
            job("queued", Status::Queued, None, 1, now),
            job("done", Status::Done, Some(1), 9, now),
            job("second", Status::Running, Some(2), 3, now),
            job("first", Status::Waiting, Some(1), 2, now),
            job("merge", Status::Merging, None, 4, now),
            job("failed", Status::Failed, None, 4, now),
        ];
        let room = details(3, &jobs, now);
        let ids: Vec<_> = room.jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(ids, ["first", "second", "merge", "queued"]);
        let first = &room.jobs[0];
        assert_eq!(first.agent, "work");
        assert_eq!(first.program, "codex");
        assert_eq!(first.state.label(), "waiting");
        assert_eq!(room.jobs[1].elapsed_seconds, 180);
    }

    #[test]
    fn fills_chair_slots_from_seated_jobs() {
        let now = Utc::now();
        let jobs = [
            job("a", Status::Running, Some(2), 1, now),
            job("b", Status::Running, Some(5), 1, now),
            job("q", Status::Queued, Some(1), 1, now),
        ];
        let room = details(3, &jobs, now);
        let slots: Vec<_> = room
            .chairs
            .iter()
            .map(|chair| (chair.number, chair.job.as_ref().map(|job| job.id.as_str())))
            .collect();
        // A queued job does not hold a chair; a job seated beyond the count still shows.
        assert_eq!(
            slots,
            [(1, None), (2, Some("a")), (3, None), (5, Some("b"))]
        );
        assert_eq!(room.chairs_busy, 2);
        assert_eq!(details(0, &[], now).chairs, []);
    }

    #[test]
    fn names_programs_and_formats_time_and_paths() {
        assert_eq!(program_of("claude3"), "claude");
        assert_eq!(program_of("codex-review"), "codex");
        assert_eq!(program_of("mystery"), "mystery");
        assert_eq!(clock(134), "02:14");
        assert_eq!(clock(3734), "1:02:14");
        assert_eq!(clock(-5), "00:00");
        let home = Path::new("/home/u");
        assert_eq!(
            short_path(Path::new("/home/u/lab/x"), Some(home)),
            "~/lab/x"
        );
        assert_eq!(short_path(home, Some(home)), "~");
        assert_eq!(short_path(Path::new("/srv/x"), Some(home)), "/srv/x");
        assert_eq!(short_path(Path::new("/srv/x"), None), "/srv/x");
    }
}
