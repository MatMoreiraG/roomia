use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use bstr::ByteSlice;
use gix_glob::{Pattern, wildmatch};
use sha2::{Digest, Sha256};

use super::{Action, Capabilities, EditScope};
use crate::{
    room::{Room, atomic_write},
    state,
    trust::shell_quote,
};

const CONFIG_FILES: &[&str] = &["room.toml", "routing.toml", "approvals", "approvals.json"];
const ROOM_FILES: &[&str] = &["board.md", "minutes.md", "backlog"];
const DEPENDENCIES: &[&str] = &[
    "**/Cargo.toml",
    "**/Cargo.lock",
    "**/package.json",
    "**/package-lock.json",
    "**/pnpm-lock.yaml",
    "**/yarn.lock",
    "**/pyproject.toml",
    "**/requirements*.txt",
    "**/uv.lock",
    "**/go.mod",
    "**/go.sum",
    "**/Gemfile",
    "**/Gemfile.lock",
];

#[derive(Clone, Debug)]
pub(crate) struct Protection {
    workspace: PathBuf,
    room: PathBuf,
    patterns: Vec<Pattern>,
    fixed: Vec<PathBuf>,
}

impl Protection {
    pub(crate) fn new(room: &Room, globs: &[String], capabilities: &Capabilities) -> Result<Self> {
        let workspace = room.workspace().canonicalize()?;
        let mut fixed = CONFIG_FILES
            .iter()
            .map(|file| room.path().join(file))
            .collect::<Vec<_>>();
        if !capabilities.room_writes {
            fixed.extend(ROOM_FILES.iter().map(|file| room.path().join(file)));
        }
        let mut patterns = Vec::new();
        for pattern in globs
            .iter()
            .chain(&capabilities.protected_paths)
            .map(String::as_str)
            .chain(
                DEPENDENCIES
                    .iter()
                    .copied()
                    .filter(|_| !capabilities.dependencies),
            )
        {
            ensure!(
                !pattern.starts_with('/') && !pattern.split('/').any(|part| part == ".."),
                "protect paths must be workspace-relative: {pattern:?}"
            );
            let pattern = Pattern::from_bytes_without_negation(pattern.as_bytes())
                .with_context(|| format!("invalid protect glob {pattern:?}"))?;
            patterns.push(pattern);
        }
        Ok(Self {
            workspace,
            room: room.path().into(),
            patterns,
            fixed,
        })
    }

    fn matches(&self, path: &Path) -> bool {
        let relative = path.strip_prefix(&self.workspace).expect("workspace entry");
        self.patterns.iter().any(|pattern| {
            pattern.matches(
                relative.as_os_str().as_encoded_bytes().as_bstr(),
                wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
            )
        })
    }

