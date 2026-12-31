//! Publish a reviewed tree without ever checking out files or staging the worktree.
//! Repository hooks run as the user and can themselves edit files.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    MAX_METADATA_BYTES, commit_plan::CommitPlan, git_cmd, head_oid, path_from_bytes,
    run_git_bounded, trim_line_end, write_guard::WriteGuard,
};
use crate::room::Room;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitResult {
    pub oid: String,
    pub tree_oid: String,
    pub parent_oid: Option<String>,
    /// HEAD already moved. Report these problems without suggesting a retry.
    pub warnings: Vec<String>,
}

// Only an explicit user commit should run repository hooks and honor commit.gpgSign.
// Keep the workspace command's executable, environment and other Git protections.
fn user_git(root: &Path, index: &Path) -> Command {
    let base = git_cmd(root);
    let mut cmd = Command::new(base.get_program());
    cmd.current_dir(root);
    #[cfg(test)]
    cmd.env_clear();
    for (key, value) in base.get_envs() {
        if let Some(value) = value {
            cmd.env(key, value);
        } else {
            cmd.env_remove(key);
        }
    }
    let mut args = base.get_args();
    while let Some(arg) = args.next() {
        if arg == "-c" {
            let setting = args.next().expect("git -c setting");
            let name = setting.to_string_lossy();
            if name.starts_with("core.hooksPath=") || name.starts_with("commit.gpgSign=") {
                continue;
            }
            cmd.arg(arg).arg(setting);
        } else {
            cmd.arg(arg);
        }
    }
    cmd.env("GIT_INDEX_FILE", index).env("GIT_EDITOR", ":");
    cmd
}

fn run(cmd: Command) -> Result<Vec<u8>> {
    Ok(run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?.stdout)
}

fn git_path(root: &Path, name: &str) -> Result<PathBuf> {
    let mut cmd = git_cmd(root);
    cmd.args(["rev-parse", "--git-path", name]);
    Ok(root.join(path_from_bytes(trim_line_end(&run(cmd)?))))
}

/// Run the commit hooks against the private index and sign the exact reviewed tree.
/// Separate object creation from publication so a hook or signer cannot silently
/// substitute another tree or invalidate the review during a long signing prompt.
pub fn execute(room: &Room, plan: &CommitPlan, message: &str) -> Result<CommitResult> {
    ensure!(!message.trim().is_empty(), "empty commit message");
    let guard = WriteGuard::acquire(room, plan.request())?;
    let root = guard.revalidate()?;
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        ensure!(
            !git_path(root, marker)?.try_exists()?,
            "unfinished Git operation: {marker}"
        );
    }
    let parent_oid = head_oid(root)?;
    let temp = tempfile::tempdir()?;
    let index = temp.path().join("index");
    let edit = temp.path().join("COMMIT_EDITMSG");
    let mut read = git_cmd(root);
    read.env("GIT_INDEX_FILE", &index)
        .args(["read-tree", plan.tree_oid()]);
    run(read)?;

    let hook = |name: &str| -> Result<()> {
        let mut cmd = user_git(root, &index);
        cmd.args(["hook", "run", "--ignore-missing", name]);
        if matches!(name, "prepare-commit-msg" | "commit-msg") {
            cmd.arg("--").arg(&edit);
            if name == "prepare-commit-msg" {
                cmd.arg("message");
            }
        }
        run(cmd).with_context(|| format!("{name} hook failed"))?;
        Ok(())
    };
    guard.revalidate()?;
    hook("pre-commit")?;
    fs::write(&edit, format!("{}\n", message.trim_end()))?;
    hook("prepare-commit-msg")?;
    hook("commit-msg")?;
    ensure!(
        !fs::read_to_string(&edit)?.trim().is_empty(),
        "empty commit message after hooks"
    );
    let mut tree = git_cmd(root);
    tree.env("GIT_INDEX_FILE", &index).arg("write-tree");
    ensure!(
        trim_line_end(&run(tree)?) == plan.tree_oid().as_bytes(),
        "hook changed the reviewed tree"
    );

    let mut signing = user_git(root, &index);
    signing.args([
        "config",
        "--bool",
        "--default=false",
        "--get",
        "commit.gpgSign",
    ]);
    let mut commit = user_git(root, &index);
    commit.args(["commit-tree", plan.tree_oid()]);
    if let Some(parent) = &parent_oid {
        commit.args(["-p", parent]);
    }
    if trim_line_end(&run(signing)?) == b"true" {
        commit.arg("-S");
    }
    commit.arg("-F").arg(&edit);
    guard.revalidate()?;
    let oid = std::str::from_utf8(trim_line_end(&run(commit)?))?.to_owned();

    let real = git_path(root, "index")?;
    let dir = real.parent().context("missing Git index directory")?;
    // Reserve Git's own lock by exclusive creation. Drop removes only our lock.
    let mut lock = tempfile::Builder::new()
        .prefix("index.lock")
        .rand_bytes(0)
        .tempfile_in(dir)
        .context("could not lock Git index")?;
    guard.revalidate()?;
    let next = temp.path().join("next");
    reconcile(root, &real, &next, plan)?;
    io::copy(&mut fs::File::open(&next)?, lock.as_file_mut())?;
    lock.as_file()
        .set_permissions(fs::metadata(&next)?.permissions())?;
    lock.as_file().sync_all()?;

    let mut update = user_git(root, &index);
    update.args([
        "update-ref",
        "-m",
        "commit: roomia",
        "HEAD",
        &oid,
        parent_oid.as_deref().unwrap_or(""),
    ]);
    guard.revalidate()?;
    run(update)?;
    let mut warnings = Vec::new();
    if let Err(error) = lock.persist(&real) {
        warnings.push(format!("commit created but index unchanged: {error}"));
    }
    if let Err(error) = hook("post-commit") {
        warnings.push(format!("{error:#}"));
    }
    Ok(CommitResult {
        oid,
        tree_oid: plan.tree_oid().to_owned(),
        parent_oid,
        warnings,
    })
}

