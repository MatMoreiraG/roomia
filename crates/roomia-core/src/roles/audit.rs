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

#[derive(Default, PartialEq)]
struct GitState {
    present: bool,
    head: Option<String>,
    branch: Option<String>,
    refs: BTreeMap<String, String>,
}

impl GitState {
    fn capture(workspace: &Path) -> Result<Self> {
        if git_output(workspace, ["rev-parse", "--git-dir"])?.is_none() {
            return Ok(Self::default());
        }
        let refs = git_output(
            workspace,
            ["for-each-ref", "--format=%(objectname) %(refname)"],
        )?
        .context("could not read workspace refs")?;
        Ok(Self {
            present: true,
            head: git_output(workspace, ["rev-parse", "--verify", "HEAD"])?,
            branch: git_output(workspace, ["symbolic-ref", "-q", "HEAD"])?,
            refs: refs
                .lines()
                .filter_map(|line| {
                    let (object, name) = line.split_once(' ')?;
                    Some((name.into(), object.into()))
                })
                .collect(),
        })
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

pub(crate) struct Audit {
    git: GitState,
    files: BTreeMap<PathBuf, (u32, String)>,
}

impl Audit {
    pub(crate) fn capture(protection: &Protection) -> Result<Self> {
        Ok(Self {
            git: GitState::capture(&protection.workspace)?,
            files: protection.hashes()?,
        })
    }

    pub(crate) fn violation(
        &self,
        after: &Self,
        role: &super::Resolved,
        changed_paths: Option<&crate::workspace_diff::Paths>,
    ) -> Option<String> {
        let capabilities = &role.capabilities;
        let git = format!(
            "git -C {}",
            shell_quote(&role.protection.workspace.to_string_lossy())
        );
        let commit = capabilities.can.contains(&Action::Commit);
        let push = capabilities.can.contains(&Action::Push);
        let mut changes = Vec::new();
        let mut undo = Vec::new();
        if !commit {
            if self.git.head != after.git.head {
                changes.push(format!(
                    "HEAD moved from {} to {}",
                    self.git.head.as_deref().unwrap_or("unborn"),
                    after.git.head.as_deref().unwrap_or("unborn")
                ));
            }
            if self.git.branch != after.git.branch {
                changes.push(format!(
                    "HEAD branch changed from {:?} to {:?}",
                    self.git.branch, after.git.branch
                ));
                if let Some(branch) = &self.git.branch {
                    undo.push(format!("{git} symbolic-ref HEAD {}", shell_quote(branch)));
                } else if let Some(head) = &self.git.head {
                    undo.push(format!("{git} update-ref --no-deref HEAD {head}"));
                }
            } else if self.git.branch.is_none()
                && self.git.head != after.git.head
                && let Some(head) = &self.git.head
            {
                undo.push(format!("{git} update-ref --no-deref HEAD {head}"));
            }
            if self.git.present != after.git.present {
                changes.push("Git repository metadata was created or removed".into());
            }
        }
        for name in self
            .git
            .refs
            .keys()
            .chain(after.git.refs.keys())
            .collect::<BTreeSet<_>>()
        {
            let before = self.git.refs.get(name);
            let after = after.git.refs.get(name);
            if before != after && (!commit || !push && name.starts_with("refs/remotes/")) {
                changes.push(format!(
                    "ref {name} changed from {} to {}",
                    before.map_or("absent", String::as_str),
                    after.map_or("absent", String::as_str)
                ));
                let name = shell_quote(name);
                undo.push(match (before, after) {
                    (Some(before), Some(after)) => {
                        format!("{git} update-ref {name} {before} {after}")
                    }
                    (Some(before), None) => format!("{git} update-ref {name} {before} ''"),
                    (None, Some(after)) => format!("{git} update-ref -d {name} {after}"),
                    (None, None) => unreachable!(),
                });
            }
        }
        for path in self
            .files
            .keys()
            .chain(after.files.keys())
            .collect::<BTreeSet<_>>()
        {
            if self.files.get(path) != after.files.get(path) {
                changes.push(format!("protected path changed: {}", path.display()));
                if let Ok(relative) = path.strip_prefix(&role.protection.workspace) {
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
        }
        let scope = capabilities.scope();
        if scope != EditScope::Workspace
            && let Some(paths) = changed_paths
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
