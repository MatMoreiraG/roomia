use super::*;

/// Creates the outbox folder in the checkout at `path` and lists it in the file Git names for
/// `info/exclude` there (in a worktree `.git` is a file, so the path comes from `--git-path`).
pub(super) fn prepare_outbox(path: &Path) -> Result<()> {
    let exclude = path.join(git_text(
        path,
        &["rev-parse", "--git-path", "info/exclude"],
    )?);
    if let Some(parent) = exclude.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = match fs::read_to_string(&exclude) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("could not read the Git exclude file"),
    };
    let line = format!("/{OUTBOX}/");
    if !existing.lines().any(|known| known.trim() == line) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&exclude)
            .with_context(|| format!("could not open {}", exclude.display()))?;
        let sep = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        writeln!(file, "{sep}{line}")?;
    }
    fs::create_dir_all(path.join(OUTBOX))?;
    Ok(())
}

impl Worktree {
    #[cfg(test)]
    pub(crate) fn create(room: &Room, id: &str) -> Result<Self> {
        Self::create_from(room, id, None)
    }

    /// Like [`Worktree::create`], but with `saved` the checkout starts from the saved work of an
    /// earlier job (`from_saved`, C13): the branch starts at `saved.commit` and the job keeps
    /// that job's `saved.base` as its starting commit, so the merge queue lands both jobs' work.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn create_from(room: &Room, id: &str, saved: Option<&SavedStart>) -> Result<Self> {
        Self::create_with(room, id, saved, &[])
    }

    /// Like [`Worktree::create_from`], but without `saved` the checkout starts from the room
    /// branch merged with the pinned commits of `parents` (see [`pin_parents`]), oldest first.
    /// When they do not merge cleanly it starts from the room branch alone, with no parents.
    /// With `saved` the job inherits that job's parents, whose work its commit holds.
    pub(crate) fn create_with(
        room: &Room,
        id: &str,
        saved: Option<&SavedStart>,
        parents: &[Parent],
    ) -> Result<Self> {
        let project = roomia_platform::fs::canonicalize(room.workspace())?;
        ensure_checkout_root(&project)?;
        let target = git_text(&project, &["symbolic-ref", "HEAD"])
            .context("worktree mode needs a checked-out branch")?;
        let head = git_text(&project, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        let (base, start, room_base, parents) = match saved {
            Some(saved) => {
                ensure!(
                    is_commit_id(&saved.base) && is_commit_id(&saved.commit),
                    "job {} has no saved work",
                    saved.job
                );
                let commit = git_text(
                    &project,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{}^{{commit}}", saved.commit),
                    ],
                )
                .ok()
                .filter(|commit| *commit == saved.commit)
                .with_context(|| format!("job {} has no saved work", saved.job))?;
                // A start that holds pending work is not on the room branch before that lands.
                let room_base = if saved.parents.is_empty() {
                    None
                } else {
                    Some(git_text(&project, &["merge-base", &saved.base, &head])?)
                };
                ensure!(
                    is_ancestor(&project, room_base.as_ref().unwrap_or(&saved.base), &head)?
                        && is_ancestor(&project, &saved.base, &commit)?,
                    "the saved work of job {} no longer starts from the room branch",
                    saved.job
                );
                (saved.base.clone(), commit, room_base, saved.parents.clone())
            }
            None => match stack(room, &project, id, &head, parents) {
                Ok(Some((start, parents))) => (start.clone(), start, Some(head), parents),
                Ok(None) => (head.clone(), head, None, Vec::new()),
                Err(error) => {
                    eprintln!("roomia: job {id} starts without the pending work: {error:#}");
                    (head.clone(), head, None, Vec::new())
                }
            },
        };
        ensure_untracked_room(room, &project, &base)?;
        let (shared_git_dir, shared_objects) = shared_git(&project)?;
        let directory = state::directory("worktrees")?;
        let Layout {
            project,
            path,
            common_git_dir,
            branch,
            base_ref,
        } = Layout::in_directory(room, id, project, &directory)?;
        let job_dir = path
            .parent()
            .context("missing job state directory")?
            .to_owned();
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
                    OsStr::new(&start),
                ],
            )?;
            let git_dir = PathBuf::from(git_text(&path, &["rev-parse", "--absolute-git-dir"])?);
            prepare_outbox(&path)?;
            let worktree = Self {
                path: path.clone(),
                id: id.into(),
                git_dir,
                common_git_dir: common_git_dir.clone(),
                shared_git_dir,
                shared_objects,
                alternates,
                project: project.clone(),
                target,
                branch: branch.clone(),
                base: base.clone(),
                base_ref: base_ref.clone(),
                room_base,
                parents,
                dropped: Vec::new(),
                replayed_from: None,
                replay: None,
                resolutions: Vec::new(),
                jobs: Some(jobs::Jobs::new(room)),
            };
            worktree.save(&worktree.record_path())?;
            Ok(worktree)
        })();
        if setup.is_err() {
            let _ = fs::remove_dir_all(&job_dir);
            if pinned {
                let _ = worktree_git(&project, ["update-ref", "-d", &base_ref, &base]);
            }
        }
        setup.with_context(|| format!("creating worktree {} on {branch}", path.display()))
    }

    /// Where `create` saves the record that [`Worktree::load`] reads.
    pub(crate) fn record_path(&self) -> PathBuf {
        self.path.with_file_name(RECORD)
    }

    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// The commit the job started from, with the work of its [`Worktree::parents`].
    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    pub(crate) fn merge_source(&self) -> MergeSource {
        MergeSource {
            base: self.base.clone(),
            target: self.target.clone(),
        }
    }

    /// Writes the fields needed to reattach to this worktree. `create` already saves to
    /// [`Worktree::record_path`], which is outside every sandbox mount.
    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        let record = Record {
            version: RECORD_VERSION,
            worktree: self,
        };
        atomic_write(path, &serde_json::to_vec_pretty(&record)?)
            .with_context(|| format!("could not save worktree record {}", path.display()))
    }

    /// Reattaches to the worktree that `create(room, id)` made, for example after a crash.
    /// Every path must still be the one derived from the room and the job id, the object
    /// alternates must still point at the project's objects only, and the project must still
    /// pin the starting commit.
    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn load(room: &Room, id: &str) -> Result<Self> {
        let layout = Layout::new(room, id)?;
        let mut worktree = Self::load_at(&layout, id)?;
        worktree.jobs = Some(jobs::Jobs::new(room));
        Ok(worktree)
    }

    pub(super) fn load_at(layout: &Layout, id: &str) -> Result<Self> {
        let record_path = layout.job_dir().join(RECORD);
        ensure!(
            fs::symlink_metadata(&record_path)
                .with_context(|| format!("no worktree record for job {id}"))?
                .is_file(),
            "worktree record {} must be a regular file",
            record_path.display()
        );
        let record: Record<Self> = serde_json::from_slice(&fs::read(&record_path)?)
            .with_context(|| format!("invalid worktree record {}", record_path.display()))?;
        ensure!(
            record.version == RECORD_VERSION,
            "unsupported worktree record version {}",
            record.version
        );
        let worktree = record.worktree;
        worktree.verify_layout(layout, id)?;
        ensure_checkout_root(&layout.project)?;
        let (shared_git_dir, shared_objects) = shared_git(&layout.project)?;
        ensure!(
            worktree.shared_git_dir == shared_git_dir && worktree.shared_objects == shared_objects,
            "the project's Git directory moved since the job started"
        );
        let alternates = fs::read(layout.common_git_dir.join("objects/info/alternates"))
            .context("the job worktree lost its object alternates")?;
        ensure!(
            alternates == worktree.alternates
                && alternates
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                    .all(|line| {
                        roomia_platform::fs::canonicalize(roomia_platform::fs::path_from_bytes(
                            line,
                        ))
                        .is_ok_and(|path| path == shared_objects)
                    }),
            "the job changed its Git object alternates"
        );
        let pinned = git_text(
            &layout.project,
            &["rev-parse", "--verify", "--quiet", &worktree.base_ref],
        )
        .ok();
        // A replay that stopped halfway can have moved the pin already.
        let replayed = worktree.replay.as_ref().map(|replay| &replay.base);
        ensure!(
            is_commit_id(&worktree.base)
                && pinned.is_some()
                && (pinned.as_ref() == Some(&worktree.base) || pinned.as_ref() == replayed),
            "the project no longer pins the job's starting commit at {}",
            worktree.base_ref
        );
        Ok(worktree)
    }

    pub(super) fn verify_layout(&self, layout: &Layout, id: &str) -> Result<()> {
        ensure!(
            self.id == id
                && self.path == layout.path
                && self.common_git_dir == layout.common_git_dir
                && self.branch == layout.branch
                && self.base_ref == layout.base_ref
                && self.project == layout.project,
            "the worktree record does not belong to job {id} in this room"
        );
        ensure!(
            self.git_dir.parent() == Some(&layout.common_git_dir.join("worktrees"))
                && self.git_dir.components().collect::<PathBuf>() == self.git_dir,
            "the worktree record points at an unexpected Git admin directory"
        );
        ensure!(
            self.target.starts_with("refs/heads/"),
            "the worktree record names an invalid target branch"
        );
        Ok(())
    }

    pub(crate) fn snapshot(&self) -> Result<WorkspaceDiff> {
        WorkspaceDiff::capture(&self.path, None).context("could not snapshot the job worktree")
    }

    /// The checkout as the job got it, for [`Worktree::report`] on everything it changed.
    pub(crate) fn started(&self) -> WorkspaceDiff {
        WorkspaceDiff::clean(self.base.clone())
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

    /// What a failed call says about the checkout it keeps: the Git steps when it holds work to
    /// save, else one line. Both start alike, so readers of job records see a kept checkout.
    pub(crate) fn after_failure(&self) -> String {
        // Anything that cannot be checked counts as work to save.
        let nothing = self.parents.is_empty()
            && matches!(self.verified_head(), Ok(head) if head == self.base)
            && matches!(self.stop_paths(), Ok((paths, nested))
                if paths.is_empty() && nested.is_empty());
        if nothing {
            format!(
                "Job worktree retained at {} (nothing to save). Git steps: `roomia job {} \
                 --recover`.",
                shell_quote(&self.path.to_string_lossy()),
                self.id()
            )
        } else {
            self.recovery()
        }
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
        let pending: String = self
            .parents
            .iter()
            .map(|parent| {
                format!(
                    "\nThe branch also holds the work of job {} at {}: merge it only once that \
                     job has landed.",
                    parent.job, parent.commit
                )
            })
            .collect();
        format!(
            "Job worktree retained at {worktree} on {branch}.\n\
             Inspect it with `git -C {worktree} status`.\n\
             If there are job changes to save, review them, then run `git -C {worktree} add -A` \
             and `git -C {worktree} commit -m 'Save chair work'`.\n\
             Once the room checkout is clean, run `git -C {project} switch -- {target}` \
             and `git -C {project} -c fetch.fsckObjects=true fetch --no-tags -- {private_git} {branch}:{branch}` \
             and `git -C {project} merge --no-autostash --no-overwrite-ignore -- {branch}`. \
             Resolve any conflicts before removing the worktree. Once recovered, release the starting \
             commit with `git -C {project} update-ref -d {base_ref} {}`.{pending}",
            self.base,
        )
    }
}

