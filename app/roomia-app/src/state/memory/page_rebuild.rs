use roomia_core::vault::RebuildSelection;

use super::*;

/// The "Update summaries" action: its dialog with the pages to write, `Vault::rebuild_selected`
/// run off the UI thread, and the one line it leaves behind. Pure, so a test drives it without a
/// window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PageRebuild {
    #[default]
    Idle,
    /// The dialog is open and the pages are being counted.
    Planning,
    /// The dialog shows the day and agent pages the vault holds (`days`, `agents`) and the
    /// `selection` Run writes; [`Self::counts`] gives the counts of the selected ones.
    Planned {
        days: usize,
        agents: usize,
        selection: RebuildSelection,
    },
    Running,
    Done {
        days: usize,
        agents: usize,
        committed: bool,
    },
    Failed(String),
}

impl PageRebuild {
    /// Opens the dialog. `false` while it is open or a rebuild runs.
    pub fn open(&mut self) -> bool {
        if self.dialog_open() || self.is_running() {
            return false;
        }
        *self = Self::Planning;
        true
    }

    /// The counts for the open dialog. Ignored when it was closed meanwhile.
    pub fn planned(&mut self, result: Result<(usize, usize), String>) {
        if !matches!(self, Self::Planning) {
            return;
        }
        *self = match result {
            Ok((days, agents)) => Self::Planned {
                days,
                agents,
                selection: RebuildSelection::default(),
            },
            Err(error) => Self::Failed(error),
        };
    }

    /// Picks the pages Run writes, as `--category` does in the CLI. Pure: the counts follow.
    /// Ignored unless planned.
    pub fn select(&mut self, picked: RebuildSelection) {
        if let Self::Planned { selection, .. } = self {
            *selection = picked;
        }
    }

    /// The day and agent pages the selection takes: the counts Run writes. The others count 0.
    pub fn counts(&self) -> Option<(usize, usize)> {
        match self {
            Self::Planned {
                days,
                agents,
                selection,
            } => Some((
                if selection.days { *days } else { 0 },
                if selection.agents { *agents } else { 0 },
            )),
            _ => None,
        }
    }

    /// The selection Run sends: `None` unless the dialog is planned and takes a page.
    pub fn run_selection(&self) -> Option<RebuildSelection> {
        match self {
            Self::Planned { selection, .. } if selection.days || selection.agents => {
                Some(*selection)
            }
            _ => None,
        }
    }

    pub fn close(&mut self) {
        if self.dialog_open() {
            *self = Self::Idle;
        }
    }

    pub fn dialog_open(&self) -> bool {
        matches!(self, Self::Planning | Self::Planned { .. })
    }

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
            Self::Idle | Self::Planning | Self::Planned { .. } | Self::Running => None,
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
    use roomia_core::vault::{RebuildReport, RebuildSelection};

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
        assert_eq!(state.label(), "Update summaries");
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
        assert_eq!(state.label(), "Update summaries");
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
    fn the_dialog_counts_first_and_cancel_runs_nothing() {
        let mut state = PageRebuild::default();
        assert!(state.open());
        assert!(!state.open());
        state.planned(Ok((3, 2)));
        assert_eq!(
            state,
            PageRebuild::Planned {
                days: 3,
                agents: 2,
                selection: RebuildSelection::default(),
            }
        );
        assert_eq!(state.message(), None);
        state.close();
        assert_eq!(state, PageRebuild::Idle);
        state.planned(Ok((3, 2)));
        assert_eq!(state, PageRebuild::Idle, "a late count is dropped");
    }

    #[test]
    fn the_chosen_pages_set_the_counts_and_what_run_writes() {
        let days_only = RebuildSelection {
            days: true,
            agents: false,
        };
        let agents_only = RebuildSelection {
            days: false,
            agents: true,
        };
        let none = RebuildSelection {
            days: false,
            agents: false,
        };
        let mut state = PageRebuild::default();
        assert!(state.open());
        state.planned(Ok((3, 2)));
        assert_eq!(state.counts(), Some((3, 2)));
        assert_eq!(state.run_selection(), Some(RebuildSelection::default()));

        state.select(agents_only);
        assert_eq!(state.counts(), Some((0, 2)));
        assert_eq!(state.run_selection(), Some(agents_only));

        state.select(days_only);
        assert_eq!(state.counts(), Some((3, 0)));

        state.select(none);
        assert_eq!(state.counts(), Some((0, 0)));
        assert_eq!(state.run_selection(), None, "no page chosen, Run is off");

        state.select(RebuildSelection::default());
        assert_eq!(state.counts(), Some((3, 2)));

        let mut idle = PageRebuild::default();
        idle.select(agents_only);
        assert_eq!(
            idle,
            PageRebuild::Idle,
            "only a planned dialog takes a choice"
        );
        assert_eq!(idle.counts(), None);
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
