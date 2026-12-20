//! The file access a call declares (`call --edit/--move/--read`, MCP `access`, issue #227).
//! Slice 1 only records the declaration on the job; scheduling reads it in a later slice.

use std::{collections::HashSet, path::Path};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::plan::Area;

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
fn is_shared(path: &str) -> bool {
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
