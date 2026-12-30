//! Selection, checkbox state, totals and refresh generations for the Project tab's working-copy
//! list. Git reads belong to the caller.

use std::{collections::HashSet, path::PathBuf};

use roomia_core::project_git::{DiffScope, FileStatus, WorkingChange, WorkingTreeChanges};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeSection {
    Staged,
    Unstaged,
    Conflicted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    Staged,
    Unstaged,
    Renamed(DiffScope),
    Deleted(DiffScope),
    Conflicted,
    Untracked,
}

impl ChangeKind {
    pub fn section(self) -> ChangeSection {
        match self {
            Self::Staged | Self::Renamed(DiffScope::Staged) | Self::Deleted(DiffScope::Staged) => {
                ChangeSection::Staged
            }
            Self::Unstaged
            | Self::Renamed(DiffScope::Unstaged)
            | Self::Deleted(DiffScope::Unstaged)
            | Self::Untracked => ChangeSection::Unstaged,
            Self::Conflicted => ChangeSection::Conflicted,
        }
    }

    pub fn diff_scope(self) -> Option<DiffScope> {
        match self.section() {
            ChangeSection::Staged => Some(DiffScope::Staged),
            ChangeSection::Unstaged => Some(DiffScope::Unstaged),
            ChangeSection::Conflicted => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRow {
    pub kind: ChangeKind,
    pub change: WorkingChange,
}

/// The same identity follows a row through refresh, checkbox updates and diff reads.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChangeKey {
    kind: ChangeKind,
    path: PathBuf,
    old_path: Option<PathBuf>,
}

impl ChangeRow {
    fn scoped(scope: DiffScope, change: WorkingChange) -> Self {
        let kind = match change.status {
            FileStatus::Renamed => ChangeKind::Renamed(scope),
            FileStatus::Deleted => ChangeKind::Deleted(scope),
            FileStatus::Untracked => ChangeKind::Untracked,
            FileStatus::Unmerged => ChangeKind::Conflicted,
            _ if scope == DiffScope::Staged => ChangeKind::Staged,
            _ => ChangeKind::Unstaged,
        };
        Self { kind, change }
    }

    pub fn key(&self) -> ChangeKey {
        ChangeKey {
            kind: self.kind,
            path: self.change.path.clone(),
            old_path: self.change.old_path.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangeTotals {
    pub files: usize,
    pub added: u64,
    pub removed: u64,
}

/// One entry in the flattened Changes list: either a section header or an index into `rows()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeListItem {
    Header {
        section: ChangeSection,
        count: usize,
    },
    Row(usize),
}

#[derive(Clone, Debug, Default)]
pub struct ProjectChanges {
    rows: Vec<ChangeRow>,
    checked: Vec<bool>,
    selected: Option<usize>,
    generation: u64,
    loaded: bool,
}

impl ProjectChanges {
    pub fn rows(&self) -> &[ChangeRow] {
        &self.rows
    }

    pub fn loaded(&self) -> bool {
        self.loaded
    }

    pub fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.rows.clear();
        self.checked.clear();
        self.selected = None;
        self.loaded = false;
    }

    /// Starts a new off-thread read, invalidating any earlier in-flight read.
    pub fn begin_refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    /// Applies an off-thread read if its generation is still current. Stale results are dropped.
    pub fn apply_refresh(&mut self, generation: u64, changes: WorkingTreeChanges) -> bool {
        if generation != self.generation {
            return false;
        }
        self.refresh(changes);
        self.loaded = true;
        true
    }

    pub fn select(&mut self, index: usize) {
        self.selected = (index < self.rows.len()).then_some(index);
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    pub fn selected(&self) -> Option<&ChangeRow> {
        self.selected.map(|index| &self.rows[index])
    }

    pub fn clear_selection(&mut self) {
        self.selected = None;
    }

    pub fn select_prev(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = Some(match self.selected {
            Some(index) => index.saturating_sub(1),
            None => self.rows.len() - 1,
        });
    }

    pub fn select_next(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() - 1;
        self.selected = Some(match self.selected {
            Some(index) => (index + 1).min(last),
            None => 0,
        });
    }

    pub fn select_first(&mut self) {
        if !self.rows.is_empty() {
            self.selected = Some(0);
        }
    }

    pub fn select_last(&mut self) {
        if !self.rows.is_empty() {
            self.selected = Some(self.rows.len() - 1);
        }
    }

    pub fn select_page_up(&mut self, step: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = Some(match self.selected {
            Some(index) => index.saturating_sub(step),
            None => 0,
        });
    }

    pub fn select_page_down(&mut self, step: usize) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() - 1;
        self.selected = Some(match self.selected {
            Some(index) => index.saturating_add(step).min(last),
            None => 0,
        });
    }

    pub fn is_checked(&self, index: usize) -> bool {
        self.checked.get(index).copied().unwrap_or(false)
    }

    pub fn toggle_checked(&mut self, index: usize) {
        if let Some(slot) = self.checked.get_mut(index) {
            *slot = !*slot;
        }
    }

    pub fn checked_count(&self) -> usize {
        self.checked.iter().filter(|&&checked| checked).count()
    }

    /// Checkbox state for the whole list: `Some(true)` if all checked, `Some(false)` if none
    /// checked (or empty), `None` if partly checked.
    pub fn all_checked_state(&self) -> Option<bool> {
        if self.rows.is_empty() {
            return Some(false);
        }
        let count = self.checked_count();
        if count == 0 {
            Some(false)
        } else if count == self.rows.len() {
            Some(true)
        } else {
            None
        }
    }

    pub fn toggle_all_checked(&mut self) {
        let target = self.all_checked_state() != Some(true);
        self.checked.fill(target);
    }

    pub fn section_checked_state(&self, section: ChangeSection) -> Option<bool> {
        let mut total = 0usize;
        let mut ticked = 0usize;
        for (row, &is_checked) in self.rows.iter().zip(self.checked.iter()) {
            if row.kind.section() == section {
                total += 1;
                if is_checked {
                    ticked += 1;
                }
            }
        }
        if total == 0 || ticked == 0 {
            Some(false)
        } else if ticked == total {
            Some(true)
        } else {
            None
        }
    }

    pub fn toggle_section_checked(&mut self, section: ChangeSection) {
        let target = self.section_checked_state(section) != Some(true);
        for (row, slot) in self.rows.iter().zip(self.checked.iter_mut()) {
            if row.kind.section() == section {
                *slot = target;
            }
        }
    }

    /// Totals across all listed changes.
    pub fn totals(&self) -> ChangeTotals {
        let mut totals = ChangeTotals {
            files: self.rows.len(),
            added: 0,
            removed: 0,
        };
        for row in &self.rows {
            totals.added = totals.added.saturating_add(row.change.added.unwrap_or(0));
            totals.removed = totals
                .removed
                .saturating_add(row.change.removed.unwrap_or(0));
        }
        totals
    }

    /// Flattened section headers and row indices in display order.
    pub fn list_items(&self) -> Vec<ChangeListItem> {
        let mut items = Vec::with_capacity(self.rows.len() + 3);
        for section in [
            ChangeSection::Staged,
            ChangeSection::Unstaged,
            ChangeSection::Conflicted,
        ] {
            let count = self
                .rows
                .iter()
                .filter(|row| row.kind.section() == section)
                .count();
            if count == 0 {
                continue;
            }
            items.push(ChangeListItem::Header { section, count });
            for (ix, row) in self.rows.iter().enumerate() {
                if row.kind.section() == section {
                    items.push(ChangeListItem::Row(ix));
                }
            }
        }
        items
    }

    /// Keep the same selected row and checked checkboxes through reordering and line-count
    /// updates. Clear an entry's selection if it disappears, even when another scope still has
    /// that path.
    pub fn refresh(&mut self, changes: WorkingTreeChanges) {
        let previously_checked: HashSet<ChangeKey> = self
            .rows
            .iter()
            .zip(self.checked.iter().copied())
            .filter(|(_, is_checked)| *is_checked)
            .map(|(row, _)| row.key())
            .collect();

        let mut rows = Vec::with_capacity(
            changes.staged.len() + changes.unstaged.len() + changes.conflicts.len(),
        );
        for (scope, entries) in [
            (DiffScope::Staged, changes.staged),
            (DiffScope::Unstaged, changes.unstaged),
        ] {
            rows.extend(
                entries
                    .into_iter()
                    .map(|change| ChangeRow::scoped(scope, change)),
            );
        }
        rows.extend(changes.conflicts.into_iter().map(|change| ChangeRow {
            kind: ChangeKind::Conflicted,
            change,
        }));
        self.selected = self
            .selected()
            .map(ChangeRow::key)
            .and_then(|key| rows.iter().position(|row| row.key() == key));
        self.checked = rows
            .iter()
            .map(|row| previously_checked.contains(&row.key()))
            .collect();
        self.rows = rows;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, status: FileStatus) -> WorkingChange {
        WorkingChange {
            path: path.into(),
            old_path: None,
            status,
            added: None,
            removed: None,
        }
    }

    #[test]
    fn distinguishes_kinds_and_keeps_rename_source() {
        let mut rename = entry("new", FileStatus::Renamed);
        rename.old_path = Some("old".into());
        let mut state = ProjectChanges::default();
        state.refresh(WorkingTreeChanges {
            staged: vec![entry("both", FileStatus::Added), rename.clone()],
            unstaged: vec![
                entry("both", FileStatus::Modified),
                entry("gone", FileStatus::Deleted),
                entry("extra", FileStatus::Untracked),
            ],
            conflicts: vec![entry("merge", FileStatus::Unmerged)],
        });
        assert_eq!(
            state.rows().iter().map(|row| row.kind).collect::<Vec<_>>(),
            [
                ChangeKind::Staged,
                ChangeKind::Renamed(DiffScope::Staged),
                ChangeKind::Unstaged,
                ChangeKind::Deleted(DiffScope::Unstaged),
                ChangeKind::Untracked,
                ChangeKind::Conflicted,
            ]
        );
        state.select(1);
        assert_eq!(state.selected().unwrap().change, rename);
    }

    #[test]
    fn refresh_tracks_scope_and_path_and_replaces_stats() {
        let file = entry("both", FileStatus::Modified);
        let mut changes = WorkingTreeChanges {
            staged: vec![file.clone()],
            unstaged: vec![file],
            ..Default::default()
        };
        let mut state = ProjectChanges::default();
        state.refresh(changes.clone());
        state.select(1);
        changes.unstaged[0].added = Some(5);
        changes
            .unstaged
            .insert(0, entry("another", FileStatus::Modified));
        state.refresh(changes.clone());
        let selected = state.selected().unwrap();
        assert_eq!(selected.kind, ChangeKind::Unstaged);
        assert_eq!(selected.change.added, Some(5));
        changes.unstaged.pop();
        state.refresh(changes);
        assert!(state.selected().is_none());
    }

    #[test]
    fn refresh_keeps_staged_rename_apart_from_working_copy_and_clears_stale_source() {
        let mut rename = entry("new", FileStatus::Renamed);
        rename.old_path = Some("old".into());
        let mut changes = WorkingTreeChanges {
            staged: vec![rename],
            unstaged: vec![entry("new", FileStatus::Modified)],
            ..Default::default()
        };
        let mut state = ProjectChanges::default();
        state.refresh(changes.clone());
        state.select(0);
        state.toggle_checked(0);
        changes
            .staged
            .insert(0, entry("another", FileStatus::Added));
        state.refresh(changes.clone());
        assert_eq!(state.selected_index(), Some(1));
        assert!(state.is_checked(1));
        assert!(!state.is_checked(2));

        changes.staged[1].old_path = Some("different".into());
        state.refresh(changes);
        assert!(state.selected().is_none());
        assert_eq!(state.checked_count(), 0);
        state.select(2);
        state.refresh(WorkingTreeChanges::default());
        assert!(state.selected().is_none());
        assert!(state.list_items().is_empty());
    }

    #[test]
    fn checkboxes_survive_refresh_and_totals_sum_lines() {
        let mut a = entry("a.rs", FileStatus::Modified);
        a.added = Some(10);
        a.removed = Some(3);
        let mut b = entry("b.rs", FileStatus::Added);
        b.added = Some(4);
        let c = entry("c.rs", FileStatus::Untracked);

        let mut state = ProjectChanges::default();
        state.refresh(WorkingTreeChanges {
            staged: vec![b.clone()],
            unstaged: vec![a.clone(), c.clone()],
            conflicts: Vec::new(),
        });
        assert_eq!(
            state.totals(),
            ChangeTotals {
                files: 3,
                added: 14,
                removed: 3,
            }
        );
        state.toggle_checked(1); // unstaged a.rs
        assert_eq!(state.checked_count(), 1);
        assert_eq!(state.all_checked_state(), None);

        // Reorder and update line counts; a.rs stays checked.
        a.added = Some(12);
        state.refresh(WorkingTreeChanges {
            staged: vec![b],
            unstaged: vec![c, a],
            conflicts: Vec::new(),
        });
        assert!(!state.is_checked(0));
        assert!(!state.is_checked(1));
        assert!(state.is_checked(2));
        assert_eq!(state.totals().added, 16);
    }

    #[test]
    fn stale_refresh_results_are_dropped() {
        let mut state = ProjectChanges::default();
        let gen1 = state.begin_refresh();
        let gen2 = state.begin_refresh();
        assert!(!state.apply_refresh(
            gen1,
            WorkingTreeChanges {
                unstaged: vec![entry("stale.rs", FileStatus::Modified)],
                ..Default::default()
            }
        ));
        assert!(state.rows().is_empty());
        assert!(!state.loaded());
        assert!(state.apply_refresh(
            gen2,
            WorkingTreeChanges {
                unstaged: vec![entry("fresh.rs", FileStatus::Modified)],
                ..Default::default()
            }
        ));
        assert_eq!(state.rows().len(), 1);
        assert!(state.loaded());
    }
}
