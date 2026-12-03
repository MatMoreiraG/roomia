use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    jobs,
    room::{Room, atomic_write, warn_corrupt},
    state::{self, UnlockOnDrop},
    trust::shell_quote,
    workspace_diff::{self, Paths, WorkspaceDiff},
};

pub(crate) struct Worktree {
    pub path: PathBuf,
    git_dir: PathBuf,
    common_git_dir: PathBuf,
    shared_git_dir: PathBuf,
    shared_objects: PathBuf,
    alternates: Vec<u8>,
    project: PathBuf,
    target: String,
    branch: String,
    base: String,
    base_ref: String,
}

impl Worktree {
    pub(crate) fn create(room: &Room, id: &str) -> Result<Self> {
        let project = room.workspace().canonicalize()?;
        ensure!(
            Path::new(&git_text(&project, &["rev-parse", "--show-toplevel"])?).canonicalize()?
                == project,
            "worktree mode requires the workspace to be the Git checkout root"
        );
        let target = git_text(&project, &["symbolic-ref", "HEAD"])
            .context("worktree mode needs a checked-out branch")?;
        let base = git_text(&project, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        ensure_untracked_room(room, &project, &base)?;
        let shared_git_dir = PathBuf::from(git_text(
            &project,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)
        .canonicalize()?;
        let shared_objects = shared_git_dir.join("objects").canonicalize()?;
        let directory = state::directory("worktrees")?;
        state::external(&directory, room)?;
        let key = format!("{}-{id}", state::path_digest(room.path()));
        let job_dir = directory.join(&key);
        let path = job_dir.join("checkout");
        let common_git_dir = job_dir.join("git");
        let branch = format!("roomia/{key}/work");
        let base_ref = format!("refs/roomia/worktrees/{key}");
        ensure!(
            project.to_str().is_some() && path.to_str().is_some(),
            "worktree paths must be UTF-8"
        );
        fs::create_dir(&job_dir)?;
        let mut pinned = false;
        let setup: Result<_> = (|| {
            // Keep the alternate's starting objects reachable if the room branch is rewritten.
            worktree_git(&project, ["update-ref", &base_ref, &base, ""])?;
            pinned = true;
            // Keep the job's ref and its objects together in a private common Git directory.
            // A local shared clone reads the project's objects through an alternate.
            worktree_git(
                &project,
                [
                    OsStr::new("clone"),
                    OsStr::new("--shared"),
                    OsStr::new("--mirror"),
                    OsStr::new("--origin=roomia-source"),
                    OsStr::new("--"),
                    project.as_os_str(),
                    common_git_dir.as_os_str(),
                ],
            )?;
            worktree_git(
                &common_git_dir,
                [
                    "config",
                    "--local",
                    "--remove-section",
                    "remote.roomia-source",
                ],
            )?;
            worktree_git(
                &common_git_dir,
                [
                    OsStr::new("config"),
                    OsStr::new("--local"),
                    OsStr::new("--add"),
                    OsStr::new("include.path"),
                    shared_git_dir.join("config").as_os_str(),
                ],
            )?;
            // The included config usually belongs to a non-bare repository.
            worktree_git(
                &common_git_dir,
                ["config", "--local", "--add", "core.bare", "true"],
            )?;
            let alternates = fs::read(common_git_dir.join("objects/info/alternates"))?;
            worktree_git(
                &common_git_dir,
                [
                    OsStr::new("worktree"),
                    OsStr::new("add"),
                    OsStr::new("-b"),
                    OsStr::new(&branch),
                    path.as_os_str(),
                    OsStr::new(&base),
                ],
            )?;
            let git_dir = PathBuf::from(git_text(&path, &["rev-parse", "--absolute-git-dir"])?);
            Ok((git_dir, alternates))
        })();
        if setup.is_err() {
            let _ = fs::remove_dir_all(&job_dir);
            if pinned {
                let _ = worktree_git(&project, ["update-ref", "-d", &base_ref, &base]);
            }
        }
        let (git_dir, alternates) =
            setup.with_context(|| format!("creating worktree {} on {branch}", path.display()))?;
        Ok(Self {
            path,
            git_dir,
            common_git_dir,
            shared_git_dir,
            shared_objects,
            alternates,
            project,
            target,
            branch,
            base,
            base_ref,
        })
    }

    pub(crate) fn snapshot(&self) -> Result<WorkspaceDiff> {
        WorkspaceDiff::capture(&self.path, None).context("could not snapshot the job worktree")
    }

    pub(crate) fn mounts(&self) -> WorktreeMounts {
        let parent = Path::new(&self.branch)
            .parent()
            .expect("namespaced worktree branch");
        let objects = self.common_git_dir.join("objects");
        let mut writable_git = vec![self.git_dir.clone(), objects.clone()];
        for prefix in ["refs/heads", "logs/refs/heads"] {
            let path = self.common_git_dir.join(prefix).join(parent);
            if path.is_dir() {
                writable_git.push(path);
            }
        }
        WorktreeMounts {
            project: self.project.clone(),
            common_git: self.common_git_dir.clone(),
            shared_git: self.shared_git_dir.clone(),
            shared_objects: self.shared_objects.clone(),
            objects_info: objects.join("info"),
            writable_git,
        }
    }

    pub(crate) fn report(&self, before: &WorkspaceDiff) -> Result<Report> {
        self.verify_admin()?;
        self.verify_objects()?;
        let changes = before
            .changes(&self.snapshot()?, &self.path)
            .context("could not compare changes in the job worktree")?;
        Ok(Report::exclusive(Some(changes), true))
    }

    pub(crate) fn recovery(&self) -> String {
        let worktree = shell_quote(&self.path.to_string_lossy());
        let private_git = shell_quote(&self.common_git_dir.to_string_lossy());
        let project = shell_quote(&self.project.to_string_lossy());
        let branch = shell_quote(&self.branch);
        let base_ref = shell_quote(&self.base_ref);
        let target = shell_quote(
            self.target
                .strip_prefix("refs/heads/")
                .unwrap_or(&self.target),
        );
        format!(
            "Job worktree retained at {worktree} on {branch}.\n\
             Inspect it with `git -C {worktree} status`.\n\
             If there are job changes to save, review them, then run `git -C {worktree} add -A` \
             and `git -C {worktree} commit -m 'Save chair work'`.\n\
             Once the room checkout is clean, run `git -C {project} switch -- {target}` \
             and `git -C {project} -c fetch.fsckObjects=true fetch --no-tags -- {private_git} {branch}:{branch}` \
             and `git -C {project} merge --no-autostash --no-overwrite-ignore -- {branch}`. \
             Resolve any conflicts before removing the worktree. Once recovered, release the starting \
             commit with `git -C {project} update-ref -d {base_ref} {}`.",
            self.base,
        )
    }

    pub(crate) fn finish(&self, room: &Room, id: &str) -> Result<Option<String>> {
        self.integrate(room, id).map_err(|error| {
            anyhow::anyhow!("Automatic merge blocked: {error:#}\n{}", self.recovery())
        })?;
        if let Err(error) = self.remove() {
            return Ok(Some(format!(
                "Merged into {}, but kept worktree {} and branch {}: {error:#}\n\
                 After saving remaining files, run `git -C {} worktree remove -- {}`. \
                 Then remove the private Git directory and run `git -C {} update-ref -d {} {}`.",
                self.target,
                self.path.display(),
                self.branch,
                shell_quote(&self.common_git_dir.to_string_lossy()),
                shell_quote(&self.path.to_string_lossy()),
                shell_quote(&self.project.to_string_lossy()),
                shell_quote(&self.base_ref),
                self.base,
            )));
        }
        Ok(self.remove_state().err().map(|error| {
            format!(
                "Merged and removed the checkout. Cleanup of Git state at {} failed: {error:#}",
                self.common_git_dir.display()
            )
        }))
    }

    /// The job can write its own admin directory. Roomia runs Git there outside the
    /// sandbox, so refuse when the job redirected it or planted per-worktree config
    /// (filters, hooks, fsmonitor) that Git would execute.
    fn verify_admin(&self) -> Result<()> {
        let common = fs::read_to_string(self.git_dir.join("commondir"))
            .context("the job worktree lost its commondir file")?;
        ensure!(
            self.git_dir.join(common.trim()).canonicalize()? == self.common_git_dir,
            "the job changed the common Git directory of its worktree"
        );
        let back = fs::read_to_string(self.git_dir.join("gitdir"))
            .context("the job worktree lost its gitdir file")?;
        ensure!(
            Path::new(back.trim()) == self.path.join(".git"),
            "the job changed where its worktree admin directory points"
        );
        let link = fs::read_to_string(self.path.join(".git"))
            .context("the job worktree lost its .git file")?;
        ensure!(
            link.trim().strip_prefix("gitdir:").map(str::trim) == self.git_dir.to_str(),
            "the job changed the .git file of its worktree"
        );
        ensure!(
            !self.git_dir.join("config.worktree").try_exists()?,
            "the job added per-worktree Git configuration"
        );
        Ok(())
    }

    fn integrate(&self, room: &Room, id: &str) -> Result<()> {
        self.verify_admin()?;
        self.verify_objects()?;
        let branch = format!("refs/heads/{}", self.branch);
        ensure!(
            git_text(&self.path, &["symbolic-ref", "HEAD"])? == branch,
            "the job changed branches"
        );
        ensure_idle(&self.git_dir)?;
        ensure_visible_index(&self.path)?;
        let head = git_text(&self.path, &["rev-parse", "HEAD"])?;
        ensure!(
            is_ancestor(&self.path, &self.base, &head)?,
            "the job branch no longer descends from its starting commit"
        );
        if !status(&self.path, false)?.is_empty() {
            // Save the index separately so a partially staged file keeps both versions.
            self.commit_index(&format!("Roomia chair job {id} (staged changes)"))?;
            worktree_git(&self.path, ["add", "-A", "--", "."])?;
            self.commit_index(&format!("Roomia chair job {id}"))?;
        }
        ensure!(
            status(&self.path, false)?.is_empty(),
            "the job worktree still has uncommitted changes"
        );
        let head = git_text(&self.path, &["rev-parse", "HEAD"])?;

        // Shared-checkout writers and backlog verification use the same lock.
        let _lock = Workspace::lock(room, Access::Exclusive)?;
        let project = &self.project;
        let current = self.clean_target()?;
        ensure!(
            is_ancestor(project, &self.base, &current)?,
            "the room branch moved away from the job's starting commit"
        );
        if head == self.base || head == current {
            return Ok(());
        }
        self.import_head(&head)?;
        if is_ancestor(project, &head, &current)? {
            return Ok(());
        }
        let merged = if is_ancestor(project, &current, &head)? {
            head
        } else {
            // Compute the merge without modifying either checkout or introducing conflict files.
            let tree = git_text(project, &["merge-tree", "--write-tree", &current, &head])
                .context("could not merge the job branch cleanly")?;
            git_text(
                project,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &current,
                    "-p",
                    &head,
                    "-m",
                    &format!("Merge roomia chair job {id}"),
                ],
            )?
        };
        ensure!(
            self.clean_target()? == current,
            "the room branch advanced while preparing the merge"
        );
        if jobs::cancellable() {
            jobs::check_cancelled()?;
        }
        worktree_git(
            project,
            [
                "merge",
                "--ff-only",
                "--no-autostash",
                "--no-overwrite-ignore",
                "--no-squash",
                "--",
                &merged,
            ],
        )?;
        ensure!(
            git_text(project, &["symbolic-ref", "HEAD"])? == self.target
                && git_text(project, &["rev-parse", "HEAD"])? == merged,
            "the room branch did not reach the prepared merge"
        );
        Ok(())
    }

    fn verify_objects(&self) -> Result<()> {
        let objects = self.common_git_dir.join("objects");
        ensure!(
            fs::symlink_metadata(&objects)?.is_dir(),
            "invalid job object directory"
        );
        let mut dirs = vec![objects.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    dirs.push(entry.path());
                } else {
                    ensure!(
                        kind.is_file(),
                        "invalid job object entry: {}",
                        entry.path().display()
                    );
                }
            }
        }
        ensure!(
            fs::read(objects.join("info/alternates"))? == self.alternates,
            "the job changed its Git object alternates"
        );
        Ok(())
    }

    fn import_head(&self, head: &str) -> Result<()> {
        let output = git_command(&self.path)
            .args([
                "rev-list",
                "--objects",
                "--no-object-names",
                "--missing=error",
                head,
            ])
            .stdout(Stdio::null())
            .output()?;
        ensure!(
            output.status.success(),
            "job commit has incomplete Git objects: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        // Fetch only the checked tip without updating a project ref or FETCH_HEAD.
        worktree_git(
            &self.project,
            [
                OsStr::new("-c"),
                OsStr::new("fetch.fsckObjects=true"),
                OsStr::new("fetch"),
                OsStr::new("--no-tags"),
                OsStr::new("--no-recurse-submodules"),
                OsStr::new("--no-auto-maintenance"),
                OsStr::new("--no-write-fetch-head"),
                OsStr::new("--"),
                self.common_git_dir.as_os_str(),
                OsStr::new(head),
            ],
        )
        .context("could not import the job commit")?;
        Ok(())
    }

    fn commit_index(&self, message: &str) -> Result<()> {
        if !worktree_git(&self.path, ["diff", "--cached", "--name-only", "-z"])?
            .stdout
            .is_empty()
        {
            worktree_git(&self.path, ["commit", "-m", message])?;
        }
        Ok(())
    }

    fn clean_target(&self) -> Result<String> {
        let project = &self.project;
        ensure!(
            git_text(project, &["symbolic-ref", "HEAD"])? == self.target,
            "the room checkout switched branches"
        );
        ensure_idle(Path::new(&git_text(
            project,
            &["rev-parse", "--absolute-git-dir"],
        )?))?;
        ensure_visible_index(project)?;
        // Untracked files are the room's own business (notes, deliverables); Git still
        // refuses a fast-forward that would overwrite one.
        ensure!(
            worktree_git(
                project,
                [
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=no",
                    "--ignore-submodules=none"
                ],
            )?
            .stdout
            .is_empty(),
            "the room checkout has uncommitted changes"
        );
        git_text(project, &["rev-parse", "HEAD"])
    }

    fn remove(&self) -> Result<()> {
        ensure_no_nested_git(&self.path)?;
        // Git can remove ignored files as part of an ordinary worktree removal.
        ensure!(
            status(&self.path, true)?.is_empty(),
            "files remain in the job worktree"
        );
        worktree_git(
            &self.common_git_dir,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--"),
                self.path.as_os_str(),
            ],
        )?;
        Ok(())
    }

    fn remove_state(&self) -> Result<()> {
        worktree_git(
            &self.project,
            ["update-ref", "-d", &self.base_ref, &self.base],
        )?;
        fs::remove_dir_all(&self.common_git_dir)?;
        fs::remove_dir(
            self.common_git_dir
                .parent()
                .context("missing job state directory")?,
        )?;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorktreeMounts {
    pub project: PathBuf,
    pub common_git: PathBuf,
    pub shared_git: PathBuf,
    pub shared_objects: PathBuf,
    pub objects_info: PathBuf,
    pub writable_git: Vec<PathBuf>,
}

fn ensure_untracked_room(room: &Room, project: &Path, base: &str) -> Result<()> {
    if let Ok(relative) = room.path().strip_prefix(project)
        && !relative.as_os_str().is_empty()
    {
        ensure!(
            worktree_git(
                project,
                [
                    OsStr::new("--literal-pathspecs"),
                    OsStr::new("ls-tree"),
                    OsStr::new(base),
                    OsStr::new("--"),
                    relative.as_os_str(),
                ],
            )?
            .stdout
            .is_empty(),
            "worktree mode requires the room directory {} to be outside the tracked project files",
            room.path().display()
        );
    }
    Ok(())
}

fn ensure_no_nested_git(root: &Path) -> Result<()> {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_name().eq_ignore_ascii_case(".git") {
                ensure!(
                    dir == root,
                    "nested Git metadata remains at {}",
                    entry.path().display()
                );
            } else if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    Ok(())
}

fn ensure_idle(git_dir: &Path) -> Result<()> {
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        ensure!(
            !git_dir.join(name).try_exists()?,
            "a Git operation is in progress in {}",
            git_dir.display()
        );
    }
    Ok(())
}

