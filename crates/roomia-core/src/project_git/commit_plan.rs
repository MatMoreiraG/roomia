//! Prepare a tree for review without moving HEAD or writing the person's index or files.
//! Only Git objects survive preparation. The executor can load the reviewed tree into a
//! fresh private index after acquiring the plan's write request again.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

use super::{
    DEFAULT_MAX_DIFF_BYTES, DiffText, FileStatus, MAX_METADATA_BYTES, WorkingChange,
    WorkingTreeChanges, git_cmd, head_oid, patch_text, path_from_bytes, run_git_bounded,
    trim_line_end, working_changes,
    write_guard::{WriteGuard, WriteRequest},
};
use crate::room::Room;

/// The tree, preview and freshness check belong to the same selection.
#[derive(Debug)]
pub struct CommitPlan {
    request: WriteRequest,
    tree_oid: String,
    paths: Vec<PathBuf>,
    diff: DiffText,
}

impl CommitPlan {
    /// Acquire this request with [`WriteGuard::acquire`] before executing the plan.
    pub fn request(&self) -> &WriteRequest {
        &self.request
    }

    /// Full Git tree ID, independent of preview truncation and subsequent file edits.
    pub fn tree_oid(&self) -> &str {
        &self.tree_oid
    }

    /// Only these index entries need reconciling after a successful commit.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// The complete selection against HEAD, bounded by [`DEFAULT_MAX_DIFF_BYTES`].
    pub fn diff(&self) -> &DiffText {
        &self.diff
    }
}

