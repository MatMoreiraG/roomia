//! Guarded revert of one commit for the Project view.
//!
//! `git revert` stops halfway on a conflict and leaves markers to clean up or reset. [`revert`]
//! instead merges in the object database first. Only a clean result becomes a commit, which the
//! branch then fast-forwards to, so Git itself refuses to overwrite local work. A refused revert
//! leaves at most unreferenced objects behind, which Git prunes in time.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::{
    MAX_METADATA_BYTES, commit_summary_in, git_cmd, head_oid, path_from_bytes, resolve_commit,
    run_git_bounded, run_git_raw, trim_line_end,
    write_guard::{WriteGuard, WriteRequest},
};
use crate::room::Room;

/// What [`revert`] did. Only `Reverted` changed the branch, the index, or the worktree.
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RevertOutcome {
    /// `HEAD` moved to the new commit `oid`.
    Reverted { oid: String },
    /// Later commits changed the same content of these paths.
    Conflicts { paths: Vec<PathBuf> },
    /// These staged, unstaged, or untracked changes are where the revert has to write.
    LocalChanges { paths: Vec<PathBuf> },
}

/// Commits the reverse of `commit` on top of the reviewed `HEAD`.
///
/// Capture `request` with no selected paths before the review. `commit` is a full object ID, so
/// that it cannot name another commit by now. `mainline` is the number of the parent to go back
/// to, counted from 1; a merge commit is refused without it.
///
/// Local changes to files the revert does not touch are kept, staged ones too. Repository hooks
/// do not run, and `commit.gpgSign` is honored.
pub fn revert(
    room: &Room,
    request: &WriteRequest,
    commit: &str,
    mainline: Option<usize>,
) -> Result<RevertOutcome> {
    let guard = WriteGuard::acquire(room, request)?;
    let root = guard.revalidate()?;
    ensure_no_operation(root)?;
    let head = head_oid(root)?.context("HEAD has no commit yet")?;
    ensure!(
        resolve_commit(root, commit)? == commit,
        "name the commit to revert by its full object ID, not {commit:?}"
    );
    let parent = chosen_parent(root, commit, mainline)?;

    let tree = match reverted_tree(root, &head, commit, parent.as_deref())? {
        Ok(tree) => tree,
        Err(paths) => return Ok(RevertOutcome::Conflicts { paths }),
    };
    let touched = touched_paths(root, &head, &tree)?;
    ensure!(
        !touched.is_empty(),
        "nothing to revert: HEAD no longer contains the changes of {commit}"
    );
    let paths = local_changes_in(root, &touched)?;
    if !paths.is_empty() {
        return Ok(RevertOutcome::LocalChanges { paths });
    }

    let mut create = git_cmd(root);
    create.args(["commit-tree", &tree, "-p", &head]);
    if signs_commits(root)? {
        create.arg("-S");
    }
    let subject = commit_summary_in(root, commit)?.subject;
    let body = match &parent {
        Some(parent) if mainline.is_some() => {
            format!("This reverts commit {commit}, reversing\nchanges made to {parent}.")
        }
        _ => format!("This reverts commit {commit}."),
    };
    create.args(["-m", &format!("Revert \"{subject}\""), "-m", &body]);
    let oid = text(create).context("could not create the revert commit")?;

    // Signing can wait for a passphrase, so check again directly before the write.
    let mut publish = git_cmd(guard.revalidate()?);
    publish.env("GIT_REFLOG_ACTION", "revert").args([
        "merge",
        "--ff-only",
        // These override what the repository's configuration may ask for.
        "--no-squash",
        "--no-autostash",
        "--no-verify-signatures",
        "--no-overwrite-ignore",
        "--quiet",
        "--no-stat",
        &oid,
    ]);
    run(publish).context("could not apply the revert")?;
    Ok(RevertOutcome::Reverted { oid })
}

fn run(cmd: Command) -> Result<Vec<u8>> {
    Ok(run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?.stdout)
}

fn text(cmd: Command) -> Result<String> {
    Ok(std::str::from_utf8(trim_line_end(&run(cmd)?))?.to_owned())
}

