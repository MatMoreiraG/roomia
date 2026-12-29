//! Shared dropdown state and the Leader tab's merge rows. At most one dropdown is open at a time.

use chrono::{DateTime, Utc};

use super::{
    jobs::Facet,
    merge::{Diff, MergeDiffs, MergeSummary, QueueState},
};
use crate::theme::{Color, Theme};
use roomia_core::models::display_name;

/// A dropdown in the main window or a setting's choices (by its key).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopCard {
    MergeQueue,
    SwitchLeader,
    Rooms,
    VaultActions,
    /// The model list of a Start button (by its place), and its effort list.
    LeadModel(usize),
    LeadEffort(usize),
    /// A filter's list on the Jobs tab.
    JobsFilter(Facet),
    Setting(SettingCard),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingCard {
    Fixed(&'static str),
    Row(usize),
}

/// Which list is open; `T` names the lists of one view.
#[derive(Debug)]
pub struct Dropdown<T = TopCard> {
    open: Option<T>,
}

impl<T> Default for Dropdown<T> {
    fn default() -> Self {
        Self { open: None }
    }
}

impl<T: Copy + PartialEq> Dropdown<T> {
    pub fn open(&self) -> Option<T> {
        self.open
    }

    /// A click on a card: opens its list (closing the other), or closes it when it is open. A
    /// card with nothing to list does not open.
    pub fn toggle(&mut self, card: T, has_items: bool) {
        self.open = if self.open == Some(card) || !has_items {
            None
        } else {
            Some(card)
        };
    }

    /// Returns whether a list was open.
    pub fn close(&mut self) -> bool {
        self.open.take().is_some()
    }
}

/// One line of a dropdown.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuRow {
    pub color: Color,
    /// The job id, before the title.
    pub lead: String,
    pub title: String,
    pub who: String,
    /// The agent and its program, for the mark before `who`; empty without a job record.
    pub agent: String,
    pub program: String,
    pub label: &'static str,
    /// When the entry joined the queue, for its elapsed time; `None` once it left.
    pub since: Option<DateTime<Utc>>,
    /// A second line: why the entry waits or is parked, or what is being done with it.
    pub note: Option<String>,
    /// A line about the job's changes (`3 files · +120 -8`) and one line per file after it.
    pub changes: Option<String>,
    pub files: Vec<String>,
    /// The path of each line of `files`, which a click opens in the editor.
    pub paths: Vec<String>,
    /// The entry the queue works on now: its dot pulses.
    pub pulse: bool,
}

