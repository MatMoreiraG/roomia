use super::*;

impl Worktree {
    /// Fast-forwards the room branch to the candidate under the exclusive workspace lock.
    /// Refuses when the branch is no longer where the candidate was built, so an untested tree
    /// never lands. Uncommitted edits in the room checkout block only when they touch a path
    /// the landing changes; Git keeps the others as they are.
    #[cfg(test)]
    pub(crate) fn land(&self, room: &Room, candidate: &Candidate) -> Result<Landed, LandError> {
        self.land_on(room, candidate, None)
    }

    /// As `land`, with the room head `candidate` was built on, so a branch reset below it
    /// counts as moved.
    pub(crate) fn land_on(
        &self,
        room: &Room,
        candidate: &Candidate,
        parent: Option<&str>,
    ) -> Result<Landed, LandError> {
        let deliverables = if *candidate == Candidate::UpToDate {
            let paths = jobs::Jobs::new(room).declared_paths(&self.id);
            self.deliverable_paths(&paths)?
        } else {
            Vec::new()
        };
        self.land_with_deliverables(room, candidate, parent, &deliverables, None)
    }

    /// `parent` is the room head `candidate` was tested on. `turn` is the lock file of the merge
    /// queue's turn. The Git command that moves the branch keeps it locked until it exits, also
    /// when this process is killed meanwhile.
    pub(crate) fn land_with_deliverables(
        &self,
        room: &Room,
        candidate: &Candidate,
        parent: Option<&str>,
        deliverables: &[PathBuf],
        turn: Option<&File>,
    ) -> Result<Landed, LandError> {
        self.land_members(room, candidate, parent, deliverables, &[], turn)
    }

    /// Lands `commit`, the [`batch_candidate`] of the sealed `members` (#350), as
    /// [`Worktree::land_with_deliverables`] does. Under the workspace lock it also refuses when
    /// any member was cancelled or closed, or its checkout no longer holds exactly the commit it
    /// was sealed at.
    pub(crate) fn land_batch(
        room: &Room,
        members: &[(&Self, &str)],
        commit: &str,
        turn: &File,
    ) -> Result<Landed, LandError> {
        let (first, _) = members.first().context("a batch without jobs")?;
        let candidate = Candidate::Merge(commit.into());
        first.land_members(room, &candidate, None, &[], members, Some(turn))
    }