fn status(path: &Path, ignored: bool) -> Result<Vec<u8>> {
    let mut args = vec![
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ];
    if ignored {
        args.push("--ignored=matching");
    }
    Ok(worktree_git(path, args)?.stdout)
}

fn ensure_visible_index(path: &Path) -> Result<()> {
    let output = worktree_git(path, ["ls-files", "-v", "-z"])?;
    ensure!(
        !output.stdout.split(|byte| *byte == 0).any(|entry| {
            entry
                .first()
                .is_some_and(|tag| *tag == b'S' || tag.is_ascii_lowercase())
        }),
        "Git index hides paths marked skip-worktree or assume-unchanged in {}",
        path.display()
    );
    Ok(())
}

fn is_ancestor(path: &Path, older: &str, newer: &str) -> Result<bool> {
    let output = git_command(path)
        .args(["merge-base", "--is-ancestor", older, newer])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

fn git_text(path: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(worktree_git(path, args)?.stdout)?
        .trim_end_matches('\n')
        .into())
}

fn worktree_git(
    path: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<process::Output> {
    let mut args = args.into_iter();
    let operation = args.next().context("missing Git operation")?;
    let mut cmd = git_command(path);
    cmd.arg(operation.as_ref()).args(args);
    if matches!(operation.as_ref().to_str(), Some("commit" | "commit-tree")) {
        cmd.env("GIT_AUTHOR_NAME", "Roomia")
            .env("GIT_AUTHOR_EMAIL", "roomia@localhost")
            .env("GIT_COMMITTER_NAME", "Roomia")
            .env("GIT_COMMITTER_EMAIL", "roomia@localhost");
    }
    let output = cmd.output().context("could not run git")?;
    ensure!(
        output.status.success(),
        "git {} failed: {}{}",
        operation.as_ref().to_string_lossy(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(output)
}

fn git_command(path: &Path) -> Command {
    #[cfg(test)]
    let mut cmd = crate::test_git(path);
    #[cfg(not(test))]
    let mut cmd = Command::new("git");
    cmd.current_dir(path)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "maintenance.auto=false",
        ]);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Shared,
    Exclusive,
}

pub(crate) fn acquire(file: &File, access: Access) -> Result<()> {
    if !jobs::cancellable() {
        match access {
            Access::Exclusive => file.lock()?,
            Access::Shared => file.lock_shared()?,
        }
        return Ok(());
    }
    loop {
        jobs::check_cancelled()?;
        match try_acquire(file, access) {
            Ok(()) => return jobs::check_cancelled(),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.into()),
        }
    }
}