/// Pass the selected rows of [`working_changes`], keeping each on its original side.
/// Review the returned diff before execution. A staged row takes the index version even
/// if the file was edited again. Selecting both sides takes the working copy. Selecting
/// only the latter on a partially staged file would silently include the staged edit.
pub fn prepare(room: &Room, selected: &WorkingTreeChanges) -> Result<CommitPlan> {
    ensure!(selected.conflicts.is_empty(), "cannot commit conflicts");
    let mut staged = entries(&selected.staged, Source::Index)?;
    let unstaged = entries(&selected.unstaged, Source::Worktree)?;
    let mut paths: Vec<_> = staged.keys().chain(unstaged.keys()).cloned().collect();
    paths.sort();
    paths.dedup();
    ensure!(!paths.is_empty(), "select at least one change");

    let request = WriteRequest::capture(room, &paths)?;
    let guard = WriteGuard::acquire(room, &request)?;
    let root = guard.revalidate()?;
    let current = working_changes(root)?;
    ensure!(current.conflicts.is_empty(), "resolve conflicts first");
    for (rows, live) in [
        (&selected.staged, &current.staged),
        (&selected.unstaged, &current.unstaged),
    ] {
        let by_path: BTreeMap<_, _> = live.iter().map(|row| (row.path.as_os_str(), row)).collect();
        for row in rows {
            ensure!(
                by_path.get(row.path.as_os_str()) == Some(&row),
                "change no longer available: {}",
                row.path.display()
            );
        }
    }
    for row in &current.staged {
        for path in affected(row) {
            ensure!(
                !unstaged.contains_key(path) || staged.contains_key(path),
                "{} also has staged changes, select both sides or only the staged change",
                path.display()
            );
        }
    }
    staged.extend(unstaged);
    let (tree_oid, diff) = build_tree(root, &staged)?;
    guard.revalidate()?;
    drop(guard);
    Ok(CommitPlan {
        request,
        tree_oid,
        paths,
        diff,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Index,
    Worktree,
    Remove,
}

// A copy leaves the original alone. A rename consumes both names.
fn affected(row: &WorkingChange) -> impl Iterator<Item = &PathBuf> {
    std::iter::once(&row.path).chain(
        row.old_path
            .iter()
            .filter(|_| row.status == FileStatus::Renamed),
    )
}

fn entries(rows: &[WorkingChange], source: Source) -> Result<BTreeMap<PathBuf, Source>> {
    let mut result = BTreeMap::new();
    for row in rows {
        ensure!(
            !matches!(row.status, FileStatus::Unknown | FileStatus::Unmerged)
                && (row.status != FileStatus::Renamed || row.old_path.is_some()),
            "unsupported change at {}",
            row.path.display()
        );
        for path in affected(row) {
            let action = if row.status == FileStatus::Deleted || path != &row.path {
                Source::Remove
            } else {
                source
            };
            ensure!(
                result.insert(path.clone(), action).is_none(),
                "duplicate selection: {}",
                path.display()
            );
        }
    }
    Ok(result)
}

fn build_tree(root: &Path, entries: &BTreeMap<PathBuf, Source>) -> Result<(String, DiffText)> {
    let temp = tempfile::tempdir()?;
    let index = temp.path().join("index");
    let private_git = |args: &[&str]| {
        let mut cmd = git_cmd(root);
        cmd.env("GIT_INDEX_FILE", &index).args(args);
        cmd
    };
    let head = head_oid(root)?;
    let read = private_git(&["read-tree", head.as_deref().unwrap_or("--empty")]);
    run_git_bounded(read, MAX_METADATA_BYTES, false, false)?;

    // Remove before adding to allow file/directory transitions. update-index names
    // individual entries and never recursively stages a replacement directory.
    for source in [Source::Remove, Source::Index, Source::Worktree] {
        let paths: Vec<_> = entries
            .iter()
            .filter_map(|(path, &s)| (s == source).then_some(path))
            .collect();
        if paths.is_empty() {
            continue;
        }
        let mut update = private_git(&["update-index"]);
        match source {
            Source::Remove => {
                update.args(["--force-remove", "--"]).args(paths);
            }
            Source::Worktree => {
                update.args(["--add", "--"]).args(paths);
            }
            Source::Index => copy_staged(root, &paths, &mut update)?,
        }
        run_git_bounded(update, MAX_METADATA_BYTES, false, false)?;
    }

    let diff_args = [
        "diff",
        "--cached",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--ignore-submodules=dirty",
    ];
    let mut names = private_git(&diff_args);
    names.args(["--no-renames", "--name-only", "-z", "--"]);
    let out = run_git_bounded(names, MAX_METADATA_BYTES, false, false)?;
    let actual: BTreeSet<_> = out
        .stdout
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(path_from_bytes)
        .collect();
    ensure!(
        actual.iter().eq(entries.keys()),
        "prepared paths differ from the selection"
    );

    let tree = run_git_bounded(
        private_git(&["write-tree"]),
        MAX_METADATA_BYTES,
        false,
        false,
    )?;
    let tree_oid = std::str::from_utf8(trim_line_end(&tree.stdout))?.to_owned();
    let preview = run_git_bounded(private_git(&diff_args), DEFAULT_MAX_DIFF_BYTES, true, false)?;
    Ok((
        tree_oid,
        DiffText {
            text: patch_text(preview.stdout),
            truncated: preview.truncated,
        },
    ))
}

/// Copy staged modes and object IDs without routing file content through a text diff.
fn copy_staged(root: &Path, paths: &[&PathBuf], update: &mut Command) -> Result<()> {
    let mut cmd = git_cmd(root);
    cmd.args(["ls-files", "--stage", "-z", "--"]).args(paths);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    let mut pending: BTreeSet<_> = paths.iter().map(|p| p.as_os_str()).collect();
    update.arg("--add");
    for entry in out.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let tab = entry
            .iter()
            .position(|&b| b == b'\t')
            .context("missing index path")?;
        let path = path_from_bytes(&entry[tab + 1..]);
        ensure!(pending.remove(path.as_os_str()), "unexpected index path");
        let (mode, rest) = std::str::from_utf8(&entry[..tab])?
            .split_once(' ')
            .context("missing index mode")?;
        let oid = rest.strip_suffix(" 0").context("unmerged index entry")?;
        update.args(["--cacheinfo", mode, oid]).arg(path);
    }
    ensure!(pending.is_empty(), "missing staged entry");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::state::test_state::StateHome;

    fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let mut cmd = crate::test_git(root);
        cmd.args(["-c", "user.name=Ada", "-c", "user.email=ada@example.test"])
            .args(args);
        Ok(run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?.stdout)
    }

    fn fixture(test: impl FnOnce(&Room, &Path) -> Result<()>) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(temp.path())?;
        let _state = StateHome::set(base.join("state"));
        let root = base.join("project");
        fs::create_dir(&root)?;
        git(&root, &["init", "-q", "-b", "main"])?;
        let room = Room::init_with_workspace(base.join("room"), Some(&root))?;
        test(&room, &root)
    }

    fn seed(root: &Path, files: &[&str]) -> Result<()> {
        for path in files {
            fs::write(root.join(path), format!("base {path}\n"))?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "base"])?;
        Ok(())
    }

    fn blob(root: &Path, plan: &CommitPlan, path: &str) -> Result<Vec<u8>> {
        git(
            root,
            &["cat-file", "blob", &format!("{}:{path}", plan.tree_oid())],
        )
    }

    #[test]
    fn mixed_selection_uses_the_chosen_versions_and_leaves_real_state_intact() -> Result<()> {
        fixture(|room, root| {
            seed(root, &["both", "work", "other"])?;
            fs::write(root.join("both"), "chosen index\n")?;
            fs::write(root.join("other"), "unrelated index\n")?;
            git(root, &["add", "both", "other"])?;
            fs::write(root.join("both"), "later edit\n")?;
            fs::write(root.join("other"), "unrelated edit\n")?;
            fs::write(root.join("work"), "chosen edit\n")?;
            fs::write(root.join("extra"), "untracked\n")?;
            let mut selected = working_changes(root)?;
            selected.staged.retain(|row| row.path == Path::new("both"));
            selected
                .unstaged
                .retain(|row| row.path == Path::new("work"));
            let head = head_oid(root)?;
            let index = fs::read(root.join(".git/index"))?;
            let plan = prepare(room, &selected)?;
            assert_eq!(blob(root, &plan, "both")?, b"chosen index\n");
            assert_eq!(blob(root, &plan, "work")?, b"chosen edit\n");
            assert_eq!(blob(root, &plan, "other")?, b"base other\n");
            assert_eq!(
                plan.paths(),
                &[PathBuf::from("both"), PathBuf::from("work")]
            );
            assert!(plan.diff().text.contains("+chosen index"));
            assert!(plan.diff().text.contains("+chosen edit"));
            assert!(!plan.diff().text.contains("later edit"));
            assert_eq!(head_oid(root)?, head);
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(fs::read(root.join("both"))?, b"later edit\n");
            assert_eq!(fs::read(root.join("other"))?, b"unrelated edit\n");
            assert_eq!(fs::read(root.join("extra"))?, b"untracked\n");
            Ok(())
        })
    }

    #[test]
    fn partial_staging_requires_both_rows_to_include_worktree_edits() -> Result<()> {
        fixture(|room, root| {
            seed(root, &["file"])?;
            fs::write(root.join("file"), "first\n")?;
            git(root, &["add", "file"])?;
            fs::write(root.join("file"), "first\nsecond\n")?;
            let mut selected = working_changes(root)?;
            let staged = std::mem::take(&mut selected.staged);
            assert!(prepare(room, &selected).is_err());
            selected.staged = staged;
            let plan = prepare(room, &selected)?;
            assert_eq!(blob(root, &plan, "file")?, b"first\nsecond\n");
            assert_eq!(git(root, &["show", ":file"])?, b"first\n");
            fs::write(root.join("file"), "changed after review\n")?;
            assert!(WriteGuard::acquire(room, plan.request()).is_err());
            assert_eq!(blob(root, &plan, "file")?, b"first\nsecond\n");
            Ok(())
        })
    }

    #[test]
    fn cancelling_edits_cannot_produce_an_empty_tree_change_or_disturb_the_index() -> Result<()> {
        fixture(|room, root| {
            seed(root, &["file"])?;
            fs::write(root.join("file"), "staged only\n")?;
            git(root, &["add", "file"])?;
            fs::write(root.join("file"), "base file\n")?;
            let selected = working_changes(root)?;
            assert_eq!(selected.staged.len(), 1);
            assert_eq!(selected.unstaged.len(), 1);
            let index = fs::read(root.join(".git/index"))?;
            assert!(prepare(room, &selected).is_err());
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(fs::read(root.join("file"))?, b"base file\n");
            Ok(())
        })
    }

    #[test]
    fn rename_takes_both_names_and_deletion_does_not_stage_a_replacement() -> Result<()> {
        fixture(|room, root| {
            seed(root, &["old", "gone"])?;
            git(root, &["mv", "old", "new"])?;
            fs::write(root.join("old"), "replacement\n")?;
            fs::remove_file(root.join("gone"))?;
            let mut selected = working_changes(root)?;
            assert_eq!(selected.staged[0].status, FileStatus::Renamed);
            selected
                .unstaged
                .retain(|row| row.status == FileStatus::Deleted);
            let plan = prepare(room, &selected)?;
            assert_eq!(
                git(root, &["ls-tree", "--name-only", plan.tree_oid()])?,
                b"new\n"
            );
            assert_eq!(blob(root, &plan, "new")?, b"base old\n");
            assert_eq!(fs::read(root.join("old"))?, b"replacement\n");
            assert_eq!(git(root, &["show", ":gone"])?, b"base gone\n");
            Ok(())
        })
    }

    #[test]
    fn unborn_branch_accepts_literal_binary_paths_and_rejects_invalid_rows() -> Result<()> {
        fixture(|room, root| {
            assert!(prepare(room, &WorkingTreeChanges::default()).is_err());
            fs::write(root.join("-a[1]"), [0, 255, 1])?;
            fs::write(root.join("-a1"), "leave out")?;
            let mut selected = working_changes(root)?;
            selected
                .unstaged
                .retain(|row| row.path == Path::new("-a[1]"));
            let plan = prepare(room, &selected)?;
            assert_eq!(blob(root, &plan, "-a[1]")?, [0, 255, 1]);
            assert_eq!(
                git(root, &["ls-tree", "--name-only", plan.tree_oid()])?,
                b"-a[1]\n"
            );
            assert!(head_oid(root)?.is_none());
            assert!(!root.join(".git/index").exists());
            selected.unstaged.push(selected.unstaged[0].clone());
            assert!(prepare(room, &selected).is_err());
            selected.unstaged.pop();
            git(root, &["add", "--", "-a1"])?;
            assert!(WriteGuard::acquire(room, plan.request()).is_err());
            fs::remove_file(root.join("-a[1]"))?;
            assert!(prepare(room, &selected).is_err());
            selected.unstaged[0].path = "../outside".into();
            assert!(prepare(room, &selected).is_err());
            Ok(())
        })
    }
}
