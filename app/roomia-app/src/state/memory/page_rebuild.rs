use super::*;

/// The header's "Rebuild day and agent pages" button: `Vault::rebuild` run off the UI thread,
/// and the one line it leaves behind. Pure, so a test drives it without a window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PageRebuild {
    #[default]
    Idle,
    Running,
    Done {
        days: usize,
        agents: usize,
        committed: bool,
    },
    Failed(String),
}

impl PageRebuild {
    /// Marks a click. `false` while a rebuild runs: the second click is ignored.
    pub fn start(&mut self) -> bool {
        if self.is_running() {
            return false;
        }
        *self = Self::Running;
        true
    }

    pub fn finish(&mut self, result: Result<roomia_core::vault::RebuildReport, String>) {
        *self = match result {
            Ok(report) => Self::Done {
                days: report.days,
                agents: report.agents,
                committed: report.committed,
            },
            Err(error) => Self::Failed(error),
        };
    }

    /// Forgets the last result (on a change of room); a running rebuild stays running.
    pub fn clear(&mut self) {
        if !self.is_running() {
            *self = Self::Idle;
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn label(&self) -> &'static str {
        if self.is_running() {
            words::rebuilding()
        } else {
            words::rebuild_pages()
        }
    }

    /// The result text and whether it is an error.
    pub fn message(&self) -> Option<(String, bool)> {
        match self {
            Self::Idle | Self::Running => None,
            Self::Done {
                committed: false, ..
            } => Some((words::nothing_changed().to_owned(), false)),
            Self::Done { days, agents, .. } => Some((words::rebuilt_pages(*days, *agents), false)),
            Self::Failed(error) => {
                Some((error.split_whitespace().collect::<Vec<_>>().join(" "), true))
            }
        }
    }
}

#[cfg(test)]
mod page_rebuild_tests {
    use super::PageRebuild;
    use roomia_core::vault::RebuildReport;

    fn report(days: usize, agents: usize, committed: bool) -> RebuildReport {
        RebuildReport {
            days,
            agents,
            committed,
        }
    }

    #[test]
    fn idle_shows_the_label_and_no_line() {
        let state = PageRebuild::default();
        assert_eq!(state, PageRebuild::Idle);
        assert!(!state.is_running());
        assert_eq!(state.label(), "Rebuild day and agent pages");
        assert_eq!(state.message(), None);
    }

    #[test]
    fn running_disables_and_relabels() {
        let mut state = PageRebuild::default();
        assert!(state.start());
        assert!(state.is_running());
        assert_eq!(state.label(), "Rebuilding...");
        assert_eq!(state.message(), None);
    }

    #[test]
    fn done_with_counts() {
        let mut state = PageRebuild::default();
        state.start();
        state.finish(Ok(report(3, 2, true)));
        assert!(!state.is_running());
        assert_eq!(state.label(), "Rebuild day and agent pages");
        assert_eq!(
            state.message(),
            Some(("Rebuilt 3 day pages and 2 agent pages".to_owned(), false))
        );
    }

    #[test]
    fn nothing_changed_when_not_committed() {
        let mut state = PageRebuild::default();
        state.start();
        state.finish(Ok(report(3, 2, false)));
        assert_eq!(state.message(), Some(("Nothing changed".to_owned(), false)));
    }

    #[test]
    fn error_is_one_line() {
        let mut state = PageRebuild::default();
        state.start();
        state.finish(Err("could not run git\n  in the vault".to_owned()));
        assert!(!state.is_running());
        assert_eq!(
            state.message(),
            Some(("could not run git in the vault".to_owned(), true))
        );
    }

    #[test]
    fn second_click_is_ignored_while_running() {
        let mut state = PageRebuild::default();
        assert!(state.start());
        assert!(!state.start());
        assert_eq!(state, PageRebuild::Running);
        state.finish(Ok(report(1, 1, true)));
        assert!(state.start(), "a click after the end starts again");
    }

    #[test]
    fn clear_keeps_a_running_rebuild() {
        let mut state = PageRebuild::Running;
        state.clear();
        assert!(state.is_running());
        state.finish(Ok(report(1, 1, true)));
        state.clear();
        assert_eq!(state, PageRebuild::Idle);
    }
}
