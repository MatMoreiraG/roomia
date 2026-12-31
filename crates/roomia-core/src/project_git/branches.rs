//! Local branches for the Project view. Capture a write request before review with
//! an empty path selection. Both writes check the whole worktree under the lock.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    MAX_METADATA_BYTES, git_cmd, repo_root, repo_state, run_git_bounded,
    write_guard::{WriteGuard, WriteRequest},
};
use crate::room::Room;

/// A local branch and the commit it points to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    pub name: String,
    pub oid: String,
    pub current: bool,
}

/// Lists local branches in ref name order. None is current when HEAD is detached.
pub fn list(repo: &Path) -> Result<Vec<Branch>> {
    let root = repo_root(repo)?;
    let mut cmd = git_cmd(&root);
    cmd.args([
        "for-each-ref",
        "--sort=refname",
        "--format=%(HEAD)%00%(objectname)%00%(refname:strip=2)",
        "refs/heads/",
    ]);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    // A lossy conversion could select a different ref when the name is passed back.
    std::str::from_utf8(&out.stdout)
        .context("local branch name is not UTF-8")?
        .lines()
        .map(|line| {
            let (marker, rest) = line.split_once('\0').context("missing branch marker")?;
            let (oid, name) = rest.split_once('\0').context("missing branch name")?;
            Ok(Branch {
                name: name.to_owned(),
                oid: oid.to_owned(),
                current: marker == "*",
            })
        })
        .collect()
}

/// Creates a branch at the reviewed HEAD without switching or resetting an existing branch.
pub fn create(room: &Room, request: &WriteRequest, name: &str) -> Result<()> {
    let guard = prepare(room, request, name)?;
    let mut cmd = git_cmd(guard.revalidate()?);
    cmd.args(["branch", "--no-track", "--", name, "HEAD"]);
    run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    Ok(())
}

/// Switches to an existing local branch without guessing a remote or overwriting ignored files.
pub fn switch(room: &Room, request: &WriteRequest, name: &str) -> Result<()> {
    let guard = prepare(room, request, name)?;
    let mut verify = git_cmd(guard.revalidate()?);
    verify.args([
        "show-ref",
        "--verify",
        "--quiet",
        &format!("refs/heads/{name}"),
    ]);
    run_git_bounded(verify, MAX_METADATA_BYTES, false, false)
        .with_context(|| format!("cannot find local branch {name:?}"))?;

    let mut cmd = git_cmd(guard.revalidate()?);
    cmd.args([
        "switch",
        "--no-guess",
        "--no-overwrite-ignore",
        "--no-recurse-submodules",
        name,
    ]);
    run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    Ok(())
}

fn prepare<'a>(room: &'a Room, request: &'a WriteRequest, name: &str) -> Result<WriteGuard<'a>> {
    ensure!(
        !name.starts_with('-') && !matches!(name, "@" | "HEAD") && !name.contains('\0'),
        "invalid branch name {name:?}"
    );
    let guard = WriteGuard::acquire(room, request)?;
    let root = guard.revalidate()?;
    // Check the full ref to disallow checkout shorthand such as @{-1}.
    let mut check = git_cmd(root);
    check.args(["check-ref-format", &format!("refs/heads/{name}")]);
    run_git_bounded(check, MAX_METADATA_BYTES, false, false)
        .with_context(|| format!("invalid branch name {name:?}"))?;

    let state = repo_state(root)?;
    ensure!(!state.is_detached(), "HEAD is detached");
    ensure!(!state.empty, "HEAD has no commit yet");
    let mut status = git_cmd(root);
    status.args([
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ]);
    let out = run_git_bounded(status, MAX_METADATA_BYTES, false, false)?;
    ensure!(
        out.stdout.is_empty(),
        "commit or stash worktree changes first"
    );
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::state::test_state::StateHome;

    fn git(root: &Path, args: &[&str]) -> Result<()> {
        let mut cmd = crate::test_git(root);
        cmd.args(["-c", "user.name=Ada", "-c", "user.email=ada@example.test"])
            .args(args);
        run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
        Ok(())
    }

    fn fixture(test: impl FnOnce(&Room, &Path) -> Result<()>) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(temp.path())?;
        let _state = StateHome::set(base.join("state"));
        let root = base.join("project");
        fs::create_dir(&root)?;
        git(&root, &["init", "-q", "-b", "main"])?;
        fs::write(root.join("file"), "base")?;
        fs::write(root.join(".gitignore"), "/ignored\n")?;
        git(&root, &["add", "-A"])?;
        git(&root, &["commit", "-qm", "base"])?;
        let room = Room::init_with_workspace(base.join("room"), Some(&root))?;
        test(&room, &root)
    }

    #[test]
    fn create_and_switch_only_local_branches_and_reject_stale_head() -> Result<()> {
        fixture(|room, root| {
            git(root, &["update-ref", "refs/remotes/origin/topic", "HEAD"])?;
            git(root, &["tag", "tagged"])?;
            let request = WriteRequest::capture(room, &[])?;
            for name in ["topic", "tagged", "-", "@{-1}"] {
                assert!(switch(room, &request, name).is_err());
            }
            assert!(create(room, &request, "--force").is_err());
            create(room, &request, "dev/topic")?;
            assert!(create(room, &request, "dev/topic").is_err());
            let branches = list(root)?;
            assert_eq!(branches.len(), 2);
            assert_eq!(branches[0].name, "dev/topic");
            assert_eq!(branches[0].oid, branches[1].oid);
            assert!(branches[1].current);
            switch(room, &request, "dev/topic")?;
            assert!(list(root)?[0].current);
            assert!(switch(room, &request, "main").is_err());
            assert!(create(room, &request, "stale").is_err());
            Ok(())
        })
    }

    #[test]
    fn refuses_detached_head_and_dirty_worktrees_even_after_review() -> Result<()> {
        fixture(|room, root| {
            git(root, &["branch", "topic"])?;
            let refused = |request: &WriteRequest| -> Result<()> {
                assert!(switch(room, request, "topic").is_err());
                assert!(create(room, request, "new").is_err());
                assert_eq!(list(root)?.len(), 2);
                Ok(())
            };
            git(root, &["switch", "--detach"])?;
            assert!(list(root)?.iter().all(|branch| !branch.current));
            refused(&WriteRequest::capture(room, &[])?)?;
            git(root, &["switch", "main"])?;
            let request = WriteRequest::capture(room, &[])?;
            fs::write(root.join("new"), "mine")?;
            refused(&request)?;
            fs::rename(root.join("new"), root.join("file"))?;
            refused(&request)?;
            git(root, &["add", "file"])?;
            refused(&WriteRequest::capture(room, &[])?)?;
            assert_eq!(fs::read_to_string(root.join("file"))?, "mine");
            assert_eq!(repo_state(root)?.branch(), Some("main"));
            Ok(())
        })
    }

    #[test]
    fn switch_preserves_ignored_file_in_the_way() -> Result<()> {
        fixture(|room, root| {
            git(root, &["switch", "-c", "topic"])?;
            let path = root.join("ignored");
            fs::write(&path, "tracked")?;
            git(root, &["add", "-f", "ignored"])?;
            git(root, &["commit", "-qm", "track ignored"])?;
            git(root, &["switch", "main"])?;
            fs::write(&path, "mine")?;
            assert!(switch(room, &WriteRequest::capture(room, &[])?, "topic").is_err());
            assert_eq!(fs::read_to_string(path)?, "mine");
            assert_eq!(repo_state(root)?.branch(), Some("main"));
            Ok(())
        })
    }
}
