//! The file access a call declares (`call --edit/--move/--read`, MCP `access`, issue #227).
//! The declaration is recorded on the job; the scheduler holds back conflicting queued jobs
//! only where one of the two writes the room checkout (#350).

use std::{collections::HashSet, path::Path};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{plan::Area, roles::Role};

/// Refuse a junior or senior call that declares no file access; intern calls are exempt.
/// `role` is the role the call gets after every default and downgrade. Calls check this before
/// any spend; the merge queue's resolver and fix rounds reuse their job and never come here.
pub fn require(role: Role, access: Option<&JobAccess>) -> Result<()> {
    ensure!(
        role == Role::Viewer || access.is_some_and(|access| !access.is_empty()),
        "a {role} call must declare its file access; no job was started. Pass access to \
         call_agent, such as {{\"edit\": [\"src/a.rs\"], \"read\": [\"docs/\"]}} (\"move\" for \
         renames), or --edit, --move or --read PATH to roomia call (backlog: the same flags on \
         roomia backlog add). A call that only reads declares read. A trailing / marks a folder \
         and . is the whole workspace."
    );
    Ok(())
}

/// The most paths one call's access declaration accepts.
pub const MAX_ENTRIES: usize = 200;

/// Declared edits of these never hold other jobs back: the merge resolves them instead.
pub const SHARED_FILES: &[&str] = &["Cargo.lock", "crates/NOTES.md", "docs/themes.md", "mod.rs"];

/// The file access a call declared, kept on the job record. `shared` is the hot-file class:
/// a declared edit of a [`SHARED_FILES`] entry lands here, not in `edit`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAccess {
    #[serde(default)]
    pub edit: Vec<String>,
    #[serde(default, rename = "move")]
    pub moved: Vec<String>,
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub shared: Vec<String>,
}

impl JobAccess {
    /// Nothing was declared in any class.
    pub fn is_empty(&self) -> bool {
        self.edit.is_empty()
            && self.moved.is_empty()
            && self.read.is_empty()
            && self.shared.is_empty()
    }

    /// The same paths, all as reads: what a read-only call inherits from a writing job.
    pub fn into_read_only(mut self) -> Self {
        self.read.append(&mut self.edit);
        self.read.append(&mut self.moved);
        self.read.append(&mut self.shared);
        self
    }

    /// Validate a call's declared file access against the workspace and normalize it. A path
    /// in both `moved` and `edit` counts as a move; a declared edit of a [`SHARED_FILES`]
    /// entry moves to `shared`. A trailing `/` marks a folder and is kept. Returns `None`
    /// when nothing was declared.
    pub fn declare(
        workspace: &Path,
        edit: Vec<String>,
        moved: Vec<String>,
        read: Vec<String>,
    ) -> Result<Option<Self>> {
        ensure!(
            edit.len() + moved.len() + read.len() <= MAX_ENTRIES,
            "access names at most {MAX_ENTRIES} paths"
        );
        if edit.is_empty() && moved.is_empty() && read.is_empty() {
            return Ok(None);
        }
        let parse = |raw: &str| -> Result<(String, bool)> {
            let area = Area::parse(workspace, raw)?;
            let folder = raw.trim_end().ends_with('/');
            Ok((area.shown(), folder))
        };
        let mut access = Self::default();
        let mut moved_keys = HashSet::new();
        for raw in &moved {
            let (path, folder) = parse(raw)?;
            if moved_keys.insert(path.clone()) {
                access.moved.push(shown(path, folder));
            }
        }
        let mut edit_keys = HashSet::new();
        for raw in &edit {
            let (path, folder) = parse(raw)?;
            if moved_keys.contains(&path) || !edit_keys.insert(path.clone()) {
                continue;
            }
            if !folder && is_shared(&path) {
                access.shared.push(path);
            } else {
                access.edit.push(shown(path, folder));
            }
        }
        let mut read_keys = HashSet::new();
        for raw in &read {
            let (path, folder) = parse(raw)?;
            if read_keys.insert(path.clone()) {
                access.read.push(shown(path, folder));
            }
        }
        Ok(Some(access))
    }

    /// Whether a queued job with this access must wait for `working`, a job that holds a
    /// chair. Returns the first conflicting path of this job. Edits and moves conflict with
    /// the other's edits and moves; a move also conflicts with the other's reads and the
    /// other's move holds back this job's reads. `shared` files never conflict.
    pub fn conflicts(&self, working: &JobAccess) -> Option<String> {
        first_overlap(self.written(), working.written())
            .or_else(|| first_overlap(self.moved.iter(), working.read.iter()))
            .or_else(|| first_overlap(self.read.iter(), working.moved.iter()))
    }

    /// Whether this job must queue behind `earlier`, a job ahead of it that did not start:
    /// edits and moves only, reads take no place in the line.
    pub fn conflicts_in_queue(&self, earlier: &JobAccess) -> Option<String> {
        first_overlap(self.written(), earlier.written())
    }

