//! The Leader tab's dropdowns: which one is open, and the rows each one lists. At most one is
//! open at a time.

use super::{
    merge::{MergeSummary, QueueState},
    plans::{PlanSummary, TaskState},
};
use crate::theme::{Color, Theme};

/// A dropdown: one of the Leader tab's cards, or a setting's choices in the Settings view (by
/// its key).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopCard {
    Plan,
    MergeQueue,
    SwitchLeader,
    Setting(SettingCard),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingCard {
    Fixed(&'static str),
    Row(usize),
}

#[derive(Debug, Default)]
pub struct Dropdown {
    open: Option<TopCard>,
}

impl Dropdown {
    pub fn open(&self) -> Option<TopCard> {
        self.open
    }

    /// A click on a card: opens its list (closing the other), or closes it when it is open. A
    /// card with nothing to list does not open.
    pub fn toggle(&mut self, card: TopCard, has_items: bool) {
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
    /// The task number or the job id, before the title.
    pub lead: String,
    pub title: String,
    pub who: String,
    pub label: &'static str,
    /// A second line: why a task failed or a merge is parked.
    pub note: Option<String>,
    /// A failed task: the row is tinted and its note uses the bad colour.
    pub alert: bool,
}

/// The Plan dropdown: one row per task, in plan order.
pub fn plan_rows(plan: &PlanSummary, theme: &Theme) -> Vec<MenuRow> {
    plan.tasks
        .iter()
        .map(|task| MenuRow {
            color: task.state.color(theme),
            lead: format!("#{}", task.n),
            title: task.paths.clone(),
            who: task.who(),
            label: task.state.label(),
            note: task.note.clone(),
            alert: task.state == TaskState::Failed,
        })
        .collect()
}

/// The Merge queue dropdown: this room's entries, the one being merged first.
pub fn merge_rows(queue: &MergeSummary, theme: &Theme) -> Vec<MenuRow> {
    queue
        .entries
        .iter()
        .map(|entry| MenuRow {
            color: entry.state.color(theme),
            lead: entry.id.clone(),
            title: entry.title.clone(),
            who: entry.agent.clone(),
            label: entry.state.label(),
            note: match &entry.state {
                QueueState::Parked(reason) => Some(reason.clone()),
                _ => None,
            },
            alert: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use roomia_core::jobs::Status;

    use super::*;
    use crate::state::{merge::MergeEntry, plans::tests as plan_tests};

    #[test]
    fn one_list_at_a_time_and_none_without_items() {
        let mut dropdown = Dropdown::default();
        dropdown.toggle(TopCard::Plan, false);
        assert_eq!(dropdown.open(), None);
        dropdown.toggle(TopCard::Plan, true);
        assert_eq!(dropdown.open(), Some(TopCard::Plan));
        dropdown.toggle(TopCard::MergeQueue, true);
        assert_eq!(dropdown.open(), Some(TopCard::MergeQueue));
        dropdown.toggle(TopCard::SwitchLeader, true);
        assert_eq!(dropdown.open(), Some(TopCard::SwitchLeader));
        dropdown.toggle(TopCard::SwitchLeader, true);
        assert_eq!(dropdown.open(), None);
        assert!(!dropdown.close());
        dropdown.toggle(TopCard::Plan, true);
        // A click on a card with nothing to list still closes the open one.
        dropdown.toggle(TopCard::MergeQueue, false);
        assert_eq!(dropdown.open(), None);
        dropdown.toggle(TopCard::Plan, true);
        assert!(dropdown.close());
        assert_eq!(dropdown.open(), None);
        // A setting's list is one more dropdown: it closes a card's and the other way round.
        dropdown.toggle(TopCard::Plan, true);
        let startup = TopCard::Setting(SettingCard::Fixed("startup.tab"));
        let sidebar = TopCard::Setting(SettingCard::Fixed("layout.sidebar_side"));
        dropdown.toggle(startup, true);
        assert_eq!(dropdown.open(), Some(startup));
        dropdown.toggle(sidebar, true);
        assert_eq!(dropdown.open(), Some(sidebar));
    }

    #[test]
    fn plan_rows_mark_failed_tasks() {
        let theme = Theme::default();
        let tasks = vec![
            plan_tests::task(1, Some("ok")),
            plan_tests::task(2, Some("bad")),
            plan_tests::task(3, None),
        ];
        let plan = PlanSummary::build(&plan_tests::plan("p", tasks), |id| {
            Some(plan_tests::facts(if id == "ok" {
                Status::Done
            } else {
                Status::Failed
            }))
        });
        let rows = plan_rows(&plan, &theme);
        let shown: Vec<_> = rows
            .iter()
            .map(|row| (row.lead.as_str(), row.label, row.alert))
            .collect();
        assert_eq!(
            shown,
            [
                ("#1", "done", false),
                ("#2", "failed", true),
                ("#3", "queued", false)
            ]
        );
        assert_eq!(rows[1].color, theme.colors.bad);
        assert_eq!(rows[1].note.as_deref(), Some("failed"));
        assert_eq!(rows[0].who, "work · m1");
        assert_eq!(rows[2].who, "codex · m1");
        assert_eq!(rows[0].title, "src/1.rs, docs");
    }

    #[test]
    fn merge_rows_carry_the_parked_reason() {
        let theme = Theme::default();
        let queue = MergeSummary {
            entries: vec![
                MergeEntry {
                    id: "a".into(),
                    title: "Fix it".into(),
                    agent: "work".into(),
                    state: QueueState::Testing,
                },
                MergeEntry {
                    id: "b".into(),
                    title: "Park it".into(),
                    agent: String::new(),
                    state: QueueState::Parked("dirty checkout".into()),
                },
            ],
            ..MergeSummary::default()
        };
        let rows = merge_rows(&queue, &theme);
        assert_eq!(rows[0].label, "merging");
        assert_eq!(rows[0].note, None);
        assert_eq!(rows[1].note.as_deref(), Some("dirty checkout"));
        assert_eq!(rows[1].color, theme.colors.warn);
        assert!(rows.iter().all(|row| !row.alert));
    }
}