fn paths(output: &[u8]) -> impl Iterator<Item = PathBuf> + '_ {
    output
        .split(|&b| b == 0)
        .filter(|path| !path.is_empty())
        .map(path_from_bytes)
}

fn ensure_no_operation(root: &Path) -> Result<()> {
    let mut cmd = git_cmd(root);
    cmd.args(["rev-parse", "--absolute-git-dir"]);
    let git_dir = path_from_bytes(trim_line_end(&run(cmd)?));
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        ensure!(
            !git_dir.join(marker).try_exists()?,
            "unfinished Git operation: {marker}"
        );
    }
    Ok(())
}

/// The parent whose content the revert restores, or `None` for a root commit.
fn chosen_parent(root: &Path, commit: &str, mainline: Option<usize>) -> Result<Option<String>> {
    // `git log` hides the parents at the edge of a shallow clone. Taking such a commit for a root
    // commit would revert the whole project; with its real parent, Git reports a missing object.
    let mut cmd = git_cmd(root);
    cmd.args(["cat-file", "commit", commit]);
    let raw = run(cmd)?;
    let mut parents = raw
        .split(|&b| b == b'\n')
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix(b"parent "))
        .map(|oid| String::from_utf8_lossy(oid).into_owned())
        .collect::<Vec<_>>();
    let count = parents.len();
    let number = match mainline {
        Some(number) => number,
        None if count > 1 => {
            bail!("{commit} is a merge of {count} parents; name the parent to go back to")
        }
        None if count == 0 => return Ok(None),
        None => 1,
    };
    ensure!(
        (1..=count).contains(&number),
        "{commit} has no parent number {number}"
    );
    Ok(Some(parents.swap_remove(number - 1)))
}

