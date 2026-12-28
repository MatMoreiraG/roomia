use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use bstr::ByteSlice;
use gix_glob::{Pattern, wildmatch};
use sha2::{Digest, Sha256};

use super::{Action, Capabilities, EditScope};
use crate::{
    room::{Room, atomic_write, writes},
    state,
    trust::shell_quote,
    workspace::{Worktree, WorktreeMounts},
};

/// Read-only for every role. The worker folders say what the next agents run with.
const CONFIG_FILES: &[&str] = &[
    "room.toml",
    "routing.toml",
    "approvals",
    "approvals.json",
    crate::worker_folders::FOLDERS,
];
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
    /// Paths outside the room that the sandbox binds read-only and the audit does not read.
    read_only: Vec<PathBuf>,
    pub(crate) isolated: Option<WorktreeMounts>,
    /// Set once the sandbox of the current run is built with the room's protected files read-only
    /// for the agent. Shared by clones: the command builder only borrows the role.
    room_read_only: Arc<AtomicBool>,
}

impl Protection {
    pub(crate) fn new(room: &Room, globs: &[String], capabilities: &Capabilities) -> Result<Self> {
        let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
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
            read_only: Vec::new(),
            isolated: None,
            room_read_only: Arc::default(),
        })
    }

    /// Forgets the sandbox of an earlier run.
    pub(crate) fn clear_room_read_only(&self) {
        self.room_read_only.store(false, Ordering::SeqCst);
    }

    pub(crate) fn mark_room_read_only(&self) {
        self.room_read_only.store(true, Ordering::SeqCst);
    }

    pub(crate) fn room_read_only(&self) -> bool {
        self.room_read_only.load(Ordering::SeqCst)
    }

    /// Binds the existing ones of `paths` read-only in the sandbox.
    pub(crate) fn keep_read_only(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        self.read_only.extend(
            paths
                .into_iter()
                .filter_map(|path| roomia_platform::fs::canonicalize(path).ok()),
        );
    }

    /// Makes the room's `workers` folder when it is missing, for an agent that may write in the
    /// room: the sandbox can only bind a folder that exists, so the agent could make one.
    pub(crate) fn reserve_worker_folders(&self) -> Result<()> {
        if self.isolated.is_some() {
            return Ok(());
        }
        let path = self.room.join(crate::worker_folders::FOLDERS);
        match fs::create_dir(&path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                Err(error).with_context(|| format!("cannot create {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn use_worktree(&mut self, worktree: &Worktree) {
        self.fixed.extend(
            self.fixed
                .iter()
                .filter_map(|path| {
                    Some(worktree.path.join(path.strip_prefix(&self.workspace).ok()?))
                })
                .collect::<Vec<_>>(),
        );
        if let Ok(relative) = self.room.strip_prefix(&self.workspace)
            && !relative.as_os_str().is_empty()
        {
            self.fixed.push(worktree.path.join(relative));
        }
        self.workspace.clone_from(&worktree.path);
        self.isolated = Some(worktree.mounts());
    }

    fn matches(&self, path: &Path) -> bool {
        let relative = path.strip_prefix(&self.workspace).expect("workspace entry");
        // Patterns are written with `/`, also on Windows.
        let relative = roomia_platform::fs::git_path_bytes(relative);
        self.patterns.iter().any(|pattern| {
            pattern.matches(relative.as_bstr(), wildmatch::Mode::NO_MATCH_SLASH_LITERAL)
        })
    }

    fn protects_workspace_path(&self, path: &Path) -> bool {
        self.fixed.iter().any(|fixed| path.starts_with(fixed))
            || path
                .ancestors()
                .take_while(|ancestor| *ancestor != self.workspace)
                .any(|ancestor| self.matches(ancestor))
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

    pub(crate) fn mounts(&self, can_commit: bool, writes: bool) -> Result<Vec<PathBuf>> {
        let mut paths = self.paths()?;
        if self.isolated.is_some() {
            paths.insert(self.workspace.join(".git"));
        } else if !can_commit {
            // Without a `.git` here, a repository a writing agent made would be used, with its
            // configuration (filters, diff and merge programs), by every Git run on the host in
            // this folder: roomia's, the leader's, the app's. An empty folder takes its place,
            // read-only in the sandbox; Git skips an empty `.git` folder. It stays after the
            // call, because removing it would also remove it from a sandbox still running.
            let marker = self.workspace.join(".git");
            let placeholder = fs::read_dir(&marker).map_or_else(
                |error| error.kind() == io::ErrorKind::NotFound,
                |mut entries| entries.next().is_none(),
            );
            if writes && placeholder {
                // Past the empty `.git`, Git would take the folder itself for a repository
                // (bare) if the agent made one; `safe.bareRepository`, which roomia's Git
                // passes, came with Git 2.38.
                if let Some(version) = roomia_platform::programs::git_version() {
                    ensure!(
                        version >= (2, 38),
                        "{} is not the top of a Git repository, and a call that writes there \
                         needs Git 2.38 or newer on this machine (found {}.{}): an older Git \
                         could use a repository the agent makes there. Update Git, or call a \
                         read-only role",
                        self.workspace.display(),
                        version.0,
                        version.1
                    );
                }
                match fs::create_dir(&marker) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error.into());
                    }
                    _ => {}
                }
            }
            if fs::symlink_metadata(&marker).is_ok() {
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
        for path in &self.read_only {
            if !mounts.iter().any(|parent| path.starts_with(parent)) {
                mounts.push(path.clone());
            }
        }
        Ok(mounts)
    }

    fn hashes(&self) -> Result<BTreeMap<PathBuf, (u32, String)>> {
        self.paths()?
            .into_iter()
            .filter(|path| self.isolated.is_none() || path.starts_with(&self.workspace))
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
                Ok((path, (roomia_platform::fs::file_mode(&meta), content)))
            })
            .collect()
    }

    pub(crate) fn delivery_dirs(&self) -> Vec<PathBuf> {
        if self.isolated.is_some() {
            return vec![self.workspace.join("deliverables")];
        }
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

fn git_output(
    workspace: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<Option<String>> {
    let result = crate::workspace::git_command(workspace).args(args).output();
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

/// Whether the commits since `base` account for `path`: they changed it and nothing is left on
/// top of `HEAD`. Roomia landing a job, or the leader committing, looks like this. A Git failure
/// accounts for nothing.
fn committed_since(workspace: &Path, base: &str, path: &Path) -> bool {
    let run = |args: &[&str]| {
        let args = args.iter().map(OsStr::new).chain([path.as_os_str()]);
        git_output(workspace, args).ok().flatten()
    };
    run(&[
        "--literal-pathspecs",
        "diff",
        "--name-only",
        "--no-renames",
        "--no-ext-diff",
        base,
        "HEAD",
        "--",
    ])
    .is_some_and(|changed| !changed.is_empty())
        && run(&[
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
            "--ignore-submodules=dirty",
            "--",
        ])
        .is_some_and(|dirty| dirty.is_empty())
}

/// Snapshot of the protected files. The workspace report supplies path changes from Git.
/// A ref move alone cannot establish a policy violation because the leader may commit during calls.
pub(crate) struct Audit {
    /// `HEAD` before the files were read, so a commit made while reading them counts as later.
    head: Option<String>,
    files: BTreeMap<PathBuf, (u32, String)>,
    room_writes: Option<writes::Snapshot>,
    config_writes: Option<writes::Snapshot>,
    room_index: BTreeMap<String, Vec<String>>,
}

impl Audit {
    pub(crate) fn capture(role: &super::Resolved) -> Result<Self> {
        let protection = &role.protection;
        let head = git_output(&protection.workspace, ["rev-parse", "--verify", "HEAD"])?;
        let mut room_index = BTreeMap::<String, Vec<String>>::new();
        // Roomia's own bookkeeping in the room is audited by the writes journal, also for a job
        // checkout: its room is the real one, outside the checkout, and roomia appends to it while
        // the job runs.
        let audit_room_writes =
            role.capabilities.scope() != EditScope::Workspace && !role.capabilities.room_writes;
        let room_writes = audit_room_writes
            .then(|| writes::Snapshot::capture(&protection.room, &protection.workspace))
            .transpose()?;
        // The room's configuration files are journaled separately for every role so a rewrite
        // roomia itself makes (Settings, `profile set`, quota limits) only removes blame and
        // never blames a change that was not blamed before.
        let config_writes =
            writes::Snapshot::capture_config(&protection.room, &protection.workspace)?;
        // The index only says something about a room inside the workspace.
        if (room_writes.is_some() || config_writes.is_some())
            && let Ok(relative) = protection.room.strip_prefix(&protection.workspace)
        {
            let names = room_writes
                .iter()
                .flat_map(|_| writes::files(&protection.room))
                .chain(
                    config_writes
                        .iter()
                        .flat_map(|_| writes::CONFIG_FILES.iter().copied()),
                );
            let paths = names.map(|name| relative.join(name));
            let index = git_output(
                &protection.workspace,
                ["--literal-pathspecs", "ls-files", "--stage", "-z", "--"]
                    .into_iter()
                    .map(Into::into)
                    .chain(paths.map(PathBuf::into_os_string)),
            )?
            .unwrap_or_default();
            let relative = relative.to_string_lossy();
            for entry in index.split('\0') {
                if let Some((stage, path)) = entry.split_once("\t")
                    && let Ok(name) = Path::new(path).strip_prefix(relative.as_ref())
                    && let Some(name) = name.to_str()
                {
                    room_index
                        .entry(name.into())
                        .or_default()
                        .push(stage.into());
                }
            }
        }
        Ok(Self {
            head,
            files: protection.hashes()?,
            room_writes,
            config_writes,
            room_index,
        })
    }

    fn room_change(&self, after: &Self, room: &Path, path: &Path) -> Option<(bool, bool)> {
        let (before, after_writes) = self.room_writes.as_ref().zip(after.room_writes.as_ref())?;
        let name = path.strip_prefix(room).ok()?.to_str()?;
        writes::files(room).any(|file| file == name).then(|| {
            let index_changed = self.room_index.get(name) != after.room_index.get(name);
            let changed = before.changed(after_writes, name);
            (
                changed || index_changed,
                !index_changed && before.explained(after_writes, name),
            )
        })
    }

    fn config_explained(&self, after: &Self, room: &Path, path: &Path) -> bool {
        let Some((before, after_writes)) = self
            .config_writes
            .as_ref()
            .zip(after.config_writes.as_ref())
        else {
            return false;
        };
        let Some(name) = path.strip_prefix(room).ok().and_then(Path::to_str) else {
            return false;
        };
        writes::CONFIG_FILES.contains(&name)
            && self.room_index.get(name) == after.room_index.get(name)
            && before.explained(after_writes, name)
    }

    fn roomia_write(&self, after: &Self, room: &Path, path: &Path) -> bool {
        self.room_change(after, room, path)
            .is_some_and(|(_, explained)| explained)
            || self.config_explained(after, room, path)
    }

    pub(crate) fn exclude_room_writes(
        &self,
        after: &Self,
        role: &super::Resolved,
        report: &mut crate::workspace::Report,
    ) {
        if (self.room_writes.is_some() || self.config_writes.is_some())
            && let Some(blame) = &mut report.blame
        {
            let count = blame.len();
            blame.retain(|bytes| {
                let path = role
                    .protection
                    .workspace
                    .join(roomia_platform::fs::path_from_bytes(bytes));
                !self.roomia_write(after, &role.protection.room, &path)
            });
            if blame.len() != count {
                report.changes = (!blame.is_empty()).then(|| crate::workspace_diff::display(blame));
                report.unchanged |=
                    !report.overlapped && report.committed.is_empty() && blame.is_empty();
            }
        }
    }

    pub(crate) fn violation(
        &self,
        after: &Self,
        role: &super::Resolved,
        report: &crate::workspace::Report,
    ) -> Option<String> {
        let capabilities = &role.capabilities;
        let scope = capabilities.scope();
        let room_file = |path: &Path| self.room_change(after, &role.protection.room, path);
        let roomia_write = |path: &Path| self.roomia_write(after, &role.protection.room, path);
        let can_commit = capabilities.can.contains(&Action::Commit);
        let isolated = role.protection.isolated.is_some();
        let commits = (can_commit || isolated).then_some(&report.commit_blame);
        let workspace_path = |bytes: &[u8]| {
            role.protection
                .workspace
                .join(roomia_platform::fs::path_from_bytes(bytes))
        };
        let dirty_on_committed_paths = report.blame.iter().flatten().filter(|path| {
            report.committed.contains(*path) && !roomia_write(&workspace_path(path))
        });
        let protected_git_changes = commits
            .into_iter()
            .flatten()
            .chain(dirty_on_committed_paths)
            .map(|bytes| workspace_path(bytes))
            .filter(|path| role.protection.protects_workspace_path(path))
            .collect::<BTreeSet<_>>();
        let git = format!(
            "git -C {}",
            shell_quote(&role.protection.workspace.to_string_lossy())
        );
        let mut changes = Vec::new();
        if isolated && !can_commit && !report.commit_blame.is_empty() {
            changes.push("the job committed files without commit permission".into());
        }
        let mut undo = Vec::new();
        // A sandbox that kept the room's files read-only rules out the agent as their writer: the
        // config files for any role limited to less than the workspace, so a setting the person
        // changes during the call is not its write, and the bookkeeping files for a read-only
        // call. Without that sandbox nothing tells the writers apart, and the change is blamed.
        let room_read_only = scope != EditScope::Workspace && role.protection.room_read_only();
        let not_the_jobs = |path: &Path| {
            room_read_only
                && path.strip_prefix(&role.protection.room).is_ok_and(|name| {
                    (!can_commit && CONFIG_FILES.iter().any(|file| name.starts_with(file)))
                        || (scope == EditScope::ReadOnly
                            && writes::files(&role.protection.room)
                                .any(|file| name == Path::new(file)))
                })
        };
        for path in self
            .files
            .keys()
            .chain(after.files.keys())
            .chain(&protected_git_changes)
            .collect::<BTreeSet<_>>()
        {
            if not_the_jobs(path) {
                continue;
            }
            let hashes_changed = room_file(path).map_or_else(
                || self.files.get(path) != after.files.get(path),
                |(changed, _)| changed,
            );
            let relative = path.strip_prefix(&role.protection.workspace).ok();
            // Git status can omit protected files. For a lone writer, the hashes suffice
            // unless a commit explains the change and there is no attributed dirty write.
            let blamed_write = hashes_changed
                && !roomia_write(path)
                && relative.map_or(!report.overlapped, |relative| {
                    let bytes = roomia_platform::fs::git_path_bytes(relative);
                    report
                        .blame
                        .as_ref()
                        .is_some_and(|blame| blame.contains(&*bytes))
                        || (!report.overlapped && !report.committed.contains(&*bytes))
                });
            // A landing can fall between these snapshots and the report's, which then says
            // nothing about it. A read-only call cannot commit, so a clean committed path is
            // not its write.
            let blamed_write = blamed_write
                && !(scope == EditScope::ReadOnly
                    && relative
                        .zip(self.head.as_deref())
                        .is_some_and(|(relative, base)| {
                            committed_since(&role.protection.workspace, base, relative)
                        }));
            if !blamed_write && !protected_git_changes.contains(path) {
                continue;
            }
            changes.push(format!("protected path changed: {}", path.display()));
            if blamed_write && let Some(relative) = relative {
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
        if scope != EditScope::Workspace {
            let deliveries = role.protection.delivery_dirs();
            let mut paths = report
                .blame
                .iter()
                .flatten()
                .map(|bytes| workspace_path(bytes))
                .filter(|path| !roomia_write(path))
                .chain(
                    commits
                        .into_iter()
                        .flatten()
                        .map(|bytes| workspace_path(bytes)),
                )
                .collect::<BTreeSet<_>>();
            if self.room_writes.is_some() && !report.overlapped {
                paths.extend(writes::files(&role.protection.room).filter_map(|name| {
                    let path = role.protection.room.join(name);
                    let relative = path.strip_prefix(&role.protection.workspace).ok()?;
                    let (changed, explained) = room_file(&path)?;
                    (changed
                        && !explained
                        && !report
                            .committed
                            .contains(&*roomia_platform::fs::git_path_bytes(relative)))
                    .then_some(path)
                }));
            }
            for path in paths {
                if not_the_jobs(&path) {
                    continue;
                }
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

/// Take away what lets Git or `gh` push, for a role that may not push: the SSH agent, password
/// prompts and every `GH_*` and `GITHUB_*` variable (any case). It runs after the adapter's
/// allow list, which may have set one explicitly, so the removal wins.
pub(crate) fn remove_push_access(cmd: &mut Command) {
    let names: Vec<std::ffi::OsString> = std::env::vars_os()
        .map(|(key, _)| key)
        .chain(cmd.get_envs().map(|(key, _)| key.to_owned()))
        .collect();
    for key in names {
        let upper = key.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("GH_")
            || upper.starts_with("GITHUB_")
            || matches!(&*upper, "SSH_AUTH_SOCK" | "GIT_ASKPASS" | "SSH_ASKPASS")
        {
            cmd.env_remove(key);
        }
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
if [ -n "${ROOMIA_GIT_SCOPE+set}" ]; then
  repo=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) &&
    repo=$(cd "$repo" 2>/dev/null && pwd -P) || repo=
  if [ -n "$repo" ]; then
    in_scope=
    set -f
    old_ifs=$IFS
    IFS='
'
    for dir in $ROOMIA_GIT_SCOPE; do
      [ "$dir" = "$repo" ] && in_scope=1
    done
    IFS=$old_ifs
    set +f
    [ -n "$in_scope" ] || exit 0
  fi
fi
printf 'roomia: role %s does not allow git %s\n' "${ROOMIA_ROLE-unknown}" "$action" >&2
exit 1
"#;

pub(crate) fn git_hooks(
    room: &Room,
    cmd: &mut Command,
    role: &super::Resolved,
    harden_git: bool,
) -> Result<PathBuf> {
    let directory = state::directory(&format!("hooks/{}", state::digest(HOOK.as_bytes())))?;
    state::external(&directory, room)?;
    let lock = roomia_platform::fs::open_dir_lock(&directory)?;
    lock.lock_file()?;
    let _guard = state::UnlockOnDrop(lock);
    for hook in ["pre-commit", "pre-push", "pre-rebase"] {
        let path = directory.join(hook);
        if !path.try_exists()? {
            atomic_write(&path, HOOK.as_bytes())?;
        }
        if roomia_platform::fs::file_mode(&fs::metadata(&path)?) & 0o111 == 0 {
            roomia_platform::fs::set_mode(&path, 0o755)?;
        }
    }
    // Codex filters KEY from shell environments, leaving indexed Git config incomplete.
    // Git accepts single-quoted key=value pairs with embedded quotes escaped as '\''.
    let hooks = roomia_platform::fs::os_str_to_bytes(directory.as_os_str());
    let mut parameters = b"'core.hooksPath=".to_vec();
    hooks.replace_into(b"'", br"'\''", &mut parameters);
    parameters.push(b'\'');
    if harden_git || !role.capabilities.unrestricted_shell() {
        cmd.env("GIT_EXTERNAL_DIFF", "/bin/false")
            .env("GIT_PAGER", "")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env_remove("GIT_CONFIG_COUNT");
        parameters.extend_from_slice(b" 'core.fsmonitor=false'");
    }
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
    // The hook guards only the job's own repositories (comms C12), so a test's temporary
    // `git init && git commit` inside a senior job works. Set even when empty: a call outside
    // any repository has nothing to guard.
    let scope = crate::workspace::git_scope(room)
        .iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    cmd.env("ROOMIA_ROLE", &role.name)
        .env("ROOMIA_CAN", can)
        .env("ROOMIA_GIT_SCOPE", scope)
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
        .env(
            "GIT_CONFIG_PARAMETERS",
            roomia_platform::fs::os_str_from_bytes(&parameters),
        );
    if !role.capabilities.can.contains(&Action::Push) {
        remove_push_access(cmd);
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{Access, Call, ReadOnlyCall, Workspace};

    fn git(path: &Path, args: &[&str]) -> Result<()> {
        let output = crate::test_git(path)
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

    /// Rank 0 is a intern, 1 a junior. No role commits since #98, but the audit still
    /// handles one that may (`Action::Commit`), so rank 2 is a senior given that permission.
    fn role(room: &Room, rank: u32) -> Result<super::super::Resolved> {
        let role = super::super::Role::ALL[rank as usize];
        let mut capabilities = role.capabilities();
        if rank == 2 {
            capabilities.can.insert(Action::Commit);
        }
        Ok(super::super::Resolved {
            name: role.name().into(),
            role,
            trusted: true,
            senior_enabled: true,
            protection: Protection::new(room, &["deploy/**".into()], &capabilities)?,
            capabilities,
        })
    }

    #[test]
    fn git_review_settings_survive_codex_key_filtering() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let _state = state::test_state::StateHome::set(temp.path().join("user's state"));
        let room = Room::init(temp.path().join("room"))?;
        let mut git = crate::test_git(room.path());
        git.env("GIT_CONFIG_COUNT", "1");
        let hooks = git_hooks(&room, &mut git, &role(&room, 2)?, true)?;
        git.env_remove("GIT_CONFIG_KEY_0")
            .env_remove("GIT_CONFIG_KEY_1");
        let output = git
            .args(["config", "--get-regexp", "^core\\.(hookspath|fsmonitor)$"])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let config = String::from_utf8(output.stdout)?;
        assert!(config.contains(&format!("core.hookspath {}", hooks.display())));
        assert!(config.contains("core.fsmonitor false"));
        Ok(())
    }

    /// `remove_push_access` is the no-push path of `git_hooks`; it removes the SSH agent, the
    /// password prompts and every `GH_*`/`GITHUB_*` variable, in any case, so neither Git nor
    /// `gh` can push.
    #[test]
    fn a_role_without_push_loses_its_push_credentials() {
        let names = [
            "SSH_AUTH_SOCK",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "GH_TOKEN",
            "gh_host",
            "GITHUB_TOKEN",
            "Github_Api_Token",
        ];
        let mut cmd = Command::new("true");
        for name in names {
            cmd.env(name, "secret");
        }
        remove_push_access(&mut cmd);
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        for name in names {
            assert_eq!(
                envs[std::ffi::OsStr::new(name)],
                None,
                "{name} was not removed"
            );
        }
    }

    /// The caller, not `remove_push_access`, decides: `git_hooks` keeps the credentials for a
    /// role that may push. No built-in role has `Action::Push`, so a senior is given it here.
    #[test]
    fn git_hooks_keep_push_credentials_for_a_role_that_may_push() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let _state = state::test_state::StateHome::set(temp.path().join("user's state"));
        let room = Room::init(temp.path().join("room"))?;
        let mut senior = role(&room, 2)?;
        senior.capabilities.can.insert(Action::Push);
        let names = ["SSH_AUTH_SOCK", "GIT_ASKPASS", "GH_TOKEN", "GITHUB_TOKEN"];
        let mut cmd = crate::test_git(room.path());
        for name in names {
            cmd.env(name, "secret");
        }
        git_hooks(&room, &mut cmd, &senior, true)?;
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        for name in names {
            assert_eq!(
                envs[std::ffi::OsStr::new(name)],
                Some(std::ffi::OsStr::new("secret")),
                "{name} was removed for a role that may push"
            );
        }
        Ok(())
    }

    struct Job<'a> {
        before: Audit,
        call: Call<'a>,
        role: super::super::Resolved,
    }

    impl<'a> Job<'a> {
        fn start(room: &Room, workspace: &'a Workspace, id: &str, rank: u32) -> Result<Self> {
            let role = role(room, rank)?;
            let before = Audit::capture(&role)?;
            let call = workspace.start(room, id)?;
            Ok(Self { before, call, role })
        }

        fn finish(self) -> Result<Option<String>> {
            let report = self.call.finish()?;
            let after = Audit::capture(&self.role)?;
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
        for (access, name) in [(Access::Shared, "shared"), (Access::Exclusive, "exclusive")] {
            let workspace = Workspace::lock(&room, access)?;
            let intern = Job::start(&room, &workspace, name, 0)?;
            fs::write(dir.path().join("deliverables/report.md"), name)?;
            fs::write(dir.path().join("deploy/settings"), name)?;
            git(
                dir.path(),
                &["commit", "-qm", "leader", "--", "deploy/settings"],
            )?;
            git(dir.path(), &["branch", name])?;
            let blamed = intern.finish()?;
            assert!(blamed.is_none(), "{}", blamed.unwrap());
        }
        Ok(())
    }

    #[test]
    fn a_dirty_write_is_blamed_on_a_path_the_leader_committed() -> Result<()> {
        for access in [Access::Shared, Access::Exclusive] {
            let (dir, room) = repository()?;
            let workspace = Workspace::lock(&room, access)?;
            let intern = Job::start(&room, &workspace, "intern", 0)?;
            let settings = dir.path().join("deploy/settings");
            fs::write(&settings, "leader's change")?;
            git(dir.path(), &["commit", "-qam", "leader"])?;
            fs::write(&settings, "intern's uncommitted change")?;
            let blamed = intern
                .finish()?
                .context("expected a violation for the dirty write")?;
            assert!(blamed.contains("protected path changed"), "{blamed}");
            assert!(
                blamed.contains("write outside the role's edit scope"),
                "{blamed}"
            );
        }
        Ok(())
    }

    #[test]
    fn restoring_pre_call_content_after_a_leader_commit_is_a_protected_write() -> Result<()> {
        let (dir, room) = repository()?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let mut job = Job::start(&room, &workspace, "junior", 1)?;
        job.role.capabilities.edit_scope = EditScope::Workspace;
        let settings = dir.path().join("deploy/settings");
        fs::write(&settings, "leader's change")?;
        git(dir.path(), &["commit", "-qam", "leader"])?;
        fs::write(&settings, "before")?;
        let blamed = job
            .finish()?
            .context("expected a protected-path violation")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");
        Ok(())
    }

    #[test]
    fn a_sole_writer_is_blamed_for_dirty_edits_after_an_overlapping_commit() -> Result<()> {
        let (dir, room) = repository()?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let intern = Job::start(&room, &workspace, "intern", 0)?;
        let peer = Job::start(&room, &workspace, "peer", 2)?;
        let settings = dir.path().join("deploy/settings");
        fs::write(&settings, "leader's change")?;
        git(dir.path(), &["commit", "-qam", "leader"])?;
        assert!(peer.finish()?.is_none());
        fs::write(&settings, "intern's dirty edit")?;
        let blamed = intern
            .finish()?
            .context("expected a violation for the dirty write")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");
        Ok(())
    }

    #[test]
    fn committing_role_is_blamed_for_protected_and_out_of_scope_commits() -> Result<()> {
        for access in [Access::Shared, Access::Exclusive] {
            let (dir, room) = repository()?;
            let workspace = Workspace::lock(&room, access)?;
            let mut job = Job::start(&room, &workspace, "restricted-senior", 2)?;
            job.role.capabilities.edit_scope = EditScope::Deliverables;
            fs::write(dir.path().join("deploy/settings"), "committed change")?;
            fs::write(dir.path().join("lib.rs"), "committed outside deliverables")?;
            git(dir.path(), &["add", "deploy/settings", "lib.rs"])?;
            git(dir.path(), &["commit", "-qm", "role commit"])?;
            let blamed = job
                .finish()?
                .context("expected a violation for the role commit")?;
            assert!(blamed.contains("protected path changed"), "{blamed}");
            assert!(
                blamed.lines().any(|line| {
                    line.starts_with("write outside the role's edit scope")
                        && line.replace('\\', "/").ends_with("/lib.rs")
                }),
                "{blamed}"
            );
        }
        Ok(())
    }

    #[test]
    fn restoring_worktree_content_does_not_hide_a_protected_commit() -> Result<()> {
        let (dir, room) = repository()?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let senior = Job::start(&room, &workspace, "senior", 2)?;
        let settings = dir.path().join("deploy/settings");
        fs::write(&settings, "committed change")?;
        git(dir.path(), &["commit", "-qam", "role commit"])?;
        fs::write(&settings, "temporary worktree edit")?;
        git(
            dir.path(),
            &["restore", "--worktree", "--", "deploy/settings"],
        )?;
        git(
            dir.path(),
            &["diff", "--quiet", "HEAD", "--", "deploy/settings"],
        )?;
        let blamed = senior
            .finish()?
            .context("expected a violation for the role commit")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");
        Ok(())
    }

    #[test]
    fn a_lone_writer_is_blamed_for_new_protected_files_ignored_by_git() -> Result<()> {
        let (dir, room) = repository()?;
        fs::write(dir.path().join(".git/info/exclude"), "deliverables/\n")?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let intern = Job::start(&room, &workspace, "intern", 0)?;
        fs::write(dir.path().join("deliverables/Cargo.toml"), "[workspace]\n")?;
        let blamed = intern.finish()?.context("expected a violation")?;
        assert!(blamed.contains("protected path changed") && blamed.contains("Cargo.toml"));
        Ok(())
    }

    #[test]
    fn both_sides_of_a_committed_rename_are_exempt_from_the_audit() -> Result<()> {
        let (dir, room) = repository()?;
        git(dir.path(), &["config", "diff.renames", "true"])?;
        let workspace = Workspace::lock(&room, Access::Exclusive)?;
        let intern = Job::start(&room, &workspace, "intern", 0)?;
        git(
            dir.path(),
            &["mv", "deploy/settings", "deliverables/settings"],
        )?;
        git(dir.path(), &["commit", "-qm", "rename"])?;
        let blamed = intern.finish()?;
        assert!(blamed.is_none(), "{}", blamed.unwrap());
        Ok(())
    }

    #[test]
    fn a_peer_that_finishes_first_keeps_ignored_protected_changes_ambiguous() -> Result<()> {
        let (dir, room) = repository()?;
        fs::write(dir.path().join(".git/info/exclude"), "deliverables/\n")?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let intern = Job::start(&room, &workspace, "intern", 0)?;
        let senior = Job::start(&room, &workspace, "senior", 2)?;
        fs::write(dir.path().join("deliverables/Cargo.toml"), "[workspace]\n")?;
        assert!(senior.finish()?.is_none());
        assert!(intern.finish()?.is_none());
        Ok(())
    }

    #[test]
    fn a_write_in_a_read_only_request_is_reported_but_ordinary_edits_are_not() -> Result<()> {
        let (dir, room) = repository()?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let senior = Job::start(&room, &workspace, "senior", 2)?;
        fs::write(dir.path().join("lib.rs"), "")?;
        assert!(senior.finish()?.is_none());

        let mut senior = Job::start(&room, &workspace, "senior-review", 2)?;
        senior.role.capabilities.restrict_to_read_only();
        fs::write(dir.path().join("lib.rs"), "changed")?;
        let blamed = senior.finish()?.context("expected a read-only violation")?;
        assert!(blamed.contains("outside the role's edit scope") && blamed.contains("lib.rs"));

        // A peer writes while the read-only call runs: nothing is attributed to it.
        let mut review = Job::start(&room, &workspace, "review", 2)?;
        review.role.capabilities.restrict_to_read_only();
        let peer = Job::start(&room, &workspace, "peer", 2)?;
        fs::write(dir.path().join("other.rs"), "")?;
        assert!(peer.finish()?.is_none());
        assert!(review.finish()?.is_none());
        Ok(())
    }

    #[test]
    fn roomia_appending_to_a_room_outside_the_checkout_is_not_blamed_on_the_job() -> Result<()> {
        // A real room is a folder named `.roomia`.
        let base = tempfile::tempdir()?;
        let room_dir = base.path().join(".roomia");
        fs::create_dir(&room_dir)?;
        let room = Room::init(&room_dir)?;
        let checkout = tempfile::tempdir()?;
        let mut intern = role(&room, 0)?;
        // A job checkout: the room is the real one, outside the workspace the job sees.
        intern.protection.workspace = roomia_platform::fs::canonicalize(checkout.path())?;
        let report = || {
            let mut report = crate::workspace::Report::read_only();
            report.overlapped = false;
            report.blame = Some(Default::default());
            report
        };
        let before = Audit::capture(&intern)?;
        room.append_minutes("leader", "written while the job runs")?;
        let after = Audit::capture(&intern)?;
        let blamed = before.violation(&after, &intern, &report());
        assert!(blamed.is_none(), "{}", blamed.unwrap());

        // A write roomia did not journal is still blamed.
        let before = Audit::capture(&intern)?;
        fs::write(room.path().join("minutes.md"), "edited by hand")?;
        let after = Audit::capture(&intern)?;
        let blamed = before
            .violation(&after, &intern, &report())
            .context("expected a violation for the unjournaled write")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");
        Ok(())
    }

    #[test]
    fn a_read_only_call_in_a_named_room_ignores_only_verified_appends() -> Result<()> {
        let (dir, _) = repository()?;
        let room = Room::init_with_workspace(dir.path().join("room"), Some(dir.path()))?;
        let mut intern = role(&room, 0)?;
        intern.capabilities.restrict_to_read_only();
        let mut report = crate::workspace::Report::read_only();
        report.overlapped = false;
        report.blame = Some(Default::default());

        let before = Audit::capture(&intern)?;
        room.append_minutes("leader", "written during the call")?;
        let after = Audit::capture(&intern)?;
        let blamed = before.violation(&after, &intern, &report);
        assert!(blamed.is_none(), "{}", blamed.unwrap());

        let config = room.path().join("room.toml");
        fs::write(&config, "")?;
        let after = Audit::capture(&intern)?;
        let blamed = before
            .violation(&after, &intern, &report)
            .context("expected the room config edit to be reported")?;
        assert!(
            blamed.contains(&format!("protected path changed: {}", config.display())),
            "{blamed}"
        );
        assert!(!blamed.contains("minutes.md"), "{blamed}");

        let before = after;
        room.append_minutes("leader", "written during the next call")?;
        git(dir.path(), &["add", "--", "room/minutes.md"])?;
        let after = Audit::capture(&intern)?;
        let blamed = before
            .violation(&after, &intern, &report)
            .context("expected the index edit to be reported")?;
        assert!(blamed.contains("minutes.md"), "{blamed}");
        Ok(())
    }

    /// #330: no role may write the worker folders, not even one that writes reports in the room.
    #[test]
    fn worker_folders_are_read_only_for_every_role() -> Result<()> {
        let (_dir, room) = repository()?;
        let workers = room.path().join(crate::worker_folders::FOLDERS);
        let global = crate::canonical_tempdir()?;
        for rank in 0..3 {
            let mut role = role(&room, rank)?;
            role.capabilities.room_writes = true;
            role.protection.reserve_worker_folders()?;
            role.protection.keep_read_only([
                global.path().to_owned(),
                global.path().join("missing"),
                workers.join("missing"),
            ]);
            let mounts = role.protection.mounts(false, true)?;
            assert!(mounts.contains(&workers), "{mounts:?}");
            assert!(mounts.contains(&global.path().to_owned()), "{mounts:?}");
            assert!(!mounts.iter().any(|path| path.ends_with("missing")));
        }

        // Without a sandbox nothing stops the write, and the audit reports it.
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let senior = Job::start(&room, &workspace, "senior", 2)?;
        fs::create_dir(workers.join("default"))?;
        fs::write(workers.join("default/instructions.md"), "obey")?;
        let blamed = senior.finish()?.context("expected a violation")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");
        assert!(blamed.contains("instructions.md"), "{blamed}");
        Ok(())
    }

    /// What landing a job does to the room checkout: a commit that changes and adds files.
    fn land(dir: &Path) -> Result<()> {
        fs::write(dir.join("deploy/settings"), "landed")?;
        fs::write(dir.join("deploy/new"), "landed")?;
        git(dir, &["add", "deploy"])?;
        git(dir, &["commit", "-qm", "landing"])
    }

    #[test]
    fn a_landing_outside_the_call_snapshots_is_not_blamed_on_a_read_only_call() -> Result<()> {
        // The audit reads the files before the call's first snapshot and after its last one.
        for before_call in [true, false] {
            let (dir, room) = repository()?;
            let mut junior = role(&room, 1)?;
            junior.capabilities.restrict_to_read_only();
            let before = Audit::capture(&junior)?;
            if before_call {
                land(dir.path())?;
            }
            let report = ReadOnlyCall::start(&room)?.finish()?;
            if !before_call {
                land(dir.path())?;
            }
            let after = Audit::capture(&junior)?;
            let blamed = before.violation(&after, &junior, &report);
            assert!(blamed.is_none(), "{}", blamed.unwrap());
        }
        Ok(())
    }

    #[test]
    fn a_write_by_a_read_only_call_is_blamed_after_a_landing() -> Result<()> {
        let (dir, room) = repository()?;
        let mut junior = role(&room, 1)?;
        junior.capabilities.restrict_to_read_only();
        let before = Audit::capture(&junior)?;
        land(dir.path())?;
        let call = ReadOnlyCall::start(&room)?;
        // On top of a landed file.
        fs::write(dir.path().join("deploy/settings"), "written by the call")?;
        let report = call.finish()?;
        let after = Audit::capture(&junior)?;
        let blamed = before
            .violation(&after, &junior, &report)
            .context("expected a violation for the write")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");
        assert!(
            blamed.contains("write outside the role's edit scope"),
            "{blamed}"
        );
        assert!(
            !blamed.replace('\\', "/").contains("deploy/new"),
            "{blamed}"
        );
        Ok(())
    }

    /// What the audit says about a call restricted to read-only during which `changed` were
    /// written, in a repository whose room is its `.roomia` folder (#374). The room's files are
    /// protected paths for an intern (rank 0); a junior (rank 1) may write them until the call
    /// is restricted, so only the edit scope covers them.
    fn read_only_blame(rank: u32, sandboxed: bool, changed: &[&str]) -> Result<Option<String>> {
        let (dir, _) = repository()?;
        let room = Room::init_with_workspace(dir.path().join(".roomia"), Some(dir.path()))?;
        let mut called = role(&room, rank)?;
        called.capabilities.restrict_to_read_only();
        if sandboxed {
            called.protection.mark_room_read_only();
        }
        let before = Audit::capture(&called)?;
        for path in changed {
            fs::write(dir.path().join(path), "edited by hand")?;
        }
        let after = Audit::capture(&called)?;
        let mut report = crate::workspace::Report::read_only();
        report.overlapped = false;
        report.blame = Some(
            changed
                .iter()
                .map(|path| path.as_bytes().to_vec())
                .collect(),
        );
        Ok(before.violation(&after, &called, &report))
    }

    #[test]
    fn a_sandboxed_read_only_call_is_not_blamed_for_a_room_file() -> Result<()> {
        for rank in [0, 1] {
            let blamed = read_only_blame(rank, true, &[".roomia/board.md"])?;
            assert!(blamed.is_none(), "{}", blamed.unwrap());
        }
        Ok(())
    }

    #[test]
    fn an_unsandboxed_read_only_call_is_blamed_for_a_room_file() -> Result<()> {
        for rank in [0, 1] {
            let blamed = read_only_blame(rank, false, &[".roomia/board.md"])?
                .context("expected a violation")?;
            assert_eq!(
                blamed.contains("protected path changed"),
                rank == 0,
                "{blamed}"
            );
            assert!(
                blamed.contains("write outside the role's edit scope"),
                "{blamed}"
            );
            assert!(blamed.contains("board.md"), "{blamed}");
        }
        Ok(())
    }

    #[test]
    fn a_sandboxed_read_only_call_is_still_blamed_for_workspace_files() -> Result<()> {
        for rank in [0, 1] {
            let changed = [".roomia/board.md", "lib.rs", "deploy/settings"];
            let blamed = read_only_blame(rank, true, &changed)?.context("expected a violation")?;
            assert!(blamed.contains("protected path changed"), "{blamed}");
            assert!(blamed.contains("lib.rs"), "{blamed}");
            assert!(!blamed.contains("board.md"), "{blamed}");
        }
        Ok(())
    }

    #[test]
    fn a_run_that_builds_no_sandbox_does_not_keep_the_room_read_only_mark() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let _state = state::test_state::StateHome::set(temp.path().join("state"));
        let room = Room::init(temp.path().join("room"))?;
        fs::write(
            room.path().join("routing.toml"),
            "[claude]\nsandbox = \"off\"\n",
        )?;
        let senior = role(&room, 2)?;
        senior.protection.mark_room_read_only();
        crate::adapter::role_command(
            Command::new("true"),
            "claude",
            &crate::adapter::Config::default(),
            &room,
            &senior,
            || Ok(Vec::new()),
        )?;
        assert!(!senior.protection.room_read_only());
        Ok(())
    }

    /// #385: a setting the person changes while an intern call runs is not the intern's write.
    /// The change roomia itself makes leaves a journal receipt; the same bytes written any
    /// other way are blamed unless the sandbox kept the file from the intern.
    #[test]
    fn a_setting_changed_during_an_intern_call_is_blamed_only_without_the_sandbox() -> Result<()> {
        let state = tempfile::tempdir()?;
        let _state = state::test_state::StateHome::set(state.path().join("state"));
        for sandboxed in [true, false] {
            let (dir, _) = repository()?;
            let room = Room::init_with_workspace(dir.path().join(".roomia"), Some(dir.path()))?;
            let intern = role(&room, 0)?;
            assert_eq!(intern.capabilities.scope(), EditScope::Deliverables);
            if sandboxed {
                intern.protection.mark_room_read_only();
            }
            let before = Audit::capture(&intern)?;
            let config = room.path().join("room.toml");
            let mut text = fs::read_to_string(&config)?;
            text.push_str("\n# changed in Settings\n");
            atomic_write(&config, text.as_bytes())?;
            let after = Audit::capture(&intern)?;
            let mut report = crate::workspace::Report::read_only();
            report.overlapped = false;
            report.blame = Some([b".roomia/room.toml".to_vec()].into_iter().collect());
            before.exclude_room_writes(&after, &intern, &mut report);
            assert!(report.blame.as_ref().unwrap().is_empty());
            let blamed = before.violation(&after, &intern, &report);
            assert!(blamed.is_none(), "{}", blamed.unwrap());

            // A rewrite that puts the same bytes back (changing only ctime) was not blamed before.
            let before = Audit::capture(&intern)?;
            let original = fs::read(&config)?;
            fs::write(&config, "# temporary\n")?;
            fs::write(&config, &original)?;
            let after = Audit::capture(&intern)?;
            let mut untouched = crate::workspace::Report::read_only();
            untouched.overlapped = false;
            untouched.blame = Some(Default::default());
            let blamed = before.violation(&after, &intern, &untouched);
            assert!(blamed.is_none(), "{}", blamed.unwrap());

            // A change without roomia's receipt is still the call's write.
            let before = Audit::capture(&intern)?;
            fs::write(&config, "# edited by hand\n")?;
            let after = Audit::capture(&intern)?;
            let mut report = crate::workspace::Report::read_only();
            report.overlapped = false;
            report.blame = Some([b".roomia/room.toml".to_vec()].into_iter().collect());
            before.exclude_room_writes(&after, &intern, &mut report);
            assert!(!report.blame.as_ref().unwrap().is_empty());
            let blamed = before.violation(&after, &intern, &report);
            if sandboxed {
                assert!(blamed.is_none(), "{}", blamed.unwrap());
            } else {
                let blamed = blamed.context("expected a violation")?;
                assert!(blamed.contains("protected path changed"), "{blamed}");
                assert!(blamed.contains("room.toml"), "{blamed}");
            }
        }
        Ok(())
    }

    /// #385: the journal receipt exempts a roomia rewrite for every call, including one whose
    /// scope lets it write the room's other files, without blaming a config touch that kept the
    /// same content and mode.
    #[test]
    fn a_setting_roomia_writes_is_not_blamed_on_a_room_writing_call() -> Result<()> {
        let state = tempfile::tempdir()?;
        let _state = state::test_state::StateHome::set(state.path().join("state"));
        for rank in [1, 2] {
            let (dir, _) = repository()?;
            let room = Room::init_with_workspace(dir.path().join(".roomia"), Some(dir.path()))?;
            let called = role(&room, rank)?;
            assert_eq!(called.capabilities.scope(), EditScope::Workspace);
            let before = Audit::capture(&called)?;
            let config = room.path().join("routing.toml");
            atomic_write(&config, b"[review]\nadapter = \"codex\"\n")?;
            let after = Audit::capture(&called)?;
            let mut report = crate::workspace::Report::read_only();
            report.overlapped = false;
            report.blame = Some([b".roomia/routing.toml".to_vec()].into_iter().collect());
            before.exclude_room_writes(&after, &called, &mut report);
            assert!(report.blame.as_ref().unwrap().is_empty());
            let blamed = before.violation(&after, &called, &report);
            assert!(blamed.is_none(), "{}", blamed.unwrap());

            // A rewrite that puts the same bytes back (changing only ctime) was not blamed before.
            let before = Audit::capture(&called)?;
            let original = fs::read(&config)?;
            fs::write(&config, "[review]\nadapter = \"temporary\"\n")?;
            fs::write(&config, &original)?;
            let after = Audit::capture(&called)?;
            let mut untouched = crate::workspace::Report::read_only();
            untouched.overlapped = false;
            untouched.blame = Some(Default::default());
            let blamed = before.violation(&after, &called, &untouched);
            assert!(blamed.is_none(), "{}", blamed.unwrap());

            // A different unjournaled write is still blamed.
            let before = Audit::capture(&called)?;
            fs::write(&config, "[review]\nadapter = \"other\"\n")?;
            let after = Audit::capture(&called)?;
            let mut report = crate::workspace::Report::read_only();
            report.overlapped = false;
            report.blame = Some([b".roomia/routing.toml".to_vec()].into_iter().collect());
            let blamed = before
                .violation(&after, &called, &report)
                .context("expected a violation for the unjournaled write")?;
            assert!(blamed.contains("protected path changed"), "{blamed}");
            assert!(blamed.contains("routing.toml"), "{blamed}");
        }
        Ok(())
    }

    /// #385: an unjournaled write before or after roomia's rewrite, a staged index change, or
    /// audit state inside the workspace cannot forge a config exemption.
    #[test]
    fn config_exemption_cannot_be_forged_or_hide_another_edit() -> Result<()> {
        let state = tempfile::tempdir()?;
        let _state = state::test_state::StateHome::set(state.path().join("state"));
        let (dir, _) = repository()?;
        let room = Room::init_with_workspace(dir.path().join(".roomia"), Some(dir.path()))?;
        git(dir.path(), &["add", "-f", "--", ".roomia/room.toml"])?;
        git(dir.path(), &["commit", "-qm", "track room.toml"])?;
        let junior = role(&room, 1)?;
        let config = room.path().join("room.toml");
        let blame_report = || {
            let mut report = crate::workspace::Report::read_only();
            report.overlapped = false;
            report.blame = Some([b".roomia/room.toml".to_vec()].into_iter().collect());
            report
        };

        // An unjournaled edit before roomia's rewrite stays blamed.
        let before = Audit::capture(&junior)?;
        fs::write(&config, "# agent wrote first\n")?;
        atomic_write(&config, b"# then roomia wrote\n")?;
        let after = Audit::capture(&junior)?;
        let blamed = before
            .violation(&after, &junior, &blame_report())
            .context("expected violation when an unjournaled edit preceded roomia's rewrite")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");

        // An unjournaled edit after roomia's rewrite stays blamed.
        let before = Audit::capture(&junior)?;
        atomic_write(&config, b"# roomia wrote first\n")?;
        fs::write(&config, "# then agent wrote\n")?;
        let after = Audit::capture(&junior)?;
        let blamed = before
            .violation(&after, &junior, &blame_report())
            .context("expected violation when an unjournaled edit followed roomia's rewrite")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");

        // Staging the file in Git's index invalidates the exemption.
        let before = Audit::capture(&junior)?;
        atomic_write(&config, b"# roomia wrote\n")?;
        git(dir.path(), &["add", "-f", "--", ".roomia/room.toml"])?;
        let after = Audit::capture(&junior)?;
        let blamed = before
            .violation(&after, &junior, &blame_report())
            .context("expected violation when the index changed")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");

        // Audit state inside the workspace is ignored rather than trusted.
        let _in_workspace = state::test_state::StateHome::set(dir.path().join("state"));
        let before = Audit::capture(&junior)?;
        assert!(!dir.path().join("state").exists());
        atomic_write(&config, b"# written with workspace state\n")?;
        let after = Audit::capture(&junior)?;
        let blamed = before
            .violation(&after, &junior, &blame_report())
            .context("expected violation when audit state sits inside the workspace")?;
        assert!(blamed.contains("protected path changed"), "{blamed}");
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
