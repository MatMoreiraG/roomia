//! Goal plans with no GPUI types: a saved plan joined with its jobs, as the Plan card's one line
//! and dropdown checklist and as the Jobs tab's group headers.

use roomia_core::{jobs::Status, plan::Plan, view::JobView};

use super::jobs::{result_label, title};
use crate::theme::{Color, Theme};

/// Where one task of a plan stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Done,
    /// Its job is running, waiting for a lock, handed off or in the merge queue.
    Running,
    /// Not dispatched yet, or its job waits for a chair.
    Queued,
    /// Its job failed, timed out, hit a limit or was blocked (a merge that did not land).
    Failed,
}

impl TaskState {
    pub fn of(status: Status) -> Self {
        match status {
            Status::Done => Self::Done,
            Status::Running | Status::Waiting | Status::Handoff | Status::Merging => Self::Running,
            Status::Queued => Self::Queued,
            Status::Failed | Status::LimitHit | Status::Timeout | Status::Blocked => Self::Failed,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Running => "running",
            Self::Queued => "queued",
            Self::Failed => "failed",
        }
    }

    pub fn color(self, theme: &Theme) -> Color {
        let c = &theme.colors;
        match self {
            Self::Done => c.good,
            Self::Running => c.accent_2,
            Self::Queued => c.muted,
            Self::Failed => c.bad,
        }
    }
}

/// What a plan needs to know of one job.
#[derive(Clone, Debug, PartialEq)]
pub struct JobFacts {
    pub status: Status,
    /// Account or instance name, as the user named it.
    pub agent: String,
    pub model: Option<String>,
    pub error: Option<String>,
}