// Apply exact entries to a copy. A pathspec reset could also reset unrelated
// descendants when a file has been replaced by a directory.
fn reconcile(root: &Path, real: &Path, next: &Path, plan: &CommitPlan) -> Result<()> {
    if real.try_exists()? {
        fs::copy(real, next)?;
    } else {
        let mut empty = git_cmd(root);
        empty
            .env("GIT_INDEX_FILE", next)
            .args(["read-tree", "--empty"]);
        run(empty)?;
    }
    let mut remove = git_cmd(root);
    remove
        .env("GIT_INDEX_FILE", next)
        .args(["update-index", "--force-remove", "--"])
        .args(plan.paths());
    run(remove)?;
    let mut list = git_cmd(root);
    list.args(["ls-tree", "-rz", plan.tree_oid(), "--"])
        .args(plan.paths());
    let mut add = git_cmd(root);
    add.env("GIT_INDEX_FILE", next)
        .args(["update-index", "--add"]);
    for entry in run(list)?.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let tab = entry
            .iter()
            .position(|&b| b == b'\t')
            .context("missing tree path")?;
        let path = path_from_bytes(&entry[tab + 1..]);
        if plan.paths().binary_search(&path).is_ok() {
            let mut fields = std::str::from_utf8(&entry[..tab])?.split_whitespace();
            let mode = fields.next().context("missing tree mode")?;
            let oid = fields.nth(1).context("missing tree object")?;
            add.args(["--cacheinfo", mode, oid]).arg(path);
        }
    }
    run(add)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        project_git::{commit_plan::prepare, working_changes},
        state::test_state::StateHome,
    };

    fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let mut cmd = git_cmd(root);
        cmd.args(args);
        run(cmd)
    }

    fn fixture(test: impl FnOnce(&Room, &Path, &CommitPlan) -> Result<()>) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(temp.path())?;
        let _state = StateHome::set(base.join("state"));
        let root = base.join("project");
        fs::create_dir(&root)?;
        git(&root, &["init", "-q", "-b", "main"])?;
        git(&root, &["config", "user.name", "Ada"])?;
        git(&root, &["config", "user.email", "ada@example.test"])?;
        let room = Room::init_with_workspace(base.join("room"), Some(&root))?;
        fs::write(root.join("chosen"), "reviewed")?;
        fs::write(root.join("other"), "staged")?;
        git(&root, &["add", "chosen", "other"])?;
        fs::write(root.join("chosen"), "later")?;
        fs::write(root.join("other"), "unstaged")?;
        fs::write(root.join("new"), "included")?;
        let mut rows = working_changes(&root)?;
        rows.staged.retain(|row| row.path == Path::new("chosen"));
        rows.unstaged.retain(|row| row.path == Path::new("new"));
        let plan = prepare(&room, &rows)?;
        test(&room, &root, &plan)?;
        assert_eq!(fs::read(root.join("other"))?, b"unstaged");
        assert_eq!(git(&root, &["show", ":other"])?, b"staged");
        assert_eq!(fs::read(root.join("chosen"))?, b"later");
        Ok(())
    }

    #[test]
    fn publishes_only_reviewed_entries_and_handles_a_followup_deletion() -> Result<()> {
        fixture(|room, root, plan| {
            let first = execute(room, plan, "initial")?;
            assert!(first.warnings.is_empty());
            assert_eq!(first.parent_oid, None);
            assert_eq!(head_oid(root)?.as_ref(), Some(&first.oid));
            assert_eq!(
                trim_line_end(&git(root, &["rev-parse", "HEAD^{tree}"])?),
                plan.tree_oid().as_bytes()
            );
            assert_eq!(git(root, &["show", ":chosen"])?, b"reviewed");
            assert_eq!(git(root, &["show", ":new"])?, b"included");
            fs::remove_file(root.join("new"))?;
            let mut rows = working_changes(root)?;
            rows.staged.clear();
            rows.unstaged.retain(|row| row.path == Path::new("new"));
            let deletion = prepare(room, &rows)?;
            let second = execute(room, &deletion, "delete")?;
            assert_eq!(second.parent_oid, Some(first.oid));
            assert!(git(root, &["ls-files", "--", "new"])?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn refuses_stale_paths_and_respects_an_existing_index_lock() -> Result<()> {
        fixture(|room, root, plan| {
            let lock = root.join(".git/index.lock");
            fs::write(&lock, "busy")?;
            assert!(execute(room, plan, "locked").is_err());
            assert_eq!(fs::read(&lock)?, b"busy");
            fs::remove_file(lock)?;
            fs::write(root.join("new"), "changed")?;
            assert!(execute(room, plan, "stale").is_err());
            assert!(head_oid(root)?.is_none());
            Ok(())
        })
    }

    #[test]
    fn signing_failure_leaves_index_and_head_alone() -> Result<()> {
        fixture(|room, root, plan| {
            git(root, &["config", "commit.gpgSign", "true"])?;
            git(root, &["config", "gpg.program", "roomia-missing-signer"])?;
            let index = fs::read(root.join(".git/index"))?;
            assert!(execute(room, plan, "signed").is_err());
            assert!(head_oid(root)?.is_none());
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn hooks_can_edit_the_message_but_cannot_expand_the_selection() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fixture(|room, root, plan| {
            git(root, &["config", "core.hooksPath", ".git/custom"])?;
            let hooks = root.join(".git/custom");
            fs::create_dir(&hooks)?;
            let install = |name: &str, script: &str| -> Result<()> {
                let path = hooks.join(name);
                fs::write(&path, format!("#!/bin/sh\n{script}\n"))?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
                Ok(())
            };
            let index = fs::read(root.join(".git/index"))?;
            install("pre-commit", "exit 1")?;
            assert!(execute(room, plan, "rejected").is_err());
            install("pre-commit", "git add other")?;
            assert!(execute(room, plan, "changed tree").is_err());
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert!(head_oid(root)?.is_none());
            install("pre-commit", "exit 0")?;
            install("commit-msg", r#"echo edited > "$1""#)?;
            install("post-commit", "exit 1")?;
            let result = execute(room, plan, "original")?;
            assert_eq!(result.warnings.len(), 1);
            assert_eq!(git(root, &["log", "-1", "--format=%s"])?, b"edited\n");
            Ok(())
        })
    }
}