    fn visit(&self, dir: &Path, all: bool, found: &mut BTreeSet<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            let matched = all || self.matches(&path);
            if matched {
                found.insert(path.clone());
            }
            if entry.file_type()?.is_dir() {
                self.visit(&path, matched, found)?;
            }
        }
        Ok(())
    }

    fn paths(&self) -> Result<BTreeSet<PathBuf>> {
        let mut found = BTreeSet::new();
        if !self.patterns.is_empty() {
            self.visit(&self.workspace, false, &mut found)?;
        }
        for path in &self.fixed {
            match fs::symlink_metadata(path) {
                Ok(metadata) => {
                    found.insert(path.clone());
                    if metadata.is_dir() {
                        // Backlog is also writable by the leader. Changes during overlapping calls
                        // are reported using the same attribution limitation as workspace changes.
                        self.visit(path, true, &mut found)?;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(found)
    }

    pub(crate) fn mounts(&self, can_commit: bool) -> Result<Vec<PathBuf>> {
        let mut paths = self.paths()?;
        if !can_commit {
            let marker = self.workspace.join(".git");
            if marker.try_exists()? {
                paths.insert(marker);
            }
            for args in [
                ["rev-parse", "--absolute-git-dir", ""],
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ] {
                if let Some(dir) = git_output(
                    &self.workspace,
                    args.into_iter().filter(|arg| !arg.is_empty()),
                )? {
                    paths.insert(PathBuf::from(dir));
                }
            }
        }
        let mut mounts: Vec<PathBuf> = Vec::new();
        for path in paths {
            if mounts.iter().any(|parent| path.starts_with(parent)) {
                continue;
            }
            ensure!(
                !fs::symlink_metadata(&path)?.is_symlink(),
                "cannot mount a protected symlink read-only: {}",
                path.display()
            );
            mounts.push(path);
        }
        Ok(mounts)
    }

    fn hashes(&self) -> Result<BTreeMap<PathBuf, (u32, String)>> {
        self.paths()?
            .into_iter()
            .map(|path| {
                let meta = fs::symlink_metadata(&path)?;
                let content = if meta.is_file() {
                    let mut hash = Sha256::new();
                    io::copy(&mut File::open(&path)?, &mut hash)?;
                    format!("{:x}", hash.finalize())
                } else if meta.is_symlink() {
                    state::path_digest(&fs::read_link(&path)?)
                } else {
                    String::new()
                };
                Ok((path, (meta.permissions().mode(), content)))
            })
            .collect()
    }

    pub(crate) fn delivery_dirs(&self) -> Vec<PathBuf> {
        [
            self.workspace.join("deliverables"),
            self.room.join("deliverables"),
        ]
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
    }
}

fn git_output<'a>(
    workspace: &Path,
    args: impl IntoIterator<Item = &'a str>,
) -> Result<Option<String>> {
    let result = Command::new("git")
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output();
    match result {
        Ok(output) if output.status.success() => Ok(Some(
            String::from_utf8_lossy(&output.stdout)
                .trim_end_matches('\n')
                .into(),
        )),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Snapshot of the protected files. Git refs and HEAD are deliberately not compared: the
/// leader commits while jobs run and nothing in the repository tells its commits from an agent's,
/// so a ref move can never be blamed on a job. Hooks and read-only mounts prevent agent commits.
pub(crate) struct Audit {
    files: BTreeMap<PathBuf, (u32, String)>,
}

impl Audit {
    pub(crate) fn capture(protection: &Protection) -> Result<Self> {
        Ok(Self {
            files: protection.hashes()?,
        })
    }

    pub(crate) fn violation(
        &self,
        after: &Self,
        role: &super::Resolved,
        report: &crate::workspace::Report,
    ) -> Option<String> {
        let capabilities = &role.capabilities;
        let git = format!(
            "git -C {}",
            shell_quote(&role.protection.workspace.to_string_lossy())
        );
        let mut changes = Vec::new();
        let mut undo = Vec::new();
        for path in self
            .files
            .keys()
            .chain(after.files.keys())
            .collect::<BTreeSet<_>>()
        {
            if self.files.get(path) == after.files.get(path) {
                continue;
            }
            // Blame a protected file only if no one else can explain the change: inside the
            // workspace it must be among the paths this job changed on its own; elsewhere the job
            // must not have overlapped another one.
            let relative = path.strip_prefix(&role.protection.workspace).ok();
            let blamed = match (relative, &report.blame) {
                (Some(relative), Some(blame)) => {
                    use std::os::unix::ffi::OsStrExt;
                    blame.contains(relative.as_os_str().as_bytes())
                }
                _ => !report.overlapped,
            };
            if !blamed {
                continue;
            }
            changes.push(format!("protected path changed: {}", path.display()));
            if let Some(relative) = relative {
                let relative = shell_quote(&relative.to_string_lossy());
                if self.files.contains_key(path) {
                    undo.push(format!("{git} --literal-pathspecs restore --worktree -- {relative} (if the index has the original; otherwise restore from your pre-call copy)"));
                } else {
                    undo.push(format!(
                        "{git} --literal-pathspecs clean -fdx -- {relative} (if untracked)"
                    ));
                }
            }
        }
        let scope = capabilities.scope();
        if scope != EditScope::Workspace
            && let Some(paths) = &report.blame
        {
            let deliveries = role.protection.delivery_dirs();
            for bytes in paths {
                use std::os::unix::ffi::OsStrExt;
                let path = role
                    .protection
                    .workspace
                    .join(std::ffi::OsStr::from_bytes(bytes));
                if scope == EditScope::ReadOnly
                    || !deliveries.iter().any(|dir| path.starts_with(dir))
                {
                    changes.push(format!(
                        "write outside the role's edit scope: {}",
                        path.display()
                    ));
                }
            }
        }
        if changes.is_empty() {
            return None;
        }
        if !undo.is_empty() {
            changes.push(format!("Review before undoing:\n{}", undo.join("\n")));
        }
        Some(format!(
            "{} role violation (observed during the call; concurrent changes may be involved):\n{}",
            role.name,
            changes.join("\n")
        ))
    }
}

const HOOK: &str = r#"#!/bin/sh
case "${0##*/}" in
  pre-push) action=push ;;
  pre-commit|pre-rebase) action=commit ;;
  *) exit 1 ;;
esac
case ",${ROOMIA_CAN-}," in
  *,"$action",*) exit 0 ;;
esac
printf 'roomia: role %s does not allow git %s\n' "${ROOMIA_ROLE-unknown}" "$action" >&2
exit 1
"#;