pub(super) fn ensure_untracked_room(room: &Room, project: &Path, base: &str) -> Result<()> {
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

pub(super) fn ensure_no_nested_git(root: &Path) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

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
        assert!(
            error.to_string().replace('\\', "/").contains("ops/desk[1]"),
            "{error}"
        );

        fs::create_dir(project.join(".roomia"))?;
        fs::write(project.join(".roomia/other"), "unrelated tracked file")?;
        worktree_git(&project, ["add", "-f", ".roomia/other"])?;
        worktree_git(&project, ["commit", "-m", "unrelated tracked directory"])?;
        for path in [project.join("ops/desk2"), dir.path().join("external-room")] {
            let room = Room::init_with_workspace(path, Some(&project))?;
            let job = Worktree::create(&room, "untracked-room")?;
            assert!(job.path.join(".roomia/other").is_file());
            job.remove(&job.base, &[])?;
        }
        Ok(())
    }

    #[test]
    fn saved_worktree_loads_and_refuses_changed_alternates() -> Result<()> {
        let (dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "saved")?;
        let record = job.record_path();
        assert!(record.is_file());
        assert_eq!(
            job_checkout(&room, "saved").as_deref(),
            Some(job.path.as_path())
        );
        assert_eq!(job_checkout(&room, "missing"), None);
        let head = commit_file(&job.path, "result", "job work")?;
        let loaded = Worktree::load(&room, "saved")?;
        assert_eq!(serde_json::to_value(&loaded)?, serde_json::to_value(&job)?);
        let copy = dir.path().join("copy.json");
        job.save(&copy)?;
        assert_eq!(fs::read(&copy)?, fs::read(&record)?);
        let refused = |expected: &str| {
            let Err(error) = Worktree::load(&room, "saved") else {
                panic!("loaded a changed worktree, expected {expected}");
            };
            let error = format!("{error:#}");
            assert!(error.contains(expected), "{error}");
        };

        let alternates = job.common_git_dir.join("objects/info/alternates");
        fs::write(&alternates, b"/elsewhere\n")?;
        refused("alternates");
        // A record rewritten to match the changed file is refused too.
        let elsewhere = dir.path().join("elsewhere/objects");
        fs::create_dir_all(&elsewhere)?;
        let changed = format!("{}\n", elsewhere.display()).into_bytes();
        fs::write(&alternates, &changed)?;
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record)?)?;
        value["alternates"] = serde_json::to_value(&changed)?;
        fs::write(&record, serde_json::to_vec(&value)?)?;
        refused("alternates");
        fs::write(&alternates, &job.alternates)?;
        fs::copy(&copy, &record)?;

        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record)?)?;
        value["target"] = "refs/heads/other".into();
        value["id"] = "other".into();
        fs::write(&record, serde_json::to_vec(&value)?)?;
        refused("does not belong to job saved");
        fs::copy(&copy, &record)?;

        worktree_git(&project, ["update-ref", "-d", &job.base_ref])?;
        refused("no longer pins");
        worktree_git(&project, ["update-ref", &job.base_ref, &job.base])?;

        let loaded = Worktree::load(&room, "saved")?;
        assert!(loaded.finish(&room, "saved")?.is_none());
        assert_eq!(room_head(&project)?, head);
        assert_worktree_removed(&job);
        assert!(!record.exists());
        refused("no worktree record");
        Ok(())
    }
}