impl JobFacts {
    pub fn of(job: &JobView) -> Self {
        Self {
            status: job.status,
            agent: job.account.clone().unwrap_or_else(|| job.agent.clone()),
            model: job.model.clone(),
            error: job.error.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlanTask {
    pub n: usize,
    /// The task's paths, comma separated.
    pub paths: String,
    pub state: TaskState,
    /// The job's agent, else the one the plan proposed; `None` means auto routing.
    pub agent: Option<String>,
    pub model: Option<String>,
    pub job: Option<String>,
    /// Why it failed, or why the last dispatch did not start it.
    pub note: Option<String>,
}

impl PlanTask {
    /// `agent · model`, the agent alone, or `auto`.
    pub fn who(&self) -> String {
        match (&self.agent, &self.model) {
            (Some(agent), Some(model)) => format!("{agent} · {model}"),
            (Some(agent), None) => agent.clone(),
            (None, _) => "auto".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlanSummary {
    pub id: String,
    /// The first line of the goal.
    pub title: String,
    pub tasks: Vec<PlanTask>,
}

impl PlanSummary {
    /// The plan with each task's state taken from its job, found by `job`.
    pub fn build(plan: &Plan, job: impl Fn(&str) -> Option<JobFacts>) -> Self {
        let tasks = plan
            .tasks
            .iter()
            .map(|task| {
                let proposed = task
                    .dispatched_agent
                    .clone()
                    .or_else(|| task.agent.clone());
                let (state, agent, model, note) = match task.job.as_deref().map(&job) {
                    None => (
                        TaskState::Queued,
                        proposed,
                        task.model.clone(),
                        task.error.as_deref().map(first_line),
                    ),
                    Some(None) => (
                        TaskState::Failed,
                        proposed,
                        task.model.clone(),
                        Some("job record not found".into()),
                    ),
                    Some(Some(facts)) => {
                        let state = TaskState::of(facts.status);
                        let note = (state == TaskState::Failed).then(|| match &facts.error {
                            Some(error) => first_line(error),
                            None => result_label(facts.status).to_owned(),
                        });
                        let model = facts.model.or_else(|| task.model.clone());
                        (state, Some(facts.agent), model, note)
                    }
                };
                PlanTask {
                    n: task.n,
                    paths: task.paths.join(", "),
                    state,
                    agent,
                    model,
                    job: task.job.clone(),
                    note,
                }
            })
            .collect();
        Self {
            id: plan.id.clone(),
            title: title(&plan.goal),
            tasks,
        }
    }

    fn count(&self, state: TaskState) -> usize {
        self.tasks.iter().filter(|task| task.state == state).count()
    }

    pub fn done(&self) -> usize {
        self.count(TaskState::Done)
    }

    pub fn failed(&self) -> usize {
        self.count(TaskState::Failed)
    }

    /// Done tasks of all: `3/5`.
    pub fn progress(&self) -> String {
        format!("{}/{}", self.done(), self.tasks.len())
    }

    /// This job is one of the plan's tasks.
    pub fn has_job(&self, id: &str) -> bool {
        self.tasks.iter().any(|task| task.job.as_deref() == Some(id))
    }
}

/// The Plan card's closed line: `Add logging · 3/5`, or `No plan`.
pub fn plan_line(plan: Option<&PlanSummary>) -> String {
    match plan {
        Some(plan) => format!("{} · {}", plan.title, plan.progress()),
        None => "No plan".into(),
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
pub(crate) mod tests {
    use chrono::Utc;
    use roomia_core::plan::{Estimate, Task};

    use super::*;

    pub(crate) fn task(n: usize, job: Option<&str>) -> Task {
        Task {
            n,
            paths: vec![format!("src/{n}.rs"), "docs".into()],
            stage: 1,
            after: Vec::new(),
            agent: Some("codex".into()),
            model: Some("m1".into()),
            reason: String::new(),
            estimate: Estimate::default(),
            prompt: String::new(),
            job: job.map(str::to_owned),
            dispatched_agent: None,
            error: None,
        }
    }

    pub(crate) fn plan(id: &str, tasks: Vec<Task>) -> Plan {
        Plan {
            id: id.into(),
            created: Utc::now(),
            goal: "\n  Add   logging \nto every reader".into(),
            tier: None,
            kind: None,
            warnings: Vec::new(),
            tasks,
        }
    }

    pub(crate) fn facts(status: Status) -> JobFacts {
        JobFacts {
            status,
            agent: "work".into(),
            model: None,
            error: None,
        }
    }

    #[test]
    fn task_states_follow_their_jobs() {
        let mut refused = task(4, None);
        refused.error = Some("quota at cap\nmore".into());
        let mut plan = plan(
            "p1",
            vec![
                task(1, Some("j-done")),
                task(2, Some("j-run")),
                task(3, Some("j-fail")),
                refused,
                task(5, Some("j-gone")),
            ],
        );
        plan.tasks[1].dispatched_agent = Some("claude2".into());
        let summary = PlanSummary::build(&plan, |id| match id {
            "j-done" => Some(facts(Status::Done)),
            "j-run" => Some(facts(Status::Merging)),
            "j-fail" => Some(JobFacts {
                error: Some("tests failed\nlong log".into()),
                ..facts(Status::Blocked)
            }),
            _ => None,
        });
        let states: Vec<_> = summary.tasks.iter().map(|task| task.state).collect();
        assert_eq!(
            states,
            [
                TaskState::Done,
                TaskState::Running,
                TaskState::Failed,
                TaskState::Queued,
                TaskState::Failed
            ]
        );
        assert_eq!(summary.title, "Add logging");
        assert_eq!(summary.tasks[0].paths, "src/1.rs, docs");
        // The job's agent wins; its model falls back to the plan's.
        assert_eq!(summary.tasks[0].who(), "work · m1");
        assert_eq!(summary.tasks[2].note.as_deref(), Some("tests failed"));
        assert_eq!(summary.tasks[3].note.as_deref(), Some("quota at cap"));
        assert_eq!(summary.tasks[3].who(), "codex · m1");
        assert_eq!(
            summary.tasks[4].note.as_deref(),
            Some("job record not found")
        );
        assert_eq!((summary.done(), summary.failed()), (1, 2));
        assert!(summary.has_job("j-run") && !summary.has_job("other"));

        let mut auto = task(1, None);
        auto.agent = None;
        let auto = PlanSummary::build(&self::plan("p2", vec![auto]), |_| None);
        assert_eq!(auto.tasks[0].who(), "auto");
        let timeout = |_: &str| Some(facts(Status::Timeout));
        let failed = PlanSummary::build(&self::plan("p3", vec![task(1, Some("j"))]), timeout);
        assert_eq!(failed.tasks[0].note.as_deref(), Some("timeout"));
    }

    #[test]
    fn the_closed_line_names_the_plan_and_its_progress() {
        let tasks = vec![task(1, Some("a")), task(2, Some("b")), task(3, None)];
        let job = |id: &str| (id == "a").then(|| facts(Status::Done));
        let summary = PlanSummary::build(&plan("p1", tasks), job);
        assert_eq!(summary.progress(), "1/3");
        assert_eq!(plan_line(Some(&summary)), "Add logging · 1/3");
        assert_eq!(plan_line(None), "No plan");
        assert_eq!(TaskState::Failed.label(), "failed");
        let theme = Theme::default();
        assert_eq!(TaskState::Failed.color(&theme), theme.colors.bad);
        assert_eq!(TaskState::Done.color(&theme), theme.colors.good);
    }
}