pub(crate) fn git_hooks(room: &Room, cmd: &mut Command, role: &super::Resolved) -> Result<PathBuf> {
    let directory = state::directory(&format!("hooks/{}", state::digest(HOOK.as_bytes())))?;
    state::external(&directory, room)?;
    let lock = File::open(&directory)?;
    lock.lock()?;
    let _guard = state::UnlockOnDrop(lock);
    for hook in ["pre-commit", "pre-push", "pre-rebase"] {
        let path = directory.join(hook);
        if !path.try_exists()? {
            atomic_write(&path, HOOK.as_bytes())?;
        }
        if fs::metadata(&path)?.permissions().mode() & 0o111 == 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
    }
    let count = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|count| *count < u32::MAX)
        .unwrap_or_default();
    let can = role
        .capabilities
        .can
        .iter()
        .map(|action| match action {
            Action::Edit => "edit",
            Action::Commit => "commit",
            Action::Push => "push",
        })
        .collect::<Vec<_>>()
        .join(",");
    cmd.env("ROOMIA_ROLE", &role.name)
        .env("ROOMIA_CAN", can)
        .env(
            "ROOMIA_DELEGATE",
            if role.capabilities.delegate { "1" } else { "0" },
        )
        .env(
            "ROOMIA_ROOM_WRITES",
            if role.capabilities.room_writes {
                "1"
            } else {
                "0"
            },
        )
        .env("GIT_CONFIG_COUNT", (count + 1).to_string())
        .env(format!("GIT_CONFIG_KEY_{count}"), "core.hooksPath")
        .env(format!("GIT_CONFIG_VALUE_{count}"), &directory);
    if !role.capabilities.can.contains(&Action::Push) {
        for key in [
            "SSH_AUTH_SOCK",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
        ] {
            cmd.env_remove(key);
        }
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{Access, Call, Workspace};

    fn git(path: &Path, args: &[&str]) -> Result<()> {
        let output = Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(path)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn role(room: &Room, rank: u32) -> Result<super::super::Resolved> {
        let capabilities = Capabilities::preset(rank);
        Ok(super::super::Resolved {
            name: if rank == 0 { "intern" } else { "senior" }.into(),
            trusted: true,
            protection: Protection::new(room, &["deploy/**".into()], &capabilities)?,
            capabilities,
        })
    }

    struct Job<'a> {
        before: Audit,
        call: Call<'a>,
        role: super::super::Resolved,
    }

    impl<'a> Job<'a> {
        fn start(room: &Room, workspace: &'a Workspace, id: &str, rank: u32) -> Result<Self> {
            let role = role(room, rank)?;
            let before = Audit::capture(&role.protection)?;
            let call = workspace.start(room, id)?;
            Ok(Self { before, call, role })
        }

        fn finish(self) -> Result<Option<String>> {
            let report = self.call.finish()?;
            let after = Audit::capture(&self.role.protection)?;
            Ok(self.before.violation(&after, &self.role, &report))
        }
    }

    fn repository() -> Result<(tempfile::TempDir, Room)> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        fs::create_dir(dir.path().join("deploy"))?;
        fs::write(dir.path().join("deploy/settings"), "before")?;
        git(dir.path(), &["init", "-q"])?;
        git(dir.path(), &["add", "-A"])?;
        git(dir.path(), &["commit", "-qm", "initial"])?;
        Ok((dir, room))
    }

    #[test]
    fn an_overlapping_job_is_not_blamed_for_a_peer_or_the_leader() -> Result<()> {
        let (dir, room) = repository()?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let intern = Job::start(&room, &workspace, "intern", 0)?;
        let senior = Job::start(&room, &workspace, "senior", 2)?;
        // Only the senior edits, including a protected file and a file outside deliverables.
        fs::write(dir.path().join("deploy/settings"), "after")?;
        fs::write(dir.path().join("lib.rs"), "")?;
        // The leader commits while both run.
        git(dir.path(), &["add", "-A"])?;
        git(dir.path(), &["commit", "-qm", "leader"])?;
        let blamed = intern.finish()?;
        assert!(blamed.is_none(), "{}", blamed.unwrap());
        assert!(senior.finish()?.is_none());
        Ok(())
    }

    #[test]
    fn a_leader_commit_is_never_blamed_on_the_only_running_job() -> Result<()> {
        let (dir, room) = repository()?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let intern = Job::start(&room, &workspace, "intern", 0)?;
        git(dir.path(), &["commit", "--allow-empty", "-qm", "leader"])?;
        git(dir.path(), &["branch", "leader-branch"])?;
        let blamed = intern.finish()?;
        assert!(blamed.is_none(), "{}", blamed.unwrap());
        Ok(())
    }

    #[test]
    fn a_job_that_writes_alone_is_still_blamed() -> Result<()> {
        let (dir, room) = repository()?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let intern = Job::start(&room, &workspace, "intern", 0)?;
        fs::write(dir.path().join("lib.rs"), "")?;
        fs::write(dir.path().join("deploy/settings"), "after")?;
        let blamed = intern.finish()?.context("expected a violation")?;
        assert!(blamed.contains("write outside the role's edit scope"));
        assert!(blamed.contains("lib.rs") && blamed.contains("protected path changed"));
        Ok(())
    }
}