fn try_acquire(file: &File, access: Access) -> Result<(), TryLockError> {
    match access {
        Access::Exclusive => file.try_lock(),
        Access::Shared => file.try_lock_shared(),
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

// The gate serializes lock acquisition and holder publication. Each record is
// locked while its owner is alive, so a killed runner leaves no live holder.
struct Holder {
    gate: File,
    path: PathBuf,
    lease: UnlockOnDrop,
}

impl Holder {
    fn active_in(directory: &Path) -> Result<String> {
        let mut labels = BTreeSet::new();
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let file = File::open(&path)?;
            match file.try_lock_shared() {
                Ok(()) => {
                    file.unlock()?;
                    fs::remove_file(&path)?;
                }
                Err(TryLockError::WouldBlock) => {
                    let label = fs::read_to_string(&path)?;
                    labels.insert(label);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(if labels.is_empty() {
            "the workspace lock".into()
        } else {
            labels.into_iter().collect::<Vec<_>>().join(", ")
        })
    }
}

struct WorkspaceLock {
    lock: Option<UnlockOnDrop>,
    holder: Option<Holder>,
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        if let Some(holder) = self.holder.take()
            && holder.gate.lock().is_ok()
        {
            let _gate = UnlockOnDrop(holder.gate);
            drop(self.lock.take());
            drop(holder.lease);
            let _ = fs::remove_file(holder.path);
        }
    }
}

pub(crate) struct Workspace {
    root: PathBuf,
    state: PathBuf,
    access: Access,
    _lock: WorkspaceLock,
}

impl Workspace {
    pub(crate) fn lock(room: &Room, access: Access) -> Result<Self> {
        Self::lock_with(room, access, None)
    }

    pub(crate) fn lock_for_job(
        room: &Room,
        access: Access,
        jobs: &jobs::Jobs,
        id: &str,
    ) -> Result<Self> {
        Self::lock_with(room, access, Some((jobs, id)))
    }

    fn lock_with(room: &Room, access: Access, job: Option<(&jobs::Jobs, &str)>) -> Result<Self> {
        let root = room
            .workspace()
            .canonicalize()
            .context("could not resolve workspace")?;
        let directory = state::directory("workspaces")?;
        anyhow::ensure!(
            !directory.starts_with(room.path()),
            "workspace locks must be outside the room"
        );
        let state = directory.join(state::path_digest(&root));
        let file = open_lock(&state.with_extension("lock"))?;
        let lock = if let Some((jobs, id)) = job {
            Self::acquire_for_job(file, &state, room, access, jobs, id)?
        } else {
            acquire(&file, access)?;
            WorkspaceLock {
                lock: Some(UnlockOnDrop(file)),
                holder: None,
            }
        };
        Ok(Self {
            root,
            state,
            access,
            _lock: lock,
        })
    }

    fn acquire_for_job(
        file: File,
        state: &Path,
        room: &Room,
        access: Access,
        jobs: &jobs::Jobs,
        id: &str,
    ) -> Result<WorkspaceLock> {
        let label = jobs
            .workspace_label(id, room)
            .context("workspace job has no chair")?;
        let directory = state.with_extension("holders");
        fs::create_dir_all(&directory)?;
        let path = directory.join(format!("{}-{id}", state::path_digest(room.path())));
        let mut previous = None;
        loop {
            if jobs::cancellable() {
                jobs::check_cancelled()?;
            }
            let gate = open_lock(&state.with_extension("holders.lock"))?;
            acquire(&gate, Access::Exclusive)?;
            let gate = UnlockOnDrop(gate);
            match try_acquire(&file, access) {
                Ok(()) => {
                    let lock = UnlockOnDrop(file);
                    Holder::active_in(&directory)?;
                    let lease = open_lock(&path)?;
                    lease.lock()?;
                    let mut lease = UnlockOnDrop(lease);
                    lease.0.set_len(0)?;
                    lease.0.write_all(label.as_bytes())?;
                    let holder_gate = gate.0.try_clone()?;
                    if let Err(error) = jobs.start_workspace_run(id) {
                        drop(lease);
                        let _ = fs::remove_file(&path);
                        return Err(error);
                    }
                    let holder = Holder {
                        gate: holder_gate,
                        path,
                        lease,
                    };
                    return Ok(WorkspaceLock {
                        lock: Some(lock),
                        holder: Some(holder),
                    });
                }
                Err(TryLockError::WouldBlock) => {
                    let holder = Holder::active_in(&directory)?;
                    if previous.as_ref() != Some(&holder) {
                        jobs.wait_for_workspace(id, &holder)?;
                        previous = Some(holder);
                    }
                }
                Err(error) => return Err(error.into()),
            }
            drop(gate);
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn start(&self, room: &Room, id: &str) -> Result<Call<'_>> {
        let (key, before) = if self.access == Access::Shared {
            self.update(true, |ledger, snapshot| {
                let snapshot =
                    snapshot.context("could not capture workspace before shared call")?;
                ledger.observe(&snapshot, &self.root);
                let serial = ledger.next;
                ledger.next = serial
                    .checked_add(1)
                    .context("workspace call counter overflow")?;
                let key = format!("{}:{id}:{serial}", state::path_digest(room.path()));
                if let Some(label) = jobs::Jobs::new(room).workspace_label(id, room) {
                    ledger.labels.insert(key.clone(), label);
                }
                let overlapped = !ledger.calls.is_empty();
                for call in &mut ledger.calls {
                    call.overlapped = true;
                }
                ledger.calls.push(Participant {
                    key: key.clone(),
                    id: id.into(),
                    pid: process::id(),
                    birth: jobs::process_birth(process::id()),
                    finished: false,
                    overlapped,
                    own: Paths::new(),
                    own_commits: Paths::new(),
                    ambiguous: BTreeMap::new(),
                });
                Ok((key, Some(snapshot)))
            })?
        } else {
            (String::new(), self.capture().ok())
        };
        Ok(Call {
            workspace: self,
            key,
            before,
        })
    }

    fn capture(&self) -> io::Result<WorkspaceDiff> {
        let directory = self.state.parent().expect("workspace state directory");
        WorkspaceDiff::capture(&self.root, directory.strip_prefix(&self.root).ok())
    }

    fn update<T>(
        &self,
        cancellable: bool,
        apply: impl FnOnce(&mut Ledger, io::Result<WorkspaceDiff>) -> Result<T>,
    ) -> Result<T> {
        let file = open_lock(&self.state.with_extension("tracking.lock"))?;
        if cancellable {
            acquire(&file, Access::Exclusive)?;
        } else {
            file.lock()?;
        }
        let _guard = UnlockOnDrop(file);
        let path = self.state.with_extension("json");
        let mut ledger: Ledger = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                warn_corrupt(&path, None, "invalid workspace tracking record");
                Ledger::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ledger::default(),
            Err(error) => return Err(error.into()),
        };
        ledger.reap();
        let result = apply(&mut ledger, self.capture())?;
        if ledger.calls.is_empty() {
            ledger.snapshot = None;
            ledger.pending.clear();
            ledger.labels.clear();
        }
        atomic_write(&path, &serde_json::to_vec(&ledger)?)?;
        Ok(result)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Ledger {
    snapshot: Option<WorkspaceDiff>,
    calls: Vec<Participant>,
    #[serde(default)]
    next: u64,
    // Calls that ended before a new snapshot could delimit their changes.
    #[serde(default)]
    pending: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
struct Participant {
    key: String,
    id: String,
    pid: u32,
    birth: Option<u64>,
    finished: bool,
    #[serde(default)]
    overlapped: bool,
    own: Paths,
    #[serde(default, skip_serializing_if = "Paths::is_empty")]
    own_commits: Paths,
    #[serde(default)]
    ambiguous: BTreeMap<String, Paths>,
}

impl Ledger {
    fn reap(&mut self) {
        self.calls.retain(|call| {
            // Older ledgers stored labels by job ID. Preserve those entries for
            // warnings already recorded and copy them for new observations.
            if let Some(label) = self.labels.get(&call.id).cloned() {
                self.labels.entry(call.key.clone()).or_insert(label);
            }
            if call.finished {
                return false;
            }
            if jobs::same_process(call.pid, call.birth) {
                return true;
            }
            self.pending.insert(call.key.clone());
            false
        });
    }

    fn observe(&mut self, after: &WorkspaceDiff, root: &Path) {
        let before = self.snapshot.replace(after.clone());
        let pending = std::mem::take(&mut self.pending);
        if !pending.is_empty() {
            for call in &mut self.calls {
                call.overlapped = true;
            }
        }
        let Some(changes) = before.and_then(|before| before.changes(after, root)) else {
            return;
        };
        let paths = changes.paths;
        if paths.is_empty() {
            return;
        }
        let participants: Vec<_> = self.calls.iter().map(|call| call.key.clone()).collect();
        if let [only] = self.calls.as_mut_slice()
            && pending.is_empty()
        {
            only.own.extend(changes.working);
            only.own_commits.extend(changes.committed);
            return;
        }
        for (index, call) in self.calls.iter_mut().enumerate() {
            call.own.retain(|path| !paths.contains(path));
            call.own_commits
                .retain(|path| !changes.committed.contains(path));
            let peers = participants
                .iter()
                .enumerate()
                .filter_map(|(peer, key)| (peer != index).then_some(key))
                .chain(&pending);
            for peer in peers {
                call.ambiguous
                    .entry(peer.clone())
                    .or_default()
                    .extend(paths.iter().cloned());
            }
        }
    }
}

pub(crate) struct Call<'a> {
    workspace: &'a Workspace,
    key: String,
    before: Option<WorkspaceDiff>,
}

pub(crate) struct Report {
    pub unchanged: bool,
    pub changes: Option<String>,
    pub warning: Option<String>,
    /// Net working-tree and index changes observed while this call was the sole active writer.
    /// `None` when the workspace could not be compared.
    pub blame: Option<Paths>,
    /// Between-HEAD changes observed during the call.
    pub committed: Paths,
    /// Between-HEAD paths observed changing while this was the only active job.
    pub commit_blame: Paths,
    /// Another job ran, or may have run, while this one did, so a change that cannot be placed in
    /// the workspace (for example in a room outside it) has no sure author.
    pub overlapped: bool,
}

impl Report {
    fn exclusive(change: Option<workspace_diff::Changes>, isolated: bool) -> Self {
        let unchanged = change
            .as_ref()
            .is_some_and(|change| change.paths.is_empty());
        let blame = change.as_ref().map(|change| change.working.clone());
        let changes = if isolated {
            change.as_ref().map(|change| &change.paths)
        } else {
            blame.as_ref()
        }
        .filter(|paths| !paths.is_empty())
        .map(workspace_diff::display);
        let committed = change.map(|change| change.committed).unwrap_or_default();
        Self {
            unchanged,
            changes,
            warning: None,
            blame,
            commit_blame: committed.clone(),
            committed,
            overlapped: false,
        }
    }

    pub(crate) fn read_only() -> Self {
        // Concurrent writers may change the workspace during this call.
        Self {
            unchanged: true,
            changes: None,
            warning: None,
            blame: None,
            committed: Paths::new(),
            commit_blame: Paths::new(),
            overlapped: true,
        }
    }
}

impl Call<'_> {
    pub(crate) fn finish(self) -> Result<Report> {
        let changes = |after: Option<&WorkspaceDiff>| {
            self.before
                .as_ref()
                .zip(after)
                .and_then(|(before, after)| before.changes(after, &self.workspace.root))
        };
        if self.workspace.access == Access::Exclusive {
            return Ok(Report::exclusive(
                changes(self.workspace.capture().ok().as_ref()),
                false,
            ));
        }
        self.workspace.update(false, |ledger, snapshot| {
            let index = ledger
                .calls
                .iter()
                .position(|call| call.key == self.key)
                .context("workspace call tracking record is missing")?;
            let mut warnings = Vec::new();
            let change = match snapshot {
                Ok(snapshot) => {
                    ledger.observe(&snapshot, &self.workspace.root);
                    changes(Some(&snapshot))
                }
                Err(error) => {
                    ledger.pending.insert(ledger.calls[index].key.clone());
                    warnings.push(format!("Could not capture workspace at call end: {error}"));
                    None
                }
            };
            let current = ledger.calls.remove(index);
            let paths = change.as_ref().map(|change| &change.paths);
            let own = change.as_ref().map(|change| intersection(&current.own, &change.working));
            let commit_blame = change.as_ref().map(|change| {
                intersection(&current.own_commits, &change.committed)
            }).unwrap_or_default();
            let overlapped = current.overlapped
                || !ledger.calls.is_empty()
                || !ledger.pending.is_empty()
                || !current.ambiguous.is_empty();
            for (peer, observed) in &current.ambiguous {
                let remaining =
                    paths.map_or_else(|| observed.clone(), |paths| intersection(observed, paths));
                if !remaining.is_empty() {
                    let paths = workspace_diff::summary(&remaining, &self.workspace.root);
                    let peer = ledger.labels.get(peer).map_or("another job", String::as_str);
                    warnings.push(format!(
                        "Workspace changes between snapshots shared with {peer} (attribution uncertain): {paths}"
                    ));
                }
            }
            Ok(Report {
                unchanged: paths.is_some_and(Paths::is_empty),
                changes: own.as_ref().filter(|paths| !paths.is_empty()).map(workspace_diff::display),
                warning: (!warnings.is_empty()).then(|| warnings.join("\n")),
                blame: own,
                committed: change.map(|change| change.committed).unwrap_or_default(),
                commit_blame,
                overlapped,
            })
        })
    }
}

fn intersection(a: &Paths, b: &Paths) -> Paths {
    a.intersection(b).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worktree_project() -> Result<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().canonicalize()?.join("project");
        fs::create_dir(&project)?;
        worktree_git(&project, ["init", "-q", "-b", "main"])?;
        fs::write(project.join("seed"), "shared object")?;
        worktree_git(&project, ["add", "seed"])?;
        worktree_git(&project, ["commit", "-q", "-m", "base"])?;
        Ok((dir, project))
    }

    fn commit_file(path: &Path, name: &str, content: &str) -> Result<String> {
        fs::write(path.join(name), content)?;
        worktree_git(path, ["add", "--", name])?;
        worktree_git(path, ["commit", "-qm", name])?;
        git_text(path, &["rev-parse", "HEAD"])
    }

    fn assert_worktree_retained(job: &Worktree, head: &str) -> Result<()> {
        assert!(job.path.join(".git").is_file());
        assert!(job.git_dir.is_dir());
        let branch = format!("refs/heads/{}", job.branch);
        assert_eq!(
            git_text(&job.common_git_dir, &["rev-parse", &branch])?,
            head
        );
        let (prefix, suffix) = head.split_at(2);
        assert!(
            job.common_git_dir
                .join("objects")
                .join(prefix)
                .join(suffix)
                .is_file()
        );
        assert_eq!(
            fs::read(job.common_git_dir.join("objects/info/alternates"))?,
            job.alternates
        );
        assert_eq!(
            git_text(&job.project, &["rev-parse", &job.base_ref])?,
            job.base
        );
        Ok(())
    }

    fn assert_worktree_removed(job: &Worktree) {
        assert!(!job.common_git_dir.parent().unwrap().exists());
        assert!(worktree_git(&job.project, ["show-ref", "--verify", &job.base_ref]).is_err());
    }

    #[test]
    fn merge_conflict_preserves_job_and_retry_merges() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "conflict")?;
        let head = commit_file(&job.path, "seed", "job edit\n")?;
        let current = commit_file(&project, "seed", "room edit\n")?;
        assert!(worktree_git(&project, ["cat-file", "-e", &head]).is_err());

        let error = job.finish(&room, "conflict").unwrap_err().to_string();
        assert!(
            error.contains("could not merge the job branch cleanly"),
            "{error}"
        );
        assert!(error.contains(&job.recovery()), "{error}");
        assert_worktree_retained(&job, &head)?;
        worktree_git(&project, ["cat-file", "-e", &head])?;
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, current);
        assert_eq!(fs::read_to_string(project.join("seed"))?, "room edit\n");
        assert_eq!(fs::read_to_string(job.path.join("seed"))?, "job edit\n");
        assert!(!job.shared_git_dir.join("MERGE_HEAD").exists());

        let current = commit_file(&project, "seed", "shared object")?;
        assert!(job.finish(&room, "conflict")?.is_none());
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", "HEAD"])?,
            format!("{current} {head}")
        );
        assert_eq!(fs::read_to_string(project.join("seed"))?, "job edit\n");
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn advanced_room_branch_merges_and_locked_cleanup_can_be_retried() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "locked-cleanup")?;
        let head = commit_file(&job.path, "job-result", "job work")?;
        let current = commit_file(&project, "room-result", "room work")?;
        let checkout = job.path.to_str().unwrap();
        worktree_git(&job.common_git_dir, ["worktree", "lock", checkout])?;

        let warning = job
            .finish(&room, "locked-cleanup")?
            .expect("cleanup was locked");
        assert!(warning.contains("locked working tree"), "{warning}");
        assert!(warning.contains(&job.branch), "{warning}");
        assert!(warning.contains(&job.base_ref), "{warning}");
        assert!(
            warning.contains(job.common_git_dir.to_str().unwrap()),
            "{warning}"
        );
        assert_worktree_retained(&job, &head)?;
        let merged = git_text(&project, &["rev-parse", "HEAD"])?;
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", &merged])?,
            format!("{current} {head}")
        );
        assert_eq!(fs::read_to_string(project.join("job-result"))?, "job work");
        assert_eq!(
            fs::read_to_string(project.join("room-result"))?,
            "room work"
        );

        worktree_git(&job.common_git_dir, ["worktree", "unlock", checkout])?;
        assert!(job.finish(&room, "locked-cleanup")?.is_none());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, merged);
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn rewritten_room_branch_refuses_to_import_job_commit() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "rewritten")?;
        let head = commit_file(&job.path, "result", "job work")?;
        let tree = git_text(&project, &["write-tree"])?;
        let rewritten = git_text(&project, &["commit-tree", &tree, "-m", "new root"])?;
        worktree_git(&project, ["reset", "--hard", &rewritten])?;

        let error = job.finish(&room, "rewritten").unwrap_err().to_string();
        assert!(
            error.contains("the room branch moved away from the job's starting commit"),
            "{error}"
        );
        assert!(error.contains(&job.recovery()), "{error}");
        assert_worktree_retained(&job, &head)?;
        assert!(worktree_git(&project, ["cat-file", "-e", &head]).is_err());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, rewritten);
        assert_eq!(git_text(&job.path, &["show", "HEAD:result"])?, "job work");

        worktree_git(&project, ["reset", "--hard", &job.base])?;
        assert!(job.finish(&room, "rewritten")?.is_none());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, head);
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn integration_refuses_job_filter_config_before_staging() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "filter-config")?;
        let head = commit_file(&job.path, ".gitattributes", "result filter=fixture\n")?;
        fs::write(job.path.join("result"), "uncommitted job work")?;
        let config = job.git_dir.join("config.worktree");
        // A required filter that exits nonzero would make staging fail if invoked.
        fs::write(
            &config,
            "[core]\n\tbare = false\n[filter \"fixture\"]\n\tclean = false\n\trequired = true\n",
        )?;
        worktree_git(
            &job.common_git_dir,
            ["config", "extensions.worktreeConfig", "true"],
        )?;
        assert_eq!(
            git_text(&job.path, &["config", "--get", "filter.fixture.clean"])?,
            "false"
        );
        assert_eq!(
            git_text(&job.path, &["check-attr", "filter", "--", "result"])?,
            "result: filter: fixture"
        );

        let error = job.finish(&room, "filter-config").unwrap_err().to_string();
        assert!(
            error.contains("the job added per-worktree Git configuration"),
            "{error}"
        );
        assert_worktree_retained(&job, &head)?;
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, job.base);
        assert_eq!(
            fs::read_to_string(job.path.join("result"))?,
            "uncommitted job work"
        );

        fs::remove_file(config)?;
        worktree_git(
            &job.common_git_dir,
            ["config", "--unset", "extensions.worktreeConfig"],
        )?;
        assert!(job.finish(&room, "filter-config")?.is_none());
        assert_eq!(
            fs::read_to_string(project.join("result"))?,
            "uncommitted job work"
        );
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn integration_imports_executable_without_running_it_as_a_hook() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, project) = worktree_project()?;
        worktree_git(&project, ["config", "core.hooksPath", ".githooks"])?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "executable")?;
        let hook = ".githooks/pre-commit";
        fs::create_dir(job.path.join(".githooks"))?;
        fs::write(job.path.join(hook), "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(job.path.join(hook), fs::Permissions::from_mode(0o755))?;

        // The automatic commit must succeed even though the new hook would abort it.
        assert!(job.finish(&room, "executable")?.is_none());
        assert_eq!(
            git_text(&project, &["show", "HEAD:.githooks/pre-commit"])?,
            "#!/bin/sh\nexit 1"
        );
        assert!(fs::metadata(project.join(hook))?.permissions().mode() & 0o111 != 0);
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn refuses_a_worktree_whose_admin_directory_was_tampered_with() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(project)?;
        let tree = Worktree::create(&room, "admin")?;
        let git_dir = &tree.git_dir;
        tree.verify_admin()?;

        fs::write(
            git_dir.join("config.worktree"),
            "[filter \"x\"]\n\tclean = true\n",
        )?;
        assert!(
            tree.verify_admin()
                .unwrap_err()
                .to_string()
                .contains("per-worktree")
        );
        fs::remove_file(git_dir.join("config.worktree"))?;

        fs::write(git_dir.join("commondir"), "/elsewhere\n")?;
        assert!(tree.verify_admin().is_err());
        Ok(())
    }

    #[test]
    fn job_objects_stay_private_until_integration() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "private")?;
        let other = Worktree::create(&room, "other")?;
        let base = git_text(&project, &["rev-parse", "HEAD"])?;
        assert_eq!(git_text(&project, &["rev-parse", &job.base_ref])?, base);
        assert_eq!(
            git_text(&job.path, &["show", "HEAD:seed"])?,
            "shared object"
        );
        let before = job.snapshot()?;
        fs::write(job.path.join("result"), "job object")?;
        worktree_git(&job.path, ["add", "result"])?;
        worktree_git(&job.path, ["commit", "-m", "private commit"])?;
        let head = git_text(&job.path, &["rev-parse", "HEAD"])?;
        assert!(worktree_git(&project, ["cat-file", "-e", &head]).is_err());
        assert!(worktree_git(&other.path, ["cat-file", "-e", &head]).is_err());
        assert_eq!(job.report(&before)?.changes.as_deref(), Some("result"));
        assert!(job.finish(&room, "private")?.is_none());
        assert!(!job.path.exists());
        assert!(!job.common_git_dir.exists());
        assert!(worktree_git(&project, ["show-ref", "--verify", &job.base_ref]).is_err());
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git_text(&project, &["show", "HEAD:result"])?, "job object");
        assert_eq!(git_text(&other.path, &["rev-parse", "HEAD"])?, base);
        other.remove()?;
        Ok(())
    }

    #[test]
    fn missing_job_object_blocks_merge_and_keeps_checkout() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "missing-object")?;
        fs::write(job.path.join("result"), "job object")?;
        worktree_git(&job.path, ["add", "result"])?;
        worktree_git(&job.path, ["commit", "-m", "private commit"])?;
        let blob = git_text(&job.path, &["rev-parse", "HEAD:result"])?;
        let (prefix, suffix) = blob.split_at(2);
        fs::remove_file(job.common_git_dir.join("objects").join(prefix).join(suffix))?;
        let error = job.finish(&room, "missing-object").unwrap_err().to_string();
        assert!(error.contains("incomplete Git objects"), "{error}");
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, job.base);
        assert_eq!(fs::read_to_string(job.path.join("result"))?, "job object");
        Ok(())
    }

    #[test]
    fn refuses_modified_job_alternates_and_object_symlinks() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "alternates")?;
        let objects = job.common_git_dir.join("objects");
        let alternates = objects.join("info/alternates");
        fs::write(&alternates, b"/elsewhere\n")?;
        assert!(
            job.verify_objects()
                .unwrap_err()
                .to_string()
                .contains("alternates")
        );
        fs::write(&alternates, &job.alternates)?;
        std::os::unix::fs::symlink(&job.shared_objects, objects.join("00"))?;
        assert!(
            job.verify_objects()
                .unwrap_err()
                .to_string()
                .contains("invalid job object")
        );
        Ok(())
    }

    #[test]
    fn cleanup_preserves_nested_git_files_and_directories_even_when_status_is_clean() -> Result<()>
    {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(project)?;
        let job = Worktree::create(&room, "nested-git")?;
        let nested = job.path.join("subdir/.git");
        fs::create_dir(nested.parent().unwrap())?;
        fs::write(&nested, "user data")?;
        assert!(status(&job.path, true)?.is_empty());
        let warning = job.finish(&room, "nested-git")?.unwrap();
        assert!(warning.contains("nested Git metadata"), "{warning}");
        assert_eq!(fs::read_to_string(&nested)?, "user data");
        fs::remove_file(&nested)?;
        fs::create_dir(&nested)?;
        fs::write(nested.join("keep"), "user data")?;
        assert!(status(&job.path, true)?.is_empty());
        let warning = job.finish(&room, "nested-git")?.unwrap();
        assert!(warning.contains("nested Git metadata"), "{warning}");
        assert_eq!(fs::read_to_string(nested.join("keep"))?, "user data");
        Ok(())
    }

    #[test]
    fn checks_the_actual_nested_room_path_for_tracked_files() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let nested = Room::init_with_workspace(project.join("ops/desk[1]"), Some(&project))?;
        worktree_git(
            &project,
            ["--literal-pathspecs", "add", "ops/desk[1]/board.md"],
        )?;
        worktree_git(&project, ["commit", "-m", "tracked room"])?;
        let Err(error) = Worktree::create(&nested, "tracked-room") else {
            panic!("created a worktree with a tracked room directory");
        };
        assert!(error.to_string().contains("ops/desk[1]"), "{error}");

        fs::create_dir(project.join(".roomia"))?;
        fs::write(project.join(".roomia/other"), "unrelated tracked file")?;
        worktree_git(&project, ["add", "-f", ".roomia/other"])?;
        worktree_git(&project, ["commit", "-m", "unrelated tracked directory"])?;
        for path in [project.join("ops/desk2"), dir.path().join("external-room")] {
            let room = Room::init_with_workspace(path, Some(&project))?;
            let job = Worktree::create(&room, "untracked-room")?;
            assert!(job.path.join(".roomia/other").is_file());
            job.remove()?;
        }
        Ok(())
    }

    #[test]
    fn reaps_dead_writers_with_or_without_a_birth_time() -> Result<()> {
        for has_birth in [true, false] {
            let dir = tempfile::tempdir()?;
            let room = Room::init(dir.path())?;
            let workspace = Workspace::lock(&room, Access::Shared)?;
            let dead = workspace.start(&room, "dead")?;
            let mut child = process::Command::new("/bin/sleep").arg("30").spawn()?;
            let birth = has_birth.then(|| jobs::process_birth(child.id())).flatten();
            workspace.update(false, |ledger, _| {
                ledger.calls[0].pid = child.id();
                ledger.calls[0].birth = birth;
                Ok(())
            })?;
            child.kill()?;
            child.wait()?;
            fs::write(room.path().join("abandoned"), "")?;
            let live = workspace.start(&room, "live")?;
            fs::write(room.path().join("live"), "")?;
            let report = live.finish()?;
            assert_eq!(report.changes.as_deref(), Some("live"));
            assert!(report.warning.is_none());
            assert_eq!(
                dead.finish().err().unwrap().to_string(),
                "workspace call tracking record is missing"
            );
        }
        Ok(())
    }

    #[test]
    fn reports_ambiguous_intervals_and_keeps_sole_writer_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        fs::write(room.path().join("before-peer"), "")?;
        let idle = workspace.start(&room, "idle")?;
        assert!(idle.finish()?.unchanged);

        let second = workspace.start(&room, "second")?;
        fs::write(room.path().join("during-overlap"), "")?;
        let report = second.finish()?;
        assert!(report.changes.is_none());
        assert!(!report.unchanged);
        assert!(report.warning.unwrap().contains("during-overlap"));

        fs::write(room.path().join("after-peer"), "")?;
        let report = first.finish()?;
        assert_eq!(report.changes.as_deref(), Some("after-peer\nbefore-peer"));
        let warning = report.warning.unwrap();
        assert!(warning.contains("another job") && warning.contains("during-overlap"));
        assert!(!warning.contains("idle"));
        assert!(!warning.contains("before-peer"));
        Ok(())
    }

    #[test]
    fn a_huge_ambiguous_interval_gives_a_bounded_warning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        let second = workspace.start(&room, "second")?;
        let name = "x".repeat(200);
        for n in 0..2_000 {
            fs::write(room.path().join(format!("{name}-{n:04}")), "")?;
        }
        let warning = second.finish()?.warning.unwrap();
        assert!(warning.len() < 2_000, "{} characters", warning.len());
        assert!(warning.contains("2000 paths: "), "{warning}");
        assert!(warning.contains(&format!("{name}-0000")), "{warning}");
        assert!(warning.contains("and 1995 more (see `git -C "), "{warning}");
        assert!(!warning.contains(&format!("{name}-0005")), "{warning}");
        assert!(first.finish()?.warning.unwrap().len() < 2_000);
        Ok(())
    }

    #[test]
    fn edits_to_the_same_file_outside_the_shared_interval_do_not_warn() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        let path = room.path().join("same-path");
        fs::write(&path, "first")?;
        let second = workspace.start(&room, "second")?;
        assert!(first.finish()?.warning.is_none());
        fs::write(&path, "second")?;
        let report = second.finish()?;
        assert_eq!(report.changes.as_deref(), Some("same-path"));
        assert!(report.warning.is_none());
        Ok(())
    }

    #[test]
    fn net_diff_drops_paths_that_were_reverted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        let temporary = room.path().join("temporary");
        fs::write(&temporary, "")?;
        let peer = workspace.start(&room, "peer")?;
        assert!(peer.finish()?.unchanged);
        fs::remove_file(temporary)?;
        let report = first.finish()?;
        assert!(report.unchanged);
        assert!(report.changes.is_none());
        assert!(report.warning.is_none());
        Ok(())
    }

    #[test]
    fn repeated_job_id_gets_a_new_participant_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "same")?;
        let peer = workspace.start(&room, "peer")?;
        let key = first.key.clone();
        fs::write(room.path().join("first"), "")?;
        first.finish()?;
        let second = workspace.start(&room, "same")?;
        assert_ne!(second.key, key);
        assert!(second.finish()?.unchanged);
        peer.finish()?;
        Ok(())
    }

    #[test]
    fn reused_job_id_keeps_the_original_overlap_label() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("workspace");
        fs::create_dir(&root)?;
        let first_room = Room::init_with_workspace(dir.path().join("first-room"), Some(&root))?;
        let second_room = Room::init_with_workspace(dir.path().join("second-room"), Some(&root))?;
        for room in [&first_room, &second_room] {
            let jobs = room.path().join("jobs");
            fs::create_dir(&jobs)?;
            fs::write(
                jobs.join("same.json"),
                serde_json::to_vec(&serde_json::json!({
                    "id": "same",
                    "chair": 1,
                    "agent": "codex",
                    "task": "fixture",
                    "started": "2026-12-01T00:00:00Z",
                    "status": "running",
                    "pid": process::id()
                }))?,
            )?;
        }
        let first_workspace = Workspace::lock(&first_room, Access::Shared)?;
        let second_workspace = Workspace::lock(&second_room, Access::Shared)?;
        let survivor = first_workspace.start(&first_room, "survivor")?;
        let first_peer = first_workspace.start(&first_room, "same")?;
        fs::write(root.join("overlap"), "")?;
        first_peer.finish()?;
        let second_peer = second_workspace.start(&second_room, "same")?;
        assert!(second_peer.finish()?.unchanged);

        let warning = survivor
            .finish()?
            .warning
            .context("missing overlap warning")?;
        assert!(
            warning.contains(first_room.path().to_str().unwrap()),
            "{warning}"
        );
        assert!(
            !warning.contains(second_room.path().to_str().unwrap()),
            "{warning}"
        );
        Ok(())
    }

    #[test]
    fn failed_capture_keeps_baseline_for_surviving_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let workspace = Workspace::lock(&room, Access::Shared)?;
        let first = workspace.start(&room, "first")?;
        fs::write(room.path().join("solo"), "")?;
        let second = workspace.start(&room, "second")?;
        fs::write(room.path().join("overlap"), "")?;
        let moved = dir.path().join("moved");
        fs::rename(room.path(), &moved)?;
        let report = second.finish()?;
        assert!(!report.unchanged);
        assert!(report.warning.unwrap().contains("Could not capture"));
        assert!(workspace.start(&room, "failed-to-start").is_err());
        fs::rename(moved, room.path())?;
        let report = first.finish()?;
        assert_eq!(report.changes.as_deref(), Some("solo"));
        assert!(report.warning.unwrap().contains("overlap"));
        Ok(())
    }
}