    fn written(&self) -> impl Iterator<Item = &String> {
        self.edit.iter().chain(&self.moved)
    }
}

/// A queued job held back only by the declared access of another job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWait {
    /// The job that holds or is ahead on the files.
    pub job: String,
    /// The conflicting paths.
    pub paths: Vec<String>,
}

fn first_overlap<'a>(
    mut left: impl Iterator<Item = &'a String>,
    right: impl Iterator<Item = &'a String>,
) -> Option<String> {
    let right: Vec<_> = right.collect();
    left.find(|path| right.iter().any(|other| overlaps(path, other)))
        .cloned()
}

/// A folder (trailing `/`) holds every path inside it and itself; `.` is the whole workspace.
fn overlaps(left: &str, right: &str) -> bool {
    let inside = |path: &str, folder: &str| {
        folder == "."
            || folder.strip_suffix('/').is_some_and(|dir| path == dir)
            || (folder.ends_with('/') && path.starts_with(folder))
    };
    left == right || inside(left, right) || inside(right, left)
}

/// The stored form of a parsed path: the trailing `/` of a declared folder is kept.
fn shown(path: String, folder: bool) -> String {
    if folder && path != "." {
        format!("{path}/")
    } else {
        path
    }
}

/// Whether a normalized path names a hot file: one of [`SHARED_FILES`] by path, or any
/// file named `mod.rs`.
pub(crate) fn is_shared(path: &str) -> bool {
    SHARED_FILES.iter().any(|shared| {
        if *shared == "mod.rs" {
            path.rsplit('/').next() == Some("mod.rs")
        } else {
            path == *shared
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declare(edit: &[&str], moved: &[&str], read: &[&str]) -> Result<Option<JobAccess>> {
        JobAccess::declare(
            Path::new("/w"),
            edit.iter().map(|s| s.to_string()).collect(),
            moved.iter().map(|s| s.to_string()).collect(),
            read.iter().map(|s| s.to_string()).collect(),
        )
    }

    fn access(edit: &[&str], moved: &[&str], read: &[&str], shared: &[&str]) -> JobAccess {
        fn own(paths: &[&str]) -> Vec<String> {
            paths.iter().map(|s| s.to_string()).collect()
        }
        JobAccess {
            edit: own(edit),
            moved: own(moved),
            read: own(read),
            shared: own(shared),
        }
    }

    #[test]
    fn edit_conflicts_with_edit_and_names_the_path() {
        let queued = access(&["a.rs", "b.rs"], &[], &[], &[]);
        let working = access(&["b.rs"], &[], &[], &[]);
        assert_eq!(queued.conflicts(&working).as_deref(), Some("b.rs"));
        assert_eq!(queued.conflicts_in_queue(&working).as_deref(), Some("b.rs"));
        assert!(
            queued
                .conflicts(&access(&["c.rs"], &[], &[], &[]))
                .is_none()
        );
    }

    #[test]
    fn read_is_never_held_by_an_edit() {
        let reader = access(&[], &[], &["a.rs"], &[]);
        let editor = access(&["a.rs"], &[], &[], &[]);
        assert!(reader.conflicts(&editor).is_none());
        assert!(editor.conflicts(&reader).is_none());
        assert!(reader.conflicts_in_queue(&editor).is_none());
        assert!(editor.conflicts_in_queue(&reader).is_none());
    }

    #[test]
    fn move_holds_readers_back() {
        let reader = access(&[], &[], &["a.rs"], &[]);
        let mover = access(&[], &["a.rs"], &[], &[]);
        assert_eq!(reader.conflicts(&mover).as_deref(), Some("a.rs"));
    }

    #[test]
    fn mover_waits_for_a_reader() {
        let reader = access(&[], &[], &["a.rs"], &[]);
        let mover = access(&[], &["a.rs"], &[], &[]);
        assert_eq!(mover.conflicts(&reader).as_deref(), Some("a.rs"));
        // Reads take no place in the queue line.
        assert!(mover.conflicts_in_queue(&reader).is_none());
    }

    #[test]
    fn move_conflicts_with_edit_and_move() {
        let mover = access(&[], &["a.rs"], &[], &[]);
        assert!(mover.conflicts(&access(&["a.rs"], &[], &[], &[])).is_some());
        assert!(mover.conflicts(&access(&[], &["a.rs"], &[], &[])).is_some());
        assert!(
            mover
                .conflicts_in_queue(&access(&["a.rs"], &[], &[], &[]))
                .is_some()
        );
    }

    #[test]
    fn folder_and_file_conflict_by_containment() {
        let folder = access(&["src/"], &[], &[], &[]);
        let inside = access(&["src/a.rs"], &[], &[], &[]);
        let sibling = access(&["srcs/a.rs"], &[], &[], &[]);
        assert_eq!(folder.conflicts(&inside).as_deref(), Some("src/"));
        assert_eq!(inside.conflicts(&folder).as_deref(), Some("src/a.rs"));
        assert!(folder.conflicts(&sibling).is_none());
        assert!(
            folder
                .conflicts(&access(&["src/"], &[], &[], &[]))
                .is_some()
        );
        let deeper = access(&["src/deep/"], &[], &[], &[]);
        assert!(folder.conflicts(&deeper).is_some());
        // The same path without the slash is still the folder itself.
        assert!(folder.conflicts(&access(&["src"], &[], &[], &[])).is_some());
    }

    #[test]
    fn shared_never_conflicts() {
        let left = access(&[], &[], &[], &["Cargo.lock"]);
        let all = ["Cargo.lock"];
        let right = access(&all, &all, &all, &all);
        assert!(left.conflicts(&right).is_none());
        assert!(right.conflicts(&left).is_none());
        assert!(left.conflicts_in_queue(&right).is_none());
    }

    #[test]
    fn empty_access_never_conflicts() {
        let busy = access(&["a.rs"], &["b.rs"], &["c.rs"], &[]);
        let none = JobAccess::default();
        assert!(none.conflicts(&busy).is_none());
        assert!(busy.conflicts(&none).is_none());
        assert!(none.conflicts_in_queue(&busy).is_none());
    }

    #[test]
    fn junior_and_senior_must_declare_and_intern_need_not() -> Result<()> {
        for role in [Role::Contributor, Role::Operator] {
            for missing in [None, Some(&JobAccess::default())] {
                let error = require(role, missing).unwrap_err().to_string();
                assert!(error.contains(role.name()), "{error}");
                assert!(error.contains("call_agent"), "{error}");
                assert!(error.contains("--read"), "{error}");
            }
            require(role, Some(&access(&[], &[], &["a.rs"], &[])))?;
            require(role, Some(&access(&[], &[], &[], &["Cargo.lock"])))?;
        }
        require(Role::Viewer, None)
    }

    #[test]
    fn read_only_inheritance_keeps_every_path_as_a_read() {
        let inherited = access(&["a"], &["b"], &["c"], &["Cargo.lock"]).into_read_only();
        assert_eq!(
            inherited,
            access(&[], &[], &["c", "a", "b", "Cargo.lock"], &[])
        );
    }

    #[test]
    fn undeclared_is_none() -> Result<()> {
        assert!(declare(&[], &[], &[])?.is_none());
        Ok(())
    }

    #[test]
    fn move_wins_over_edit() -> Result<()> {
        let access = declare(&["a.txt", "b.txt"], &["a.txt"], &[])
            .unwrap()
            .unwrap();
        assert_eq!(access.moved, ["a.txt"]);
        assert_eq!(access.edit, ["b.txt"]);
        Ok(())
    }

    #[test]
    fn hot_files_go_to_shared() -> Result<()> {
        let access = declare(
            &[
                "Cargo.lock",
                "crates/NOTES.md",
                "docs/themes.md",
                "src/mod.rs",
                "src/main.rs",
            ],
            &[],
            &[],
        )?
        .unwrap();
        assert_eq!(
            access.shared,
            [
                "Cargo.lock",
                "crates/NOTES.md",
                "docs/themes.md",
                "src/mod.rs"
            ]
        );
        assert_eq!(access.edit, ["src/main.rs"]);
        Ok(())
    }

    #[test]
    fn folder_keeps_trailing_slash() -> Result<()> {
        let access = declare(&["src/"], &["docs"], &["README.md"])
            .unwrap()
            .unwrap();
        assert_eq!(access.edit, ["src/"]);
        assert_eq!(access.moved, ["docs"]);
        assert_eq!(access.read, ["README.md"]);
        Ok(())
    }

    #[test]
    fn over_limit_is_refused() {
        let paths: Vec<String> = (0..=MAX_ENTRIES).map(|n| format!("f{n}.txt")).collect();
        assert!(JobAccess::declare(Path::new("/w"), paths, vec![], vec![]).is_err());
    }

    #[test]
    fn outside_the_workspace_is_refused() {
        assert!(declare(&["../x"], &[], &[]).is_err());
        assert!(declare(&["/elsewhere/x"], &[], &[]).is_err());
    }

    #[test]
    fn record_round_trips_with_and_without_access() -> Result<()> {
        let access = declare(&["src/main.rs"], &["old.txt"], &["README.md"])?.unwrap();
        let json = serde_json::to_value(&access)?;
        assert_eq!(
            json,
            serde_json::json!({
                "edit": ["src/main.rs"],
                "move": ["old.txt"],
                "read": ["README.md"],
                "shared": [],
            })
        );
        assert_eq!(serde_json::from_value::<JobAccess>(json)?, access);
        Ok(())
    }
}
