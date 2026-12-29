//! Selection in the Project tab's working-copy list. Git reads belong to the caller.

use roomia_core::project_git::{DiffScope, FileStatus, WorkingChange, WorkingTreeChanges};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Staged,
    Unstaged,
    Renamed(DiffScope),
    Deleted(DiffScope),
    Conflicted,
    Untracked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRow {
    pub kind: ChangeKind,
    pub change: WorkingChange,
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
}

#[derive(Clone, Debug, Default)]
pub struct ProjectChanges {
    rows: Vec<ChangeRow>,
    selected: Option<usize>,
}

impl ProjectChanges {
    pub fn rows(&self) -> &[ChangeRow] {
        &self.rows
    }

    pub fn select(&mut self, index: usize) {
        self.selected = (index < self.rows.len()).then_some(index);
    }

    pub fn selected(&self) -> Option<&ChangeRow> {
        self.selected.map(|index| &self.rows[index])
    }

    /// Keep the same change through reordering and line-count updates. Clear the
    /// selection if it disappears, even when another scope still has that path.
    pub fn refresh(&mut self, changes: WorkingTreeChanges) {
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
        self.selected = self.selected().and_then(|old| {
            rows.iter().position(|row| {
                row.kind == old.kind
                    && row.change.path == old.change.path
                    && row.change.old_path == old.change.old_path
            })
        });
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
}