    /// `members` are the jobs of a batch, this one included, with their sealed commits.
    fn land_members(
        &self,
        room: &Room,
        candidate: &Candidate,
        parent: Option<&str>,
        deliverables: &[PathBuf],
        members: &[(&Self, &str)],
        turn: Option<&File>,
    ) -> Result<Landed, LandError> {
        if let Candidate::Conflict(paths) = candidate {
            return Err(LandError::Conflict(paths.clone()));
        }
        // Shared-checkout writers and backlog verification use the same lock.
        let _lock = Workspace::lock(room, Access::Exclusive)?;
        // Closed counts too: while this landing waited for the workspace lock (#343).
        let gone = |id: &str| {
            jobs::cancelled_record(room.path(), id) || jobs::closed_record(room.path(), id)
        };
        let cancelled = || {
            gone(&self.id)
                || members.iter().any(|(worktree, _)| gone(&worktree.id))
                || (jobs::cancellable() && jobs::check_cancelled().is_err())
        };
        let ensure_sealed = || -> Result<()> {
            for (worktree, head) in members {
                ensure!(
                    worktree.sealed_head()? == *head,
                    "the commit of job {} changed during the merge",
                    worktree.id
                );
                worktree.ensure_no_untracked_files(&[])?;
            }
            Ok(())
        };
        if cancelled() {
            return Err(LandError::Cancelled);
        }
        ensure_sealed()?;
        let allowed = if *candidate == Candidate::UpToDate {
            deliverables
        } else {
            &[]
        };
        self.ensure_no_untracked_files(allowed)?;
        let project = &self.project;
        let current = self.target_head()?;
        let unchanged = Landed {
            from: current.clone(),
            to: current.clone(),
        };
        if candidate.commit() == Some(current.as_str()) {
            return Ok(unchanged);
        }
        let merged: &str = match candidate {
            Candidate::Conflict(_) => unreachable!("conflicts returned above"),
            Candidate::UpToDate => {
                // Nothing moves, but the job's work must still be on the branch.
                let head = self.branch_head()?;
                if head == self.base
                    || head == current
                    || (self.unlanded_parents(&current)?.is_empty()
                        && holds_job_work(project, &self.base, &head, &current)?.is_some())
                {
                    return Ok(unchanged);
                }
                return Err(LandError::HeadMoved(current));
            }
            // The landed tree is the candidate's tree, so a branch that only moved along the
            // candidate's history still lands exactly what was tested. A branch reset below
            // the job's starting commit, or below the parent commit that was tested, would
            // bring dropped room commits back, so that counts as moved, and so does one that
            // no longer holds a parent's work.
            Candidate::FastForward(sha) => {
                let before_parent = match parent {
                    Some(parent) if parent != current => !is_ancestor(project, parent, &current)?,
                    _ => false,
                };
                if before_parent
                    || !is_ancestor(project, self.room_start(), &current)?
                    || !is_ancestor(project, &current, sha)?
                    || !self.unlanded_parents(&current)?.is_empty()
                {
                    return Err(LandError::HeadMoved(current));
                }
                sha
            }
            Candidate::Merge(sha) => {
                if git_text(project, &["rev-parse", "--verify", &format!("{sha}^1")])? != current {
                    return Err(LandError::HeadMoved(current));
                }
                sha
            }
        };
        if merged == current {
            return Ok(unchanged);
        }
        self.ensure_landable(&current, merged)?;
        ensure_sealed()?;
        // Under the jobs lock, which every cancel and close takes: one that came first is seen
        // here, and a later one finds the branch already moved.
        jobs::Jobs::new(room).locked(|| {
            if cancelled() {
                return Ok(Err(LandError::Cancelled));
            }
            // `current` was read before the landability checks and the wait for this lock; a
            // branch reset or switch since then still counts as moved. Git has no conditional
            // fast-forward, so the ref update itself cannot be atomic with this read.
            let head = match self.target_head() {
                Ok(head) => head,
                Err(error) => return Ok(Err(error)),
            };
            if head != current {
                return Ok(Err(LandError::HeadMoved(head)));
            }
            let args = [
                "merge",
                "--ff-only",
                "--no-autostash",
                "--no-overwrite-ignore",
                "--no-squash",
                // Nobody may be left to read what Git prints.
                "--quiet",
                "--",
                merged,
            ];
            worktree_git_holding(project, args, turn)?;
            Ok(Ok(()))
        })??;
        if git_text(project, &["symbolic-ref", "HEAD"])? != self.target
            || git_text(project, &["rev-parse", "HEAD"])? != merged
        {
            return Err(anyhow::anyhow!("the room branch did not reach the prepared merge").into());
        }
        Ok(Landed {
            from: current,
            to: merged.into(),
        })
    }

