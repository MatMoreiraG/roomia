//! The X on a busy chair tile. On a job that still runs, waits or is queued it asks first and
//! then cancels; on a finished job it frees the chair at once. The commands themselves run
//! through `job_read::run`, the same path as the Jobs panel's Cancel.

use super::{job_read::JobCommand, jobs::cancellable, room::JobState};

/// What the X does for a job in `state`, or `None` when it has nothing to offer (a merge or a
/// leader handoff in progress).
pub fn action(state: JobState) -> Option<JobCommand> {
    match state {
        JobState::Finished(_) => Some(JobCommand::Dismiss),
        state if cancellable(state.status()) => Some(JobCommand::Cancel),
        _ => None,
    }
}

/// The one chair tile asking "Cancel this job?", by job id.
#[derive(Debug, Default, PartialEq)]
pub struct ChairPrompt {
    asking: Option<String>,
}

impl ChairPrompt {
    /// The X was pressed on job `id`. Returns the command to run now: a dismiss runs at once, a
    /// cancel first opens the question on the tile.
    pub fn press(&mut self, id: &str, state: JobState) -> Option<JobCommand> {
        match action(state)? {
            JobCommand::Cancel => {
                self.asking = Some(id.to_owned());
                None
            }
            JobCommand::Dismiss => {
                self.asking = None;
                Some(JobCommand::Dismiss)
            }
        }
    }

    /// "Cancel job" on the question. Returns the cancel to run, unless the question is not open
    /// for `id` or the job has meanwhile finished.
    pub fn confirm(&mut self, id: &str, state: JobState) -> Option<JobCommand> {
        if !self.asks(id) {
            return None;
        }
        self.asking = None;
        (action(state) == Some(JobCommand::Cancel)).then_some(JobCommand::Cancel)
    }

    /// "Keep" on the question.
    pub fn keep(&mut self) {
        self.asking = None;
    }

    pub fn asks(&self, id: &str) -> bool {
        self.asking.as_deref() == Some(id)
    }
}

#[cfg(test)]
mod tests {
    use roomia_core::jobs::Status;

    use super::*;

    #[test]
    fn a_running_job_asks_first_and_a_finished_one_goes_at_once() {
        let mut prompt = ChairPrompt::default();
        assert_eq!(prompt.press("run", JobState::Working), None);
        assert!(prompt.asks("run"));
        assert_eq!(
            prompt.confirm("run", JobState::Working),
            Some(JobCommand::Cancel)
        );
        assert!(!prompt.asks("run"));

        assert_eq!(
            prompt.press("done", JobState::Finished(Status::Done)),
            Some(JobCommand::Dismiss)
        );
        assert!(!prompt.asks("done"));
    }

    #[test]
    fn waiting_and_queued_jobs_also_ask_before_cancelling() {
        for state in [JobState::Waiting, JobState::Queued] {
            let mut prompt = ChairPrompt::default();
            assert_eq!(prompt.press("a", state), None, "{state:?}");
            assert_eq!(prompt.confirm("a", state), Some(JobCommand::Cancel));
        }
    }

    #[test]
    fn keep_closes_the_question_without_a_command() {
        let mut prompt = ChairPrompt::default();
        prompt.press("run", JobState::Working);
        prompt.keep();
        assert!(!prompt.asks("run"));
        assert_eq!(prompt.confirm("run", JobState::Working), None);
    }

    #[test]
    fn cancel_is_never_offered_for_a_finished_job() {
        for status in [
            Status::Done,
            Status::Failed,
            Status::Timeout,
            Status::LimitHit,
            Status::Blocked,
        ] {
            let state = JobState::Finished(status);
            assert_eq!(action(state), Some(JobCommand::Dismiss), "{status:?}");
            let mut prompt = ChairPrompt::default();
            prompt.press("a", JobState::Working);
            // The job finished while the question was open: no cancel goes out.
            assert_eq!(prompt.confirm("a", state), None, "{status:?}");
        }
    }

    #[test]
    fn merging_and_handoff_have_no_x() {
        for state in [JobState::Merging, JobState::Handoff] {
            assert_eq!(action(state), None);
            let mut prompt = ChairPrompt::default();
            assert_eq!(prompt.press("a", state), None);
            assert!(!prompt.asks("a"));
        }
    }

    #[test]
    fn the_question_belongs_to_one_job() {
        let mut prompt = ChairPrompt::default();
        prompt.press("a", JobState::Working);
        assert_eq!(prompt.confirm("b", JobState::Working), None);
        assert!(prompt.asks("a"));
    }
}