/// The Merge queue dropdown: this room's entries, the one under test first, each with its agent
/// and model, and its changed files once they are read (`diffs`).
pub fn merge_rows(queue: &MergeSummary, diffs: &MergeDiffs, theme: &Theme) -> Vec<MenuRow> {
    queue
        .entries
        .iter()
        .map(|entry| {
            let diff = entry.diff(diffs);
            MenuRow {
                color: entry.state.color(theme),
                lead: entry.id.clone(),
                title: entry.title.clone(),
                who: match (&entry.agent, &entry.model) {
                    (agent, Some(model)) if !agent.is_empty() => {
                        format!("{agent} · {}", display_name(model))
                    }
                    (agent, _) => agent.clone(),
                },
                agent: entry.agent.clone(),
                program: entry.program.clone(),
                label: entry.state.label(),
                since: entry
                    .since
                    .filter(|_| !matches!(entry.state, QueueState::LandedOutside(..))),
                note: Some(entry.why(queue.branch())),
                changes: match (diff, &entry.head) {
                    (Some(diff), _) => Some(diff.summary()),
                    (None, Some(_)) => None,
                    (None, None) => Some("no sealed head yet".into()),
                },
                files: diff.map(Diff::file_lines).unwrap_or_default(),
                paths: diff.map(Diff::paths).unwrap_or_default(),
                pulse: entry.state.is_head(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use roomia_core::{
        jobs::Status,
        view::{ChangedFile, OutsideLanding, OutsideMerge, QueuedState},
    };
    use serde_json::json;

    use super::*;
    use crate::state::merge::tests::{job, queue};

    #[test]
    fn one_list_at_a_time_and_none_without_items() {
        let mut dropdown = Dropdown::default();
        dropdown.toggle(TopCard::MergeQueue, false);
        assert_eq!(dropdown.open(), None);
        dropdown.toggle(TopCard::MergeQueue, true);
        assert_eq!(dropdown.open(), Some(TopCard::MergeQueue));
        dropdown.toggle(TopCard::SwitchLeader, true);
        assert_eq!(dropdown.open(), Some(TopCard::SwitchLeader));
        dropdown.toggle(TopCard::SwitchLeader, true);
        assert_eq!(dropdown.open(), None);
        assert!(!dropdown.close());
        dropdown.toggle(TopCard::SwitchLeader, true);
        // A click on a card with nothing to list still closes the open one.
        dropdown.toggle(TopCard::MergeQueue, false);
        assert_eq!(dropdown.open(), None);
        dropdown.toggle(TopCard::MergeQueue, true);
        assert!(dropdown.close());
        assert_eq!(dropdown.open(), None);
        // A setting's list is one more dropdown: it closes a card's and the other way round.
        dropdown.toggle(TopCard::MergeQueue, true);
        let startup = TopCard::Setting(SettingCard::Fixed("startup.tab"));
        let sidebar = TopCard::Setting(SettingCard::Fixed("layout.sidebar_side"));
        dropdown.toggle(startup, true);
        assert_eq!(dropdown.open(), Some(startup));
        dropdown.toggle(sidebar, true);
        assert_eq!(dropdown.open(), Some(sidebar));
        // The sidebar's Rooms menu and the vault actions are two more: each closes the open
        // one, a second click closes it, and it can be dismissed.
        for (open, menu) in [
            (sidebar, TopCard::Rooms),
            (TopCard::Rooms, TopCard::VaultActions),
        ] {
            let mut dropdown = Dropdown::default();
            dropdown.toggle(open, true);
            dropdown.toggle(menu, true);
            assert_eq!(dropdown.open(), Some(menu));
            dropdown.toggle(menu, true);
            assert_eq!(dropdown.open(), None);
            dropdown.toggle(menu, true);
            assert!(dropdown.close());
            assert_eq!(dropdown.open(), None);
        }
    }

    #[test]
    fn the_summary_counts_only_unacknowledged_landings() {
        let landed = |id: &str| OutsideMerge {
            id: id.into(),
            head: Some(format!("head-{id}")),
            outside: OutsideLanding {
                commit: "123456789".into(),
                commit_known: true,
                by: "Ada".into(),
                ..OutsideLanding::default()
            },
            recorded: true,
        };
        let mut queue = queue(&[], &[]);
        queue.landed_outside.push(landed("a"));
        queue.acknowledged_outside.push(landed("b"));
        let summary = MergeSummary::build(&Ok(queue), Path::new("/r"), &[]);
        assert_eq!(summary.line(), "1 landed outside");
        assert_eq!(summary.entries.len(), 1);
        assert_eq!(summary.entries[0].id, "a");
    }

    #[test]
    fn a_landing_replaces_the_parked_row_and_displays_saved_changes() {
        let mut queue = queue(&[], &[("p", json!("dirty checkout"))]);
        queue.landed_outside.push(OutsideMerge {
            id: "p".into(),
            head: Some("head-p".into()),
            outside: OutsideLanding {
                commit: "123456789".into(),
                commit_known: true,
                by: "Ada".into(),
                gate_skipped: true,
                files: vec![ChangedFile {
                    path: "src/lib.rs".into(),
                    added: Some(6),
                    removed: Some(2),
                }],
                ..OutsideLanding::default()
            },
            recorded: true,
        });
        let summary = MergeSummary::build(&Ok(queue), Path::new("/r"), &[job("p", Status::Done)]);
        assert_eq!(summary.line(), "1 landed outside");
        let mut diffs = MergeDiffs::default();
        assert!(diffs.start(&summary).is_empty());
        let rows = merge_rows(&summary, &diffs, &Theme::default());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "landed outside");
        assert_eq!(
            rows[0].note.as_deref(),
            Some("landed outside the queue in 12345678 by Ada · gate skipped")
        );
        assert_eq!(rows[0].changes.as_deref(), Some("1 file · +6 -2"));
        assert_eq!(rows[0].files, ["+6 -2  src/lib.rs"]);
    }

    #[test]
    fn merge_rows_carry_model_changes_and_the_parked_reason() {
        let theme = Theme::default();
        let jobs = [job("a", Status::Merging), job("p", Status::Blocked)];
        let summary = MergeSummary::build(
            &Ok(queue(
                &[("a", "/r", QueuedState::Testing)],
                &[("p", json!("dirty checkout"))],
            )),
            Path::new("/r"),
            &jobs,
        );
        let mut diffs = MergeDiffs::default();
        diffs.start(&summary);
        diffs.finish(
            "head-a",
            Ok(vec![ChangedFile {
                path: "src/a.rs".into(),
                added: Some(4),
                removed: Some(1),
            }]),
        );
        let rows = merge_rows(&summary, &diffs, &theme);
        assert_eq!(rows[0].label, "testing");
        assert_eq!(rows[0].who, "work · GPT 9");
        assert!(rows[0].pulse);
        assert_eq!(
            rows[0].note.as_deref(),
            Some("running the room's checks before merging into main")
        );
        assert_eq!(rows[0].changes.as_deref(), Some("1 file · +4 -1"));
        assert_eq!(rows[0].files, ["+4 -1  src/a.rs"]);
        assert_eq!(rows[0].paths, ["src/a.rs"]);
        assert_eq!(rows[1].note.as_deref(), Some("dirty checkout"));
        assert_eq!(rows[1].color, theme.colors.warn);
        assert!(!rows[1].pulse);
        assert_eq!(rows[1].changes.as_deref(), Some("reading the changes..."));
        assert!(rows[1].files.is_empty());
    }

    #[test]
    fn merging_rows_carry_their_phase_text() {
        let mut testing = job("a", Status::Merging);
        testing.phase = Some("testing crates/x".into());
        let mut waiting = job("b", Status::Merging);
        waiting.phase = Some("queued behind a".into());
        let mut parked = job("p", Status::Blocked);
        parked.phase = Some("stale".into());
        let summary = MergeSummary::build(
            &Ok(queue(
                &[
                    ("a", "/r", QueuedState::Testing),
                    ("b", "/r", QueuedState::Queued),
                ],
                &[("p", json!("dirty checkout"))],
            )),
            Path::new("/r"),
            &[testing, waiting, parked],
        );
        assert_eq!(summary.entries[2].phase, None);
        let rows = merge_rows(&summary, &MergeDiffs::default(), &Theme::default());
        let notes: Vec<_> = rows.iter().map(|row| row.note.as_deref()).collect();
        assert_eq!(
            notes,
            [
                Some("testing crates/x"),
                Some("queued behind a"),
                Some("dirty checkout")
            ]
        );
    }
}