/// The tree of `head` without the change from `parent` to `commit`, or the conflicting paths.
/// Writes objects only.
fn reverted_tree(
    root: &Path,
    head: &str,
    commit: &str,
    parent: Option<&str>,
) -> Result<Result<String, Vec<PathBuf>>> {
    let parent_tree = match parent {
        Some(parent) => format!("{parent}^{{tree}}"),
        None => {
            // Standard input is empty, which makes the empty tree.
            let mut cmd = git_cmd(root);
            cmd.args(["hash-object", "-t", "tree", "-w", "--stdin"]);
            text(cmd)?
        }
    };
    // Commits of the three trees with `commit` as the only merge base, as in
    // `workspace::parents::replayed_tree`: `merge-tree --merge-base` needs a newer Git.
    let snapshot = |tree: &str, base: Option<&str>| {
        let mut cmd = git_cmd(root);
        cmd.args(["commit-tree", tree, "-m", "Revert a commit"]);
        if let Some(base) = base {
            cmd.args(["-p", base]);
        }
        text(cmd)
    };
    let base = snapshot(&format!("{commit}^{{tree}}"), None)?;
    let ours = snapshot(&format!("{head}^{{tree}}"), Some(&base))?;
    let theirs = snapshot(&parent_tree, Some(&base))?;

    let mut cmd = git_cmd(root);
    cmd.args([
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        &ours,
        &theirs,
    ]);
    let (status, stdout, stderr, _) = run_git_raw(cmd, MAX_METADATA_BYTES, false)?;
    let end = stdout.iter().position(|&b| b == 0).unwrap_or(stdout.len());
    match status.code() {
        Some(0) => {
            let tree = std::str::from_utf8(&stdout[..end])?.trim().to_owned();
            ensure!(!tree.is_empty(), "git merge-tree returned no tree");
            Ok(Ok(tree))
        }
        Some(1) => {
            let conflicts: BTreeSet<_> = paths(&stdout[end..]).collect();
            Ok(Err(conflicts.into_iter().collect()))
        }
        _ => bail!(
            "git merge-tree failed ({status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        ),
    }
}

fn touched_paths(root: &Path, head: &str, tree: &str) -> Result<BTreeSet<PathBuf>> {
    let mut cmd = git_cmd(root);
    cmd.args([
        "diff-tree",
        "-r",
        "--name-only",
        "--no-renames",
        "-z",
        &format!("{head}^{{tree}}"),
        tree,
    ]);
    Ok(paths(&run(cmd)?).collect())
}

/// The local changes at, above, or below a touched path. This names them for the person; the
/// fast-forward checks again, and also refuses to overwrite an ignored file.
fn local_changes_in(root: &Path, touched: &BTreeSet<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut cmd = git_cmd(root);
    cmd.args([
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
    ]);
    let out = run(cmd)?;
    Ok(out
        .split(|&b| b == 0)
        // Two status letters and a space precede the path.
        .filter_map(|entry| entry.get(3..))
        .map(path_from_bytes)
        .filter(|path| {
            path.ancestors().any(|above| touched.contains(above))
                // Paths sort by component, so those below `path` directly follow it.
                || touched
                    .range(path.clone()..)
                    .next()
                    .is_some_and(|next| next.starts_with(path))
        })
        .collect())
}

/// Whether the user's configuration signs commits. [`git_cmd`] turns signing off on the command
/// line, so that scope is left out.
fn signs_commits(root: &Path) -> Result<bool> {
    let mut cmd = git_cmd(root);
    cmd.args([
        "config",
        "--show-scope",
        "--bool",
        "--get-all",
        "commit.gpgSign",
    ]);
    Ok(text(cmd)?
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .rfind(|(scope, _)| *scope != "command")
        .is_some_and(|(_, value)| value == "true"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        project_git::write_guard::{StalePart, WriteRefused},
        state::test_state::StateHome,
    };

    struct Fixture {
        _temp: tempfile::TempDir,
        project: PathBuf,
        room: Room,
        _state: StateHome,
    }

    /// Everything a refused revert must leave alone.
    #[derive(Debug, PartialEq)]
    struct Snapshot {
        head: Option<String>,
        index: String,
        status: String,
        file: Option<String>,
    }

    impl Fixture {
        /// `file` has ten lines, and `other` is a second tracked file.
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let base = roomia_platform::fs::canonicalize(temp.path())?;
            let state = StateHome::set(base.join("state"));
            let project = base.join("project");
            fs::create_dir(&project)?;
            let room = {
                let mut init = git_cmd(&project);
                init.args(["init", "-q", "-b", "main"]);
                run(init)?;
                Room::init_with_workspace(base.join("room"), Some(&project))?
            };
            let fixture = Self {
                _temp: temp,
                project,
                room,
                _state: state,
            };
            fixture.git(&["config", "user.name", "Ada"])?;
            fixture.git(&["config", "user.email", "ada@example.test"])?;
            fixture.write(".gitignore", "/ignored\n")?;
            fixture.write("other", "other\n")?;
            fixture.write("file", &lines("1", "10"))?;
            fixture.commit("base")?;
            Ok(fixture)
        }

        fn git(&self, args: &[&str]) -> Result<String> {
            let mut cmd = git_cmd(&self.project);
            cmd.args(args);
            text(cmd)
        }

        fn write(&self, file: &str, content: &str) -> Result<()> {
            Ok(fs::write(self.project.join(file), content)?)
        }

        fn read(&self, file: &str) -> Result<String> {
            Ok(fs::read_to_string(self.project.join(file))?)
        }

        fn commit(&self, message: &str) -> Result<String> {
            self.git(&["add", "-A"])?;
            self.git(&["commit", "-q", "-m", message])?;
            self.git(&["rev-parse", "HEAD"])
        }

        fn revert(&self, commit: &str, mainline: Option<usize>) -> Result<RevertOutcome> {
            let request = WriteRequest::capture(&self.room, &[])?;
            revert(&self.room, &request, commit, mainline)
        }

        fn snapshot(&self) -> Result<Snapshot> {
            Ok(Snapshot {
                head: head_oid(&self.project)?,
                index: self.git(&["ls-files", "--stage"])?,
                status: self.git(&["status", "--porcelain=v1", "--ignored"])?,
                file: self.read("file").ok(),
            })
        }
    }

    /// Ten lines, of which the first and the last are given.
    fn lines(first: &str, last: &str) -> String {
        format!("{first}\n2\n3\n4\n5\n6\n7\n8\n9\n{last}\n")
    }

    #[test]
    fn reverts_an_older_commit_and_keeps_unrelated_work() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.write("file", &lines("one", "10"))?;
        let chosen = fixture.commit("change the first line")?;
        fixture.write("file", &lines("one", "ten"))?;
        let head = fixture.commit("change the last line")?;
        fixture.write("other", "staged\n")?;
        fixture.git(&["add", "other"])?;
        fixture.write("other", "unstaged\n")?;
        fixture.write("untracked", "mine\n")?;

        let RevertOutcome::Reverted { oid } = fixture.revert(&chosen, None)? else {
            panic!("not reverted");
        };
        assert_eq!(fixture.git(&["rev-parse", "HEAD"])?, oid);
        assert_eq!(fixture.git(&["rev-parse", "HEAD^"])?, head);
        assert_eq!(fixture.git(&["symbolic-ref", "HEAD"])?, "refs/heads/main");
        assert_eq!(
            fixture.git(&["log", "-1", "--format=%B"])?.trim_end(),
            format!("Revert \"change the first line\"\n\nThis reverts commit {chosen}.")
        );
        assert_eq!(fixture.read("file")?, lines("1", "ten"));
        assert_eq!(
            fixture.git(&["diff", "--name-only", "HEAD^", "HEAD"])?,
            "file"
        );
        assert_eq!(fixture.git(&["show", ":other"])?, "staged");
        assert_eq!(fixture.read("other")?, "unstaged\n");
        assert_eq!(fixture.read("untracked")?, "mine\n");

        // The change is gone already, so there is nothing left to commit.
        let before = fixture.snapshot()?;
        assert!(fixture.revert(&chosen, None).is_err());
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    #[test]
    fn conflicts_are_reported_and_leave_the_repository_alone() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.write("file", &lines("one", "10"))?;
        let chosen = fixture.commit("first")?;
        fixture.write("file", &lines("uno", "10"))?;
        fixture.commit("second")?;
        fixture.write("other", "unstaged\n")?;
        let before = fixture.snapshot()?;

        assert_eq!(
            fixture.revert(&chosen, None)?,
            RevertOutcome::Conflicts {
                paths: vec!["file".into()]
            }
        );
        assert_eq!(fixture.snapshot()?, before);
        assert_eq!(fixture.read("other")?, "unstaged\n");
        ensure_no_operation(&fixture.project)
    }

    #[test]
    fn local_changes_in_the_way_are_never_overwritten() -> Result<()> {
        let blocked = |path: &str| RevertOutcome::LocalChanges {
            paths: vec![path.into()],
        };
        for staged in [false, true] {
            let fixture = Fixture::new()?;
            fixture.write("file", &lines("one", "10"))?;
            let chosen = fixture.commit("change")?;
            fixture.write("file", &lines("one", "mine"))?;
            if staged {
                fixture.git(&["add", "file"])?;
            }
            // Configuration must not turn the refusal into a stash.
            fixture.git(&["config", "merge.autoStash", "true"])?;
            let before = fixture.snapshot()?;
            assert_eq!(fixture.revert(&chosen, None)?, blocked("file"));
            assert_eq!(fixture.snapshot()?, before);
        }

        // The revert brings back a file or a folder where an untracked file is now.
        for (deleted, mine) in [("gone", "gone"), ("dir/gone", "dir")] {
            let fixture = Fixture::new()?;
            fs::create_dir(fixture.project.join("dir"))?;
            fixture.write(deleted, "old\n")?;
            fixture.commit("add")?;
            fixture.git(&["rm", "-q", deleted])?;
            let chosen = fixture.commit("delete")?;
            if fixture.project.join(mine).is_dir() {
                fs::remove_dir(fixture.project.join(mine))?;
            }
            fixture.write(mine, "mine\n")?;
            let before = fixture.snapshot()?;
            assert_eq!(fixture.revert(&chosen, None)?, blocked(mine));
            assert_eq!(fixture.snapshot()?, before);
            assert_eq!(fixture.read(mine)?, "mine\n");
        }

        // Git's own check covers ignored files.
        let fixture = Fixture::new()?;
        fixture.write("ignored", "old\n")?;
        fixture.git(&["add", "-f", "ignored"])?;
        fixture.commit("add")?;
        fixture.git(&["rm", "-q", "ignored"])?;
        let chosen = fixture.commit("delete")?;
        fixture.write("ignored", "mine\n")?;
        let before = fixture.snapshot()?;
        assert!(fixture.revert(&chosen, None).is_err());
        assert_eq!(fixture.snapshot()?, before);
        assert_eq!(fixture.read("ignored")?, "mine\n");
        Ok(())
    }

    #[test]
    fn a_merge_commit_needs_a_named_parent() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.git(&["switch", "-q", "-c", "side"])?;
        fixture.write("side", "side\n")?;
        fixture.commit("side")?;
        fixture.git(&["switch", "-q", "main"])?;
        fixture.write("main", "main\n")?;
        let first = fixture.commit("main")?;
        fixture.git(&["merge", "-q", "--no-ff", "-m", "merge side", "side"])?;
        let merge = fixture.git(&["rev-parse", "HEAD"])?;

        let before = fixture.snapshot()?;
        let error = fixture.revert(&merge, None).unwrap_err();
        assert!(error.to_string().contains("merge of 2 parents"));
        for bad in [0, 3] {
            assert!(fixture.revert(&merge, Some(bad)).is_err());
        }
        assert_eq!(fixture.snapshot()?, before);

        assert!(matches!(
            fixture.revert(&merge, Some(1))?,
            RevertOutcome::Reverted { .. }
        ));
        assert!(!fixture.project.join("side").exists());
        assert_eq!(fixture.read("main")?, "main\n");
        assert!(
            fixture
                .git(&["log", "-1", "--format=%B"])?
                .contains(&format!("{merge}, reversing\nchanges made to {first}."))
        );
        Ok(())
    }

    #[test]
    fn a_root_commit_reverts_to_nothing() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.git(&["rev-parse", "HEAD"])?;
        fixture.write("later", "later\n")?;
        fixture.commit("later")?;
        assert!(matches!(
            fixture.revert(&root, None)?,
            RevertOutcome::Reverted { .. }
        ));
        assert_eq!(fixture.git(&["ls-files"])?, "later");
        Ok(())
    }

    #[test]
    fn stale_requests_moving_names_and_unfinished_operations_are_refused() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.write("file", &lines("one", "10"))?;
        let chosen = fixture.commit("change")?;
        for name in ["HEAD", "main", &chosen[..10], "--abort", ""] {
            assert!(fixture.revert(name, None).is_err(), "accepted {name:?}");
        }

        let request = WriteRequest::capture(&fixture.room, &[])?;
        fixture.write("other", "staged\n")?;
        fixture.git(&["add", "other"])?;
        let before = fixture.snapshot()?;
        let error = revert(&fixture.room, &request, &chosen, None).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(WriteRefused::Stale(parts)) if *parts == [StalePart::Index]
        ));

        fs::create_dir(fixture.project.join(".git/rebase-merge"))?;
        let error = fixture.revert(&chosen, None).unwrap_err();
        assert!(error.to_string().contains("rebase-merge"));
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    #[test]
    fn a_failing_signer_leaves_the_repository_alone() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.write("file", &lines("one", "10"))?;
        let chosen = fixture.commit("change")?;
        assert!(!signs_commits(&fixture.project)?);
        fixture.git(&["config", "commit.gpgSign", "true"])?;
        fixture.git(&["config", "gpg.program", "roomia-missing-signer"])?;
        assert!(signs_commits(&fixture.project)?);
        let before = fixture.snapshot()?;
        assert!(fixture.revert(&chosen, None).is_err());
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }
}