    /// The files the sealed job adds when they are all it changes and every one looks like
    /// junk an interrupted test run left behind: it lies in a `.tmp*` folder (what `tempfile`
    /// creates) or the room checkout's ignore rules exclude it. `None` when the job changes
    /// anything else, such as a tracked file (commit 954f75c landed only such folders).
    pub(crate) fn fixture_only_change(&self) -> Result<Option<Vec<String>>> {
        let head = self.sealed_head()?;
        let project = &self.project;
        let changed = |filter: Option<&str>| -> Result<Vec<String>> {
            let range = format!("{}..{head}", self.base);
            let mut args = vec!["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff"];
            args.extend(filter);
            args.extend([range.as_str(), "--"]);
            // The job's commits are only in the private Git directory until it lands.
            Ok(worktree_git(&self.common_git_dir, args)?
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect())
        };
        let added = changed(Some("--diff-filter=A"))?;
        if added.is_empty() || added.len() != changed(None)?.len() {
            return Ok(None);
        }
        let in_tmp_folder = |path: &str| {
            let mut parts = path.split('/');
            parts.next_back();
            parts.any(|part| part.starts_with(".tmp"))
        };
        let rest: Vec<_> = added.iter().filter(|path| !in_tmp_folder(path)).collect();
        if !rest.is_empty() {
            let mut input = Vec::new();
            for path in &rest {
                input.extend_from_slice(path.as_bytes());
                input.push(0);
            }
            let mut check = git_command(project);
            check
                .args(["check-ignore", "-z", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = check.spawn().context("could not run git check-ignore")?;
            let mut stdin = child
                .stdin
                .take()
                .context("git check-ignore has no stdin")?;
            // Write from another thread so a long answer cannot fill the pipe and stall both.
            let writer = std::thread::spawn(move || stdin.write_all(&input));
            let output = child.wait_with_output()?;
            writer
                .join()
                .map_err(|_| anyhow::anyhow!("writing to git check-ignore panicked"))??;
            // Exit 1 means no path is ignored.
            ensure!(
                matches!(output.status.code(), Some(0 | 1)),
                "git check-ignore failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let ignored = output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .count();
            if ignored != rest.len() {
                return Ok(None);
            }
        }
        Ok(Some(added))
    }

    /// Tracked paths with uncommitted or staged changes in the room checkout, for
    /// `land_when_dirty = "never"`.
    pub(crate) fn main_dirty_paths(&self) -> Result<Vec<String>> {
        Ok(dirty_tracked(&self.project)?
            .iter()
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    /// The job branch tip as recorded in the private Git directory. Reads only a ref, so it
    /// runs no Git configuration the job could have written.
    pub(super) fn branch_head(&self) -> Result<String> {
        git_text(
            &self.common_git_dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}^{{commit}}", self.branch),
            ],
        )
        .context("the job branch is missing")
    }

    /// The room branch head, after checking the room checkout is on the target branch and no
    /// Git operation is running there.
    fn target_head(&self) -> Result<String, LandError> {
        let project = &self.project;
        let output = git_command(project)
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .context("could not run git")?;
        match output.status.code() {
            Some(0) if output.stdout.trim_ascii_end() == self.target.as_bytes() => {}
            Some(0 | 1) => return Err(LandError::BranchSwitched),
            _ => {
                return Err(anyhow::anyhow!(
                    "git symbolic-ref failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )
                .into());
            }
        }
        let git_dir = PathBuf::from(git_text(project, &["rev-parse", "--absolute-git-dir"])?);
        ensure_idle(&git_dir).map_err(|error| LandError::Busy(format!("{error:#}")))?;
        let index_lock = git_dir.join("index.lock");
        if index_lock
            .try_exists()
            .context("could not check the Git index lock")?
        {
            return Err(LandError::Busy(format!(
                "{} exists; remove it after checking that no Git command is running",
                index_lock.display()
            )));
        }
        ensure_visible_index(project).map_err(|error| LandError::Busy(format!("{error:#}")))?;
        Ok(git_text(
            project,
            &["rev-parse", "--verify", "HEAD^{commit}"],
        )?)
    }

    /// Refuses when a dirty or staged tracked path in the room checkout is among the paths
    /// `current..merged` changes, or an untracked or ignored file stands where the landing
    /// adds a path. Untracked files are otherwise the room's own business (notes,
    /// deliverables). Git still refuses on its own whatever this misses.
    fn ensure_landable(&self, current: &str, merged: &str) -> Result<(), LandError> {
        let project = &self.project;
        let diff = worktree_git(
            project,
            [
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-status",
                current,
                merged,
            ],
        )?
        .stdout;
        let mut landed = BTreeSet::new();
        let mut added = Vec::new();
        let mut fields = diff
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty());
        while let (Some(state), Some(path)) = (fields.next(), fields.next()) {
            landed.insert(path.to_vec());
            if state == b"A" {
                added.push(path.to_vec());
            }
        }
        let dirty = overlapping(&dirty_tracked(project)?, &landed);
        if !dirty.is_empty() {
            return Err(LandError::MainDirty(dirty));
        }
        let mut blocked = BTreeSet::new();
        for path in &added {
            for (end, _) in path.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
                let parent = &path[..end];
                if !landed.contains(parent)
                    && entry(project, parent)?.is_some_and(|kind| !kind.is_dir())
                {
                    blocked.insert(parent.to_vec());
                }
            }
            let in_the_way = match entry(project, path)? {
                None => false,
                Some(kind) if kind.is_dir() => !worktree_git(
                    project,
                    [
                        OsStr::new("--literal-pathspecs"),
                        OsStr::new("ls-files"),
                        OsStr::new("-z"),
                        OsStr::new("--others"),
                        OsStr::new("--"),
                        &roomia_platform::fs::os_str_from_bytes(path),
                    ],
                )?
                .stdout
                .is_empty(),
                Some(_) => true,
            };
            if in_the_way {
                blocked.insert(path.clone());
            }
        }
        if !blocked.is_empty() {
            return Err(LandError::Untracked(
                blocked
                    .iter()
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect(),
            ));
        }
        Ok(())
    }

    pub(super) fn verify_objects(&self) -> Result<()> {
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

    pub(super) fn import_head(&self, head: &str) -> Result<()> {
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

    pub(super) fn commit_index(&self, message: &str) -> Result<()> {
        if !worktree_git(&self.path, ["diff", "--cached", "--name-only", "-z"])?
            .stdout
            .is_empty()
        {
            worktree_git(&self.path, ["commit", "-m", message])?;
        }
        Ok(())
    }

    /// Refuses when the checkout or the job branch no longer holds exactly `head`: what came later
    /// did not land, and the cleanup would delete it.
    fn ensure_still_at(&self, head: &str) -> Result<()> {
        for now in [
            git_text(&self.path, &["rev-parse", "HEAD"])?,
            self.branch_head()?,
        ] {
            ensure!(
                now == head,
                "its commit {now} is newer than the one that landed"
            );
        }
        Ok(())
    }

    pub(super) fn remove(&self, head: &str, deliverables: &[PathBuf]) -> Result<()> {
        ensure!(
            roomia_platform::fs::canonicalize(&self.path)? == self.path,
            "the job checkout path was redirected"
        );
        self.verify_admin()?;
        ensure_checkout_root(&self.path)?;
        self.ensure_still_at(head)?;
        for file in deliverables {
            let source = self.path.join(file);
            ensure!(
                roomia_platform::fs::canonicalize(&source)? == source,
                "the deliverable path was redirected"
            );
            fs::remove_file(source)?;
        }
        self.drop_empty_outbox();
        // The second force flag allows Git to remove ignored fixtures with their own .git.
        // Keep unharvested vault notes. With -X, a negated exclude protects the path.
        let keep_outbox = format!("!/{OUTBOX}");
        let clean = worktree_git(
            &self.path,
            ["clean", "-ffdX", "-e", &keep_outbox, "--", "."],
        );
        ensure_no_nested_git(&self.path)?;
        clean.context("could not clean ignored files in the job worktree")?;
        ensure!(
            status(&self.path, true)?.is_empty(),
            "files remain in the job worktree"
        );
        // Deleting the ignored files can take a while.
        self.ensure_still_at(head)?;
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

    /// Removes the checkout's outbox when it is empty (the harvest left it so), so the
    /// ignored folder does not count as a file left in the worktree. A folder still holding
    /// notes stays, and keeps the worktree.
    fn drop_empty_outbox(&self) {
        let _ = fs::remove_dir(self.path.join(OUTBOX));
    }

    /// Removes the private Git directory, the record and the pin once the checkout is gone, unless
    /// the job branch got a commit after `head` just before that.
    pub(super) fn remove_state(&self, head: &str) -> Result<()> {
        let now = self.branch_head()?;
        ensure!(
            now == head,
            "the job branch {} holds commit {now}, which is newer than the one that landed",
            self.branch
        );
        worktree_git(
            &self.project,
            ["update-ref", "-d", &self.base_ref, &self.base],
        )?;
        fs::remove_dir_all(&self.common_git_dir)?;
        match fs::remove_file(self.record_path()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        fs::remove_dir(
            self.common_git_dir
                .parent()
                .context("missing job state directory")?,
        )?;
        Ok(())
    }

    /// Classifies a worktree left in the state directory.
    pub(super) fn leftover_state(&self) -> Result<LeftoverState> {
        let head = self.branch_head()?;
        let tip = git_text(
            &self.project,
            &["rev-parse", "--verify", "--quiet", &self.target],
        )
        .ok();
        let imported = git_command(&self.project)
            .args(["cat-file", "-e", &format!("{head}^{{commit}}")])
            .output()?
            .status
            .success();
        let on_target = match tip {
            Some(tip) if imported => is_ancestor(&self.project, &head, &tip)?,
            _ => false,
        };
        if !on_target {
            return Ok(LeftoverState::Unmerged);
        }
        // Roomia runs Git in the checkout here, so repeat the tamper checks first.
        self.verified_head()?;
        self.drop_empty_outbox();
        Ok(if status(&self.path, true)?.is_empty() {
            LeftoverState::Merged
        } else {
            LeftoverState::Unsaved
        })
    }
}

/// Tracked paths with uncommitted or staged changes, from Git's own status.
/// Tracked files with uncommitted changes in the room checkout, the same reading a job's merge
/// makes before it lands (`Worktree::main_dirty_paths`). Used by the call preflight (comms C12).
pub fn room_checkout_dirty(room: &Room) -> Result<Vec<String>> {
    Ok(dirty_tracked(&room.workspace())?
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

pub(super) fn dirty_tracked(project: &Path) -> Result<BTreeSet<Vec<u8>>> {
    let output = worktree_git(
        project,
        [
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=dirty",
            "--no-renames",
        ],
    )?;
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|entry| entry.get(3..))
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// Paths in `paths` equal to, inside, or containing a path in `landed`.
fn overlapping(paths: &BTreeSet<Vec<u8>>, landed: &BTreeSet<Vec<u8>>) -> Vec<String> {
    paths
        .iter()
        .filter(|path| {
            let mut inside = path.to_vec();
            inside.push(b'/');
            landed.contains(*path)
                || path
                    .iter()
                    .enumerate()
                    .any(|(end, byte)| *byte == b'/' && landed.contains(&path[..end]))
                || landed
                    .range(inside.clone()..)
                    .next()
                    .is_some_and(|next| next.starts_with(&inside))
        })
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

fn entry(root: &Path, path: &[u8]) -> Result<Option<fs::FileType>> {
    match fs::symlink_metadata(root.join(roomia_platform::fs::path_from_bytes(path))) {
        Ok(meta) => Ok(Some(meta.file_type())),
        // A path below a regular file cannot exist; its parent is reported instead.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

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
    fn cleanup_preserves_nested_git_files_and_directories_even_when_status_is_clean() -> Result<()>
    {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(project)?;
        let job = Worktree::create(&room, "nested-git")?;
        let nested = job.path.join("subdir/.git");
        fs::create_dir(nested.parent().unwrap())?;
        fs::write(&nested, "user data")?;
        // The empty outbox is the only ignored entry; cleanup drops it before its own check.
        job.drop_empty_outbox();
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

    /// The commit arrives after the caller looked at the head, while it copies deliverables.
    #[test]
    fn cleanup_keeps_a_commit_made_after_the_one_that_landed() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(project)?;
        let job = Worktree::create(&room, "newer")?;
        let landed = commit_file(&job.path, "result", "landed")?;
        let later = commit_file(&job.path, "result", "later")?;

        let warning = job
            .cleanup_with_deliverables(&landed, &[])
            .expect("the checkout stays");
        assert!(
            warning.contains("newer than the one that landed"),
            "{warning}"
        );
        assert_worktree_retained(&job, &later)?;

        // One that came right before the checkout went is still in the private Git directory.
        job.remove(&later, &[])?;
        assert!(!job.path.exists());
        assert!(job.remove_state(&landed).is_err());
        assert_eq!(job.branch_head()?, later);

        job.remove_state(&later)?;
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn cleanup_keeps_unharvested_notes_and_untracked_files() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, ".gitignore", "scratch/\n")?;
        let room = Room::init(project)?;
        let job = Worktree::create(&room, "kept-files")?;
        let outbox = job.path.join(OUTBOX).join("note.md");
        let untracked = job.path.join("keep");
        let scratch = job.path.join("scratch");
        fs::write(&outbox, "note")?;
        fs::write(&untracked, "work")?;
        fs::create_dir(&scratch)?;
        fs::write(scratch.join("generated"), "fixture")?;

        let warning = job.cleanup().expect("the checkout still has files");
        assert!(
            warning.contains("files remain in the job worktree"),
            "{warning}"
        );
        assert!(!scratch.exists());
        assert_eq!(fs::read_to_string(outbox)?, "note");
        assert_eq!(fs::read_to_string(untracked)?, "work");
        Ok(())
    }

    #[test]
    fn land_refuses_when_the_room_branch_moved_after_the_candidate() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "moved")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("moved", &[".".into()])?;
        let current = room_head(&project)?;
        let candidate = job.candidate(&current)?;
        assert_eq!(candidate, Candidate::FastForward(head.clone()));
        assert_eq!(job.changed_paths(&head)?, [PathBuf::from("result")]);

        let moved = commit_file(&project, "room-result", "room work")?;
        match job.land(&room, &candidate) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, moved),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, moved);

        let merge = job.candidate(&moved)?;
        assert!(matches!(merge, Candidate::Merge(_)), "{merge:?}");
        let again = commit_file(&project, "room-more", "more room work")?;
        match job.land(&room, &merge) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, again),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, again);
        assert!(!project.join("result").exists());

        let merge = job.candidate(&again)?;
        let landed = job.land(&room, &merge)?;
        assert_eq!(landed.from, again);
        assert_eq!(Some(landed.to.as_str()), merge.commit());
        assert_eq!(room_head(&project)?, landed.to);
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", "HEAD"])?,
            format!("{again} {head}")
        );
        assert_eq!(fs::read_to_string(project.join("result"))?, "job work");
        // Landing again changes nothing.
        assert_eq!(job.land(&room, &Candidate::UpToDate)?.to, landed.to);
        assert!(job.cleanup().is_none());
        assert_worktree_removed(&job);
        Ok(())
    }

    #[test]
    fn fast_forward_refuses_a_room_branch_reset_below_the_job_start() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let older = room_head(&project)?;
        let base = commit_file(&project, "room-result", "room work")?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "reset")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("reset", &[".".into()])?;
        let candidate = job.candidate(&base)?;
        assert_eq!(candidate, Candidate::FastForward(head));
        worktree_git(&project, ["reset", "-q", "--hard", &older])?;
        match job.land(&room, &candidate) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, older),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, older);
        assert!(!project.join("room-result").exists());
        Ok(())
    }

    #[test]
    fn fast_forward_refuses_a_room_branch_reset_below_the_tested_parent() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "reset-parent")?;
        let older = commit_file(&project, "first", "kept")?;
        let tested = commit_file(&project, "second", "discarded")?;
        let repo = project.to_str().context("utf-8 test path")?;
        worktree_git(
            &job.path,
            ["fetch", "-q", "--no-write-fetch-head", "--", repo, &tested],
        )?;
        worktree_git(&job.path, ["merge", "-q", "--ff-only", &tested])?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("reset-parent", &[".".into()])?;
        let candidate = job.candidate(&tested)?;
        assert_eq!(candidate, Candidate::FastForward(head.clone()));

        worktree_git(&project, ["reset", "-q", "--hard", &older])?;
        match job.land_on(&room, &candidate, Some(&tested)) {
            Err(LandError::HeadMoved(at)) => assert_eq!(at, older),
            other => panic!("{other:?}"),
        }
        assert_eq!(room_head(&project)?, older);
        assert!(!project.join("second").exists());
        assert!(!project.join("result").exists());

        worktree_git(&project, ["reset", "-q", "--hard", &tested])?;
        let landed = job.land_with_deliverables(&room, &candidate, Some(&tested), &[], None)?;
        assert_eq!(landed.from, tested);
        assert_eq!(landed.to, head);
        assert_eq!(room_head(&project)?, head);
        Ok(())
    }

    #[test]
    fn landing_keeps_unrelated_dirty_and_staged_edits() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, "notes", "committed notes\n")?;
        commit_file(&project, "staged", "old\n")?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "disjoint")?;
        fs::write(job.path.join("seed"), "job seed")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("disjoint", &[".".into()])?;
        let current = commit_file(&project, "room-result", "room work")?;

        let dirty: &[u8] = b"local edit\r\nwithout a final newline \xff";
        fs::write(project.join("notes"), dirty)?;
        fs::write(project.join("staged"), "staged edit\n")?;
        worktree_git(&project, ["add", "--", "staged"])?;
        fs::write(project.join("scratch"), "untracked room file")?;
        // The direct path keeps the strict rule.
        let error = job.finish(&room, "disjoint").unwrap_err().to_string();
        assert!(
            error.contains("the room checkout has uncommitted changes"),
            "{error}"
        );
        assert_eq!(room_head(&project)?, current);

        let candidate = job.candidate(&current)?;
        assert!(matches!(candidate, Candidate::Merge(_)), "{candidate:?}");
        let landed = job.land(&room, &candidate)?;
        assert_eq!(room_head(&project)?, landed.to);
        assert_eq!(
            git_text(&project, &["show", "-s", "--format=%P", "HEAD"])?,
            format!("{current} {head}")
        );
        assert_eq!(fs::read(project.join("notes"))?, dirty);
        assert_eq!(
            git_text(&project, &["diff", "--cached", "--name-only"])?,
            "staged"
        );
        assert_eq!(fs::read_to_string(project.join("staged"))?, "staged edit\n");
        assert_eq!(git_text(&project, &["show", "HEAD:staged"])?, "old");
        assert_eq!(fs::read_to_string(project.join("seed"))?, "job seed");
        assert_eq!(fs::read_to_string(project.join("result"))?, "job work");
        assert_eq!(
            fs::read_to_string(project.join("scratch"))?,
            "untracked room file"
        );
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn dirty_or_staged_landed_paths_block_with_main_dirty() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "dirty")?;
        fs::write(job.path.join("seed"), "job seed")?;
        fs::write(job.path.join("result"), "job work")?;
        let head = job.seal("dirty", &[".".into()])?;
        let current = room_head(&project)?;
        let candidate = job.candidate(&current)?;

        fs::write(project.join("seed"), "room edit")?;
        match job.land(&room, &candidate) {
            Err(LandError::MainDirty(paths)) => assert_eq!(paths, ["seed"]),
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read_to_string(project.join("seed"))?, "room edit");
        assert_eq!(room_head(&project)?, current);
        assert_eq!(job.main_dirty_paths()?, ["seed"]);

        worktree_git(&project, ["add", "--", "seed"])?;
        let error = job.land(&room, &candidate).unwrap_err();
        assert!(matches!(&error, LandError::MainDirty(paths) if paths == &["seed"]));
        assert!(error.to_string().contains("seed"), "{error}");
        assert_eq!(room_head(&project)?, current);

        worktree_git(&project, ["reset", "-q", "--hard"])?;
        job.land(&room, &candidate)?;
        assert_eq!(room_head(&project)?, head);
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn untracked_files_where_the_landing_adds_paths_are_refused() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "untracked")?;
        fs::write(job.path.join("new"), "job file")?;
        fs::create_dir(job.path.join("dir"))?;
        fs::write(job.path.join("dir/inner"), "job inner")?;
        fs::write(job.path.join("build.log"), "job log")?;
        let head = job.seal("untracked", &[".".into()])?;
        let candidate = job.candidate(&room_head(&project)?)?;
        let blocked = |expected: &[&str]| -> Result<()> {
            match job.land(&room, &candidate) {
                Err(LandError::Untracked(paths)) => assert_eq!(paths, expected),
                other => panic!("{other:?}"),
            }
            assert_eq!(room_head(&project)?, job.base);
            Ok(())
        };

        fs::write(project.join("new"), "room scratch")?;
        blocked(&["new"])?;
        assert_eq!(fs::read_to_string(project.join("new"))?, "room scratch");
        fs::remove_file(project.join("new"))?;

        fs::write(project.join("dir"), "room file where a directory lands")?;
        blocked(&["dir"])?;
        fs::remove_file(project.join("dir"))?;

        fs::create_dir(project.join("dir"))?;
        fs::write(project.join("dir/inner"), "room inner")?;
        fs::write(project.join("dir/unrelated"), "room file next to it")?;
        blocked(&["dir/inner"])?;
        fs::remove_file(project.join("dir/inner"))?;

        fs::write(project.join(".git/info/exclude"), "*.log\n")?;
        fs::write(project.join("build.log"), "ignored room log")?;
        blocked(&["build.log"])?;
        fs::remove_file(project.join("build.log"))?;

        job.land(&room, &candidate)?;
        assert_eq!(room_head(&project)?, head);
        assert_eq!(
            fs::read_to_string(project.join("dir/unrelated"))?,
            "room file next to it"
        );
        assert!(job.cleanup().is_none());
        Ok(())
    }
}
