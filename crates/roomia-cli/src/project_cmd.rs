//! Guarded local Git commands (`roomia project`) with structured JSON results.
//!
//! Every subcommand previews by default and requires an explicit flag to write (`--yes` for
//! `commit` and `push`, `--fast-forward` for `fetch`). Writes are refused when `ROOMIA_ROLE` is
//! set unless the room's role permissions allow the action.

use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use roomia_core::{
    project_git::{
        self, DiffText, FileStatus, PushPreview, WorkingChange, WorkingTreeChanges,
        commit::{self, CommitResult},
        commit_plan,
        sync::{self, SyncPreview},
        write_guard::WriteRequest,
    },
    roles,
    room::Room,
};
use serde::{Deserialize, Serialize};

#[derive(Subcommand)]
pub enum Action {
    /// Preview or commit selected files without staging unrelated changes.
    Commit {
        /// Commit message. Required when committing with --yes.
        #[arg(short, long, value_name = "TEXT")]
        message: Option<String>,
        /// Commit only the staged index version of the selected files.
        #[arg(long)]
        staged: bool,
        /// Execute the commit. Without --yes, only prepare and print the preview as JSON.
        #[arg(long)]
        yes: bool,
        /// Repository-relative paths to include in the commit.
        #[arg(required = true, value_name = "PATH")]
        files: Vec<PathBuf>,
    },
    /// Fetch the current branch's upstream and optionally fast-forward to it.
    Fetch {
        /// Fast-forward the current branch and worktree to the fetched upstream.
        #[arg(long)]
        fast_forward: bool,
    },
    /// Preview or publish the current branch to its remote destination (never forces).
    Push {
        /// Execute the push after verifying the preview. Without --yes, only print the preview.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitOutput {
    pub committed: bool,
    pub tree_oid: String,
    pub paths: Vec<PathBuf>,
    pub diff: DiffText,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<CommitResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchOutput {
    pub fast_forwarded: bool,
    pub preview: SyncPreview,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushOutput {
    pub pushed: bool,
    pub preview: PushPreview,
}

pub fn run(action: Action, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    let role_env = env::var_os("ROOMIA_ROLE");
    let value = execute(action, &room, role_env.as_deref())?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

fn execute(action: Action, room: &Room, role_env: Option<&OsStr>) -> Result<serde_json::Value> {
    match action {
        Action::Commit {
            message,
            staged,
            yes,
            files,
        } => {
            let output = commit_cmd(room, role_env, message.as_deref(), staged, yes, &files)?;
            Ok(serde_json::to_value(output)?)
        }
        Action::Fetch { fast_forward } => {
            let output = fetch_cmd(room, role_env, fast_forward)?;
            Ok(serde_json::to_value(output)?)
        }
        Action::Push { yes } => {
            let output = push_cmd(room, role_env, yes)?;
            Ok(serde_json::to_value(output)?)
        }
    }
}

fn commit_cmd(
    room: &Room,
    role_env: Option<&OsStr>,
    message: Option<&str>,
    staged_only: bool,
    yes: bool,
    files: &[PathBuf],
) -> Result<CommitOutput> {
    if yes {
        check_write_permission(room, role_env, roles::Action::Commit)?;
        let msg = message.context("--message is required when committing with --yes")?;
        ensure!(!msg.trim().is_empty(), "empty commit message");
    }

    let requested = normalize_paths(files)?;
    let current = project_git::working_changes(&room.workspace())?;
    let selected = select_changes(&current, &requested, staged_only)?;
    let plan = commit_plan::prepare(room, &selected)?;

    let tree_oid = plan.tree_oid().to_owned();
    let paths = plan.paths().to_vec();
    let diff = plan.diff().clone();

    if !yes {
        return Ok(CommitOutput {
            committed: false,
            tree_oid,
            paths,
            diff,
            result: None,
        });
    }

    let message = message.context("--message is required when committing with --yes")?;
    let result = commit::execute(room, &plan, message)?;
    Ok(CommitOutput {
        committed: true,
        tree_oid,
        paths,
        diff,
        result: Some(result),
    })
}

fn fetch_cmd(room: &Room, role_env: Option<&OsStr>, fast_forward: bool) -> Result<FetchOutput> {
    if !fast_forward {
        let preview = sync::fetch(&room.workspace())?;
        return Ok(FetchOutput {
            fast_forwarded: false,
            preview,
            head_oid: None,
        });
    }

    check_write_permission(room, role_env, roles::Action::Commit)?;
    let request = WriteRequest::capture(room, &[])?;
    let preview = sync::fetch(&room.workspace())?;
    sync::fast_forward(room, &request, &preview)?;
    let head_oid = Some(preview.upstream_oid.clone());
    Ok(FetchOutput {
        fast_forwarded: true,
        preview,
        head_oid,
    })
}

fn push_cmd(room: &Room, role_env: Option<&OsStr>, yes: bool) -> Result<PushOutput> {
    if yes {
        check_write_permission(room, role_env, roles::Action::Push)?;
    }
    let workspace = room.workspace();
    let preview = project_git::preview_push(&workspace)?;
    if !yes {
        return Ok(PushOutput {
            pushed: false,
            preview,
        });
    }
    project_git::push(&workspace, &preview)?;
    Ok(PushOutput {
        pushed: true,
        preview,
    })
}

fn check_write_permission(
    room: &Room,
    role_env: Option<&OsStr>,
    action: roles::Action,
) -> Result<()> {
    let Some(raw_role) = role_env else {
        return Ok(());
    };
    let role_name = raw_role
        .to_str()
        .context("ROOMIA_ROLE is not valid UTF-8; write refused")?;
    let policy = roles::Policy::load(room)?;
    let role: roles::Role = role_name.parse()?;
    ensure!(
        policy.enabled(role),
        "called agent role {role_name:?} is disabled in this room"
    );
    ensure!(
        policy.of(role).can.contains(&action),
        "called agent role {role_name:?} is not allowed to {} in this room",
        action_label(action)
    );
    Ok(())
}

fn action_label(action: roles::Action) -> &'static str {
    match action {
        roles::Action::Edit => "edit",
        roles::Action::Commit => "write local Git history",
        roles::Action::Push => "push",
    }
}

fn normalize_paths(files: &[PathBuf]) -> Result<BTreeSet<PathBuf>> {
    ensure!(!files.is_empty(), "select at least one file");
    let mut normalized = BTreeSet::new();
    for file in files {
        ensure!(!file.as_os_str().is_empty(), "path must not be empty");
        let mut clean = PathBuf::new();
        for component in file.components() {
            match component {
                Component::Normal(part) => clean.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!(
                        "path must be relative to the repository root: {}",
                        file.display()
                    );
                }
            }
        }
        ensure!(
            !clean.as_os_str().is_empty(),
            "select files, not the whole repository"
        );
        normalized.insert(clean);
    }
    Ok(normalized)
}

fn row_matches(row: &WorkingChange, requested: &BTreeSet<PathBuf>) -> bool {
    requested.contains(&row.path)
        || (row.status == FileStatus::Renamed
            && row
                .old_path
                .as_ref()
                .is_some_and(|old| requested.contains(old)))
}

fn select_changes(
    current: &WorkingTreeChanges,
    requested: &BTreeSet<PathBuf>,
    staged_only: bool,
) -> Result<WorkingTreeChanges> {
    for conflict in &current.conflicts {
        if row_matches(conflict, requested) {
            bail!("cannot commit conflicted path: {}", conflict.path.display());
        }
    }

    let staged: Vec<_> = current
        .staged
        .iter()
        .filter(|row| row_matches(row, requested))
        .cloned()
        .collect();
    let unstaged: Vec<_> = if staged_only {
        Vec::new()
    } else {
        current
            .unstaged
            .iter()
            .filter(|row| row_matches(row, requested))
            .cloned()
            .collect()
    };

    for path in requested {
        let matched = staged.iter().chain(unstaged.iter()).any(|row| {
            row.path == *path
                || (row.status == FileStatus::Renamed && row.old_path.as_deref() == Some(path))
        });
        ensure!(
            matched,
            "no {} change found for {}",
            if staged_only {
                "staged"
            } else {
                "working tree"
            },
            path.display()
        );
    }

    Ok(WorkingTreeChanges {
        staged,
        unstaged,
        conflicts: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use clap::Parser;
    use roomia_core::TestStateHome;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        action: Action,
    }

    fn git(root: &Path, args: &[&str]) -> Result<String> {
        let output = Command::new(roomia_core::test_git_program())
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", roomia_platform::dirs::null_device())
            .args([
                "-c",
                "user.name=Ada",
                "-c",
                "user.email=ada@example.test",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .context("run git")?;
        ensure!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    struct RepoFixture {
        _temp: tempfile::TempDir,
        _state: TestStateHome,
        project: PathBuf,
        other: PathBuf,
        room: Room,
    }

    impl RepoFixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let base = roomia_platform::fs::canonicalize(temp.path())?;
            let state = TestStateHome::set(base.join("state"));
            let other = base.join("other");
            let project = base.join("project");

            git(&base, &["init", "-q", "--bare", "-b", "main", "origin"])?;
            git(&base, &["clone", "-q", "origin", "other"])?;
            git(&other, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
            fs::write(other.join("base.txt"), "base\n")?;
            git(&other, &["add", "base.txt"])?;
            git(&other, &["commit", "-qm", "initial"])?;
            git(&other, &["push", "-q", "origin", "main"])?;

            git(&base, &["clone", "-q", "origin", "project"])?;
            git(&project, &["config", "user.name", "Ada"])?;
            git(&project, &["config", "user.email", "ada@example.test"])?;
            git(&project, &["config", "commit.gpgSign", "false"])?;
            let room = Room::init_with_workspace(base.join("room"), Some(&project))?;
            Ok(Self {
                _temp: temp,
                _state: state,
                project,
                other,
                room,
            })
        }

        fn push_from_other(&self, file: &str, content: &str, msg: &str) -> Result<String> {
            fs::write(self.other.join(file), content)?;
            git(&self.other, &["add", file])?;
            git(&self.other, &["commit", "-qm", msg])?;
            git(&self.other, &["push", "-q", "origin", "main"])?;
            git(&self.other, &["rev-parse", "HEAD"])
        }
    }

    #[test]
    fn commit_preview_and_execute_selected_files_only() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;

        fs::write(fixture.project.join("chosen.txt"), "staged\n")?;
        fs::write(fixture.project.join("other.txt"), "leave out\n")?;
        git(&fixture.project, &["add", "chosen.txt"])?;
        fs::write(fixture.project.join("chosen.txt"), "working\n")?;

        // Preview without --yes leaves HEAD untouched and returns JSON diff.
        let preview_val = execute(
            Action::Commit {
                message: None,
                staged: true,
                yes: false,
                files: vec![PathBuf::from("./chosen.txt")],
            },
            &fixture.room,
            None,
        )?;
        let preview: CommitOutput = serde_json::from_value(preview_val)?;
        assert!(!preview.committed);
        assert!(preview.result.is_none());
        assert_eq!(preview.paths, vec![PathBuf::from("chosen.txt")]);
        assert!(preview.diff.text.contains("+staged"));
        assert!(!preview.diff.text.contains("working"));
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, initial_head);

        // --yes without --message is refused.
        assert!(
            execute(
                Action::Commit {
                    message: None,
                    staged: true,
                    yes: true,
                    files: vec![PathBuf::from("chosen.txt")],
                },
                &fixture.room,
                None,
            )
            .is_err()
        );

        // --yes with --staged commits only the staged version and keeps other.txt untouched.
        let commit_val = execute(
            Action::Commit {
                message: Some("add chosen".into()),
                staged: true,
                yes: true,
                files: vec![PathBuf::from("chosen.txt")],
            },
            &fixture.room,
            None,
        )?;
        let committed: CommitOutput = serde_json::from_value(commit_val)?;
        assert!(committed.committed);
        let result = committed.result.expect("commit result");
        assert_eq!(result.parent_oid.as_deref(), Some(initial_head.as_str()));
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, result.oid);
        assert_eq!(
            git(&fixture.project, &["show", "HEAD:chosen.txt"])?,
            "staged"
        );
        assert_eq!(
            fs::read_to_string(fixture.project.join("chosen.txt"))?,
            "working\n"
        );
        assert_eq!(
            fs::read_to_string(fixture.project.join("other.txt"))?,
            "leave out\n"
        );
        Ok(())
    }

    #[test]
    fn fetch_preview_and_explicit_fast_forward() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;
        let remote_head = fixture.push_from_other("base.txt", "updated\n", "remote update")?;

        // Plain fetch updates tracking ref only and does not move HEAD.
        let fetch_val = execute(
            Action::Fetch {
                fast_forward: false,
            },
            &fixture.room,
            None,
        )?;
        let fetched: FetchOutput = serde_json::from_value(fetch_val)?;
        assert!(!fetched.fast_forwarded);
        assert!(fetched.head_oid.is_none());
        assert_eq!(fetched.preview.ahead, 0);
        assert_eq!(fetched.preview.behind, 1);
        assert_eq!(fetched.preview.upstream_oid, remote_head);
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, initial_head);

        // Explicit --fast-forward moves HEAD to the fetched upstream.
        let ff_val = execute(Action::Fetch { fast_forward: true }, &fixture.room, None)?;
        let ff: FetchOutput = serde_json::from_value(ff_val)?;
        assert!(ff.fast_forwarded);
        assert_eq!(ff.head_oid.as_deref(), Some(remote_head.as_str()));
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, remote_head);
        assert_eq!(
            fs::read_to_string(fixture.project.join("base.txt"))?.replace("\r\n", "\n"),
            "updated\n"
        );
        Ok(())
    }

    #[test]
    fn push_preview_and_execute_without_force() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;
        fs::write(fixture.project.join("base.txt"), "local\n")?;
        git(&fixture.project, &["add", "base.txt"])?;
        git(&fixture.project, &["commit", "-qm", "local change"])?;
        let local_head = git(&fixture.project, &["rev-parse", "HEAD"])?;

        // Preview shows destination and commits without pushing.
        let preview_val = execute(Action::Push { yes: false }, &fixture.room, None)?;
        let preview: PushOutput = serde_json::from_value(preview_val)?;
        assert!(!preview.pushed);
        assert_eq!(preview.preview.branch, "main");
        assert_eq!(preview.preview.remote, "origin");
        assert_eq!(preview.preview.destination, "refs/heads/main");
        assert_eq!(preview.preview.commits.len(), 1);
        assert_eq!(preview.preview.commits[0].subject, "local change");
        assert_eq!(
            git(&fixture.other, &["ls-remote", "origin", "refs/heads/main"])?
                .split_whitespace()
                .next(),
            Some(initial_head.as_str())
        );

        // Execute with --yes pushes the previewed commit.
        let pushed_val = execute(Action::Push { yes: true }, &fixture.room, None)?;
        let pushed: PushOutput = serde_json::from_value(pushed_val)?;
        assert!(pushed.pushed);
        assert_eq!(pushed.preview.head, local_head);
        assert_eq!(
            git(&fixture.other, &["ls-remote", "origin", "refs/heads/main"])?
                .split_whitespace()
                .next(),
            Some(local_head.as_str())
        );

        // Force flags are not accepted by the CLI parser.
        assert!(TestCli::try_parse_from(["project", "push", "--force"]).is_err());
        assert!(TestCli::try_parse_from(["project", "push", "-f"]).is_err());
        Ok(())
    }

    #[test]
    fn called_agents_are_refused_writes_but_allowed_previews() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;
        let remote_head = fixture.push_from_other("remote.txt", "r\n", "remote")?;
        fs::write(fixture.project.join("local.txt"), "l\n")?;

        for role in ["intern", "junior", "senior", "unknown"] {
            let role_os = Some(OsStr::new(role));

            let err = execute(
                Action::Commit {
                    message: Some("blocked".into()),
                    staged: false,
                    yes: true,
                    files: vec![PathBuf::from("local.txt")],
                },
                &fixture.room,
                role_os,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("not allowed")
                    || err.to_string().contains("unknown called role")
                    || err.to_string().contains("disabled"),
                "unexpected commit error for {role}: {err:#}"
            );

            assert!(execute(Action::Fetch { fast_forward: true }, &fixture.room, role_os).is_err());
            assert!(execute(Action::Push { yes: true }, &fixture.room, role_os).is_err());
        }

        // Previews are still allowed for called agents.
        let senior = Some(OsStr::new("senior"));
        let commit_preview: CommitOutput = serde_json::from_value(execute(
            Action::Commit {
                message: None,
                staged: false,
                yes: false,
                files: vec![PathBuf::from("local.txt")],
            },
            &fixture.room,
            senior,
        )?)?;
        assert!(!commit_preview.committed);

        let fetch_preview: FetchOutput = serde_json::from_value(execute(
            Action::Fetch {
                fast_forward: false,
            },
            &fixture.room,
            senior,
        )?)?;
        assert!(!fetch_preview.fast_forwarded);
        assert_eq!(fetch_preview.preview.upstream_oid, remote_head);

        // HEAD never moved.
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, initial_head);
        Ok(())
    }
}
