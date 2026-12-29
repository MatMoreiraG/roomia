use super::*;

/// Where a seal may take new files from: anything inside `folders` and exactly the `files`.
pub(super) struct Declared {
    pub(super) folders: Vec<crate::plan::Area>,
    pub(super) files: Vec<PathBuf>,
}

impl Declared {
    pub(super) fn new(
        project: &Path,
        paths: &[String],
        access: Option<&crate::access::JobAccess>,
    ) -> Self {
        let mut declared = Self {
            folders: declared_areas(project, paths),
            files: Vec::new(),
        };
        // `shared` holds the declared edits of hot files (`mod.rs`, `crates/NOTES.md`...).
        let written = access.into_iter().flat_map(|access| {
            access
                .edit
                .iter()
                .chain(&access.moved)
                .chain(&access.shared)
        });
        for raw in written {
            let Ok(area) = crate::plan::Area::parse(project, raw) else {
                continue;
            };
            if raw.ends_with('/') || area.parts().is_empty() {
                declared.folders.push(area);
            } else {
                declared.files.push(area.parts().iter().collect());
            }
        }
        declared
    }

    pub(super) fn covers(&self, path: &Path) -> bool {
        inside_areas(path, &self.folders) || self.files.iter().any(|file| file == path)
    }
}

impl Worktree {
    /// Seals, prepares and lands the job in one step, then removes the worktree. Returns a
    /// cleanup warning; a blocked merge is an error that ends with the recovery text.
    pub(crate) fn finish(&self, room: &Room, id: &str) -> Result<Option<String>> {
        let (head, deliverables) = self.integrate(room, id).map_err(|error| {
            anyhow::anyhow!("Automatic merge blocked: {error:#}\n{}", self.recovery())
        })?;
        Ok(self.cleanup_with_deliverables(&head, &deliverables))
    }

    /// Returns the sealed head that landed and the deliverables already copied to the room.
    pub(super) fn integrate(&self, room: &Room, id: &str) -> Result<(String, Vec<PathBuf>)> {
        let paths = jobs::Jobs::new(room).declared_paths(id);
        let head = self.seal(id, &paths)?;
        // The direct path keeps today's rule (`land_when_dirty = "never"`): any uncommitted
        // tracked change in the room checkout blocks. `land` alone blocks only on the paths
        // the landing changes.
        ensure!(
            self.main_dirty_paths()?.is_empty(),
            "the room checkout has uncommitted changes"
        );
        // Without a queue in front, rebuild when the room branch advances before landing.
        let mut attempts = 0;
        loop {
            let current = git_text(&self.project, &["rev-parse", "--verify", "HEAD^{commit}"])?;
            let candidate = self.candidate(&current)?;
            match self.land_on(room, &candidate, Some(&current)) {
                Ok(landed) if landed.from == landed.to => {
                    let deliverables = self.deliverable_paths(&paths)?;
                    self.keep_deliverables(room, &deliverables)?;
                    return Ok((head, deliverables));
                }
                Ok(_) => return Ok((head, Vec::new())),
                Err(LandError::HeadMoved(_)) if attempts < 2 => attempts += 1,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// [`Worktree::cleanup_with_deliverables`] for the commit the job branch holds now.
    pub(crate) fn cleanup(&self) -> Option<String> {
        match self.branch_head() {
            Ok(head) => self.cleanup_with_deliverables(&head, &[]),
            Err(error) => Some(format!("{error:#}")),
        }
    }

    /// Removes the worktree, its private Git directory and the starting-commit pin after the
    /// job was accepted with the commit `head`, and the untracked files already preserved by
    /// [`Worktree::keep_deliverables`]. Returns a warning, with the manual steps, when something
    /// stays behind. No lock stops a commit in the checkout, so a newer one is looked for again
    /// right before the checkout goes and, once nobody can commit there, before its commits go.
    pub(crate) fn cleanup_with_deliverables(
        &self,
        head: &str,
        deliverables: &[PathBuf],
    ) -> Option<String> {
        if let Err(error) = self.remove(head, deliverables) {
            return Some(format!(
                "Merged into {}, but kept worktree {} and branch {}: {error:#}\n{}\
                 After saving remaining files, run `git -C {} worktree remove -- {}`. \
                 Then remove the private Git directory and run `git -C {} update-ref -d {} {}`.",
                self.target,
                self.path.display(),
                self.branch,
                self.review_note(),
                shell_quote(&self.common_git_dir.to_string_lossy()),
                shell_quote(&self.path.to_string_lossy()),
                shell_quote(&self.project.to_string_lossy()),
                shell_quote(&self.base_ref),
                self.base,
            ));
        }
        self.remove_state(head).err().map(|error| {
            format!(
                "Merged and removed the checkout. Cleanup of Git state at {} failed: {error:#}",
                self.common_git_dir.display()
            )
        })
    }

    /// The tamper checks to pass before any host Git runs in the checkout after an agent.
    pub(crate) fn verify_git(&self) -> Result<()> {
        self.verify_admin()?;
        self.verify_objects()
    }

    /// The job can write its own admin directory. Roomia runs Git there outside the
    /// sandbox, so refuse when the job redirected it or planted per-worktree config
    /// (filters, hooks, fsmonitor) that Git would execute.
    pub(crate) fn verify_admin(&self) -> Result<()> {
        let common = fs::read_to_string(self.git_dir.join("commondir"))
            .context("the job worktree lost its commondir file")?;
        ensure!(
            roomia_platform::fs::canonicalize(self.git_dir.join(common.trim()))
                .is_ok_and(|dir| dir == self.common_git_dir),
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
        // Worktrees are made only for checkouts without submodules, so a Git link came from the
        // job. A plain `git status` in the checkout, as the recovery text suggests, would run
        // Git inside that repository with its configuration.
        // The starting commit has neither, so a diff against it finds every committed link
        // without listing the whole tree. On the command line, `--ignore-submodules=none` wins
        // over a `.gitmodules` that would hide one.
        let committed = worktree_git(
            &self.path,
            [
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--ignore-submodules=none",
                &self.base,
                "HEAD",
            ],
        )?;
        ensure!(
            !self.path.join(".gitmodules").exists()
                && !committed
                    .stdout
                    .split(|byte| *byte == 0)
                    .any(|field| field.starts_with(b":") && field.get(8..15) == Some(b"160000 "))
                && self.staged_gitlinks()?.is_empty(),
            "the job put a Git repository (a submodule) in its checkout"
        );
        Ok(())
    }

    /// Paths with a Git link in the index, conflict stages included.
    fn staged_gitlinks(&self) -> Result<Vec<PathBuf>> {
        let output = worktree_git(&self.path, ["ls-files", "--stage", "-z"])?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| entry.starts_with(b"160000 "))
            .filter_map(|entry| {
                let tab = entry.iter().position(|byte| *byte == b'\t')?;
                Some(roomia_platform::fs::path_from_bytes(&entry[tab + 1..]).into_owned())
            })
            .collect())
    }

    /// Puts back the HEAD version of each path roomia's own `git add` just recorded as a Git
    /// link (a tracked path the job replaced with a repository) and returns them, to be kept
    /// out of the commit as leftovers.
    pub(super) fn unstage_gitlinks(&self) -> Result<Vec<PathBuf>> {
        let links = self.staged_gitlinks()?;
        if !links.is_empty() {
            let mut args: Vec<&OsStr> = ["--literal-pathspecs", "reset", "-q", "HEAD", "--"]
                .map(OsStr::new)
                .to_vec();
            args.extend(links.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        Ok(links)
    }

    /// Checks that the job did not tamper with the Git state Roomia is about to use outside
    /// the sandbox, then commits the job's uncommitted changes to tracked files. An untracked
    /// file is committed only when the call declared it: inside the workspace `paths`, inside
    /// an `access.edit` or `access.move` folder, or equal to a path named there. Every other
    /// one stays in the checkout, and the job does not land until the leader reviews it.
    /// Returns the job head.
    pub(crate) fn seal(&self, id: &str, paths: &[String]) -> Result<String> {
        self.verified_head()?;
        if !status(&self.path, false)?.is_empty() {
            self.commit_uncommitted(id, paths)?;
        }
        self.sealed_head()
    }

    /// Remembers the job's own files before a formatter runs in the checkout: those that differ
    /// from the commit it started from or from HEAD, and the untracked ones. `None` when the job
    /// changed nothing. Call [`Worktree::verify_git`] first.
    pub(crate) fn before_format(&self) -> Result<Option<Unformatted>> {
        // After a conflict resolution, `base..HEAD` also holds the room's work.
        let head = git_text(&self.path, &["rev-parse", "HEAD"])?;
        let start = self.resolved_on(&head)?.unwrap_or(&self.base);
        let mut paths = changed_in_checkout(&self.path, Some(start))?;
        if paths.is_empty() {
            return Ok(None);
        }
        paths.extend(changed_in_checkout(&self.path, None)?);
        let mut files = BTreeMap::new();
        for path in paths {
            let file = self.path.join(&path);
            let before = match fs::symlink_metadata(&file) {
                Ok(meta) if meta.is_file() => Before::File(fs::read(&file)?, meta.permissions()),
                Ok(_) => Before::Other,
                Err(_) => Before::Absent,
            };
            files.insert(path, before);
        }
        Ok(Some(Unformatted(files)))
    }

    /// Puts back every file the formatter touched that is not the job's: tracked ones as HEAD
    /// holds them, and new ones are removed. Ignored files stay. With `discard`, the job's own
    /// files also get back the content they had before.
    pub(crate) fn after_format(&self, before: &Unformatted, discard: bool) -> Result<()> {
        self.verify_git()?;
        let root = roomia_platform::fs::canonicalize(&self.path)?;
        // A folder the formatter turned into a link must not lead a write out of the checkout.
        let inside = |file: &Path| {
            file.parent()
                .and_then(|parent| roomia_platform::fs::canonicalize(parent).ok())
                .is_some_and(|parent| parent.starts_with(&root))
        };
        for (path, state) in &before.0 {
            let file = self.path.join(path);
            match state {
                Before::File(content, permissions) if discard => {
                    let meta = fs::symlink_metadata(&file);
                    if meta.as_ref().is_ok_and(|meta| meta.is_file())
                        && fs::read(&file)? == *content
                    {
                        continue;
                    }
                    if let Some(parent) = file.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    ensure!(inside(&file), "{} left the checkout", path.display());
                    if meta.is_ok() {
                        fs::remove_file(&file)?;
                    }
                    fs::write(&file, content)?;
                    fs::set_permissions(&file, permissions.clone())?;
                }
                // The job deleted it: the formatter does not bring it back.
                Before::Absent if inside(&file) && fs::symlink_metadata(&file).is_ok() => {
                    fs::remove_file(&file)?;
                }
                _ => {}
            }
        }
        let tracked = worktree_git(
            &self.path,
            [
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--ignore-submodules=dirty",
                "HEAD",
                "--",
            ],
        )?;
        let mut touched = nul_paths(&tracked.stdout);
        touched.retain(|path| !before.0.contains_key(path));
        if !touched.is_empty() {
            let mut args: Vec<&OsStr> = [
                "--literal-pathspecs",
                "restore",
                "--source=HEAD",
                "--worktree",
                "--",
            ]
            .map(OsStr::new)
            .to_vec();
            args.extend(touched.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        // Listed only now: a `.gitignore` the formatter changed is back as it was.
        for path in self.untracked_files()? {
            let file = self.path.join(&path);
            if !before.0.contains_key(&path)
                && !path.as_os_str().as_encoded_bytes().ends_with(b"/")
                && inside(&file)
            {
                fs::remove_file(&file)?;
            }
        }
        Ok(())
    }

    /// What the call declared it writes: `paths`, and the job's `access.edit` and
    /// `access.move`, where only an entry with a trailing `/` (or `.`) is a folder.
    pub(super) fn declared(&self, paths: &[String]) -> Declared {
        let access = self
            .jobs
            .as_ref()
            .and_then(|jobs| jobs.declared_access(&self.id));
        Declared::new(&self.project, paths, access.as_ref())
    }

    /// The committing half of [`Worktree::seal`]: commits tracked changes and the untracked
    /// files the call declared, and keeps every other untracked file in the checkout.
    fn commit_uncommitted(&self, id: &str, paths: &[String]) -> Result<()> {
        let declared = self.declared(paths);
        // An undeclared index addition is not declared work either: unstage it so it stays
        // an untracked leftover like any other undeclared file.
        let rejected: Vec<PathBuf> = self
            .staged_additions()?
            .into_iter()
            .filter(|path| !declared.covers(path))
            .collect();
        if !rejected.is_empty() {
            let mut args: Vec<&OsStr> = vec![
                OsStr::new("--literal-pathspecs"),
                OsStr::new("reset"),
                OsStr::new("-q"),
                OsStr::new("HEAD"),
                OsStr::new("--"),
            ];
            args.extend(rejected.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        // Save the index separately so a partially staged file keeps both versions.
        self.commit_index(&chair_subject(id, true))?;
        // No pathspec: Git refuses `.` when it matches no file, as in a tree without files,
        // and this runs from the checkout's root, so it covers the same files.
        worktree_git(&self.path, ["add", "-u"])?;
        let take: Vec<PathBuf> = self
            .untracked_files()?
            .into_iter()
            // `git add` would record a repository inside the checkout (listed as `dir/`) as a
            // submodule; it stays a leftover for review instead.
            .filter(|path| {
                declared.covers(path) && !path.as_os_str().as_encoded_bytes().ends_with(b"/")
            })
            .collect();
        if !take.is_empty() {
            let mut args: Vec<&OsStr> = vec![
                OsStr::new("--literal-pathspecs"),
                OsStr::new("add"),
                OsStr::new("--"),
            ];
            args.extend(take.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
        }
        // `add -u` records a tracked path the job replaced with a repository as a Git link.
        let links = self.unstage_gitlinks()?;
        ensure!(
            links.is_empty(),
            "the job replaced {} with a Git repository; it stays in the checkout for review",
            links
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.commit_index(&chair_subject(id, false))
    }

    /// Paths added to the index but not in HEAD, relative to the checkout root.
    fn staged_additions(&self) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.path,
            [
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--no-renames",
                "--diff-filter=A",
            ],
        )?;
        Ok(nul_paths(&output.stdout))
    }

    /// Untracked, non-ignored files in the checkout, relative to its root.
    pub(super) fn untracked_files(&self) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.path,
            ["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        Ok(nul_paths(&output.stdout))
    }

    /// One line naming the untracked files still in the checkout, or nothing when there are
    /// none or they cannot be listed.
    fn review_note(&self) -> String {
        self.untracked_review_note(&[]).unwrap_or_default()
    }

    fn untracked_review_note(&self, deliverables: &[PathBuf]) -> Result<String> {
        let mut files = self.untracked_files()?;
        files.retain(|path| !deliverables.contains(path));
        if files.is_empty() {
            return Ok(String::new());
        }
        let shown: Vec<String> = files
            .iter()
            .take(20)
            .map(|path| path.display().to_string())
            .collect();
        let more = if files.len() > shown.len() {
            format!(" and {} more", files.len() - shown.len())
        } else {
            String::new()
        };
        Ok(format!(
            "Untracked files kept in the worktree for review: {}{more}.\n",
            shown.join(", ")
        ))
    }

    pub(crate) fn ensure_no_untracked_files(&self, deliverables: &[PathBuf]) -> Result<()> {
        let note = self.untracked_review_note(deliverables)?;
        ensure!(
            note.is_empty(),
            "Commit the remaining job files before landing. {}\nReview them in {}: commit the \
             ones to keep or delete them, then run `roomia merge retry {}`.",
            note.trim_end(),
            self.path.display(),
            self.id
        );
        Ok(())
    }

    /// Every tamper check on the job worktree. Returns its HEAD.
    pub(super) fn verified_head(&self) -> Result<String> {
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
        Ok(head)
    }

    /// The head of a sealed worktree, after the tamper checks again. Untracked files the
    /// seal deliberately kept may remain; any tracked change still fails.
    pub(crate) fn sealed_head(&self) -> Result<String> {
        let head = self.verified_head()?;
        ensure!(
            only_untracked(&self.path)?,
            "the job worktree still has uncommitted changes"
        );
        Ok(head)
    }
}

/// The declared workspace paths as areas. Entries that do not parse are ignored, which can
/// only narrow what the auto-commit takes.
pub(super) fn declared_areas(project: &Path, paths: &[String]) -> Vec<crate::plan::Area> {
    paths
        .iter()
        .filter_map(|raw| crate::plan::Area::parse(project, raw).ok())
        .collect()
}

/// Whether `path` (relative to the checkout root) is inside one of the declared `areas`.
/// An empty area is the whole workspace.
fn inside_areas(path: &Path, areas: &[crate::plan::Area]) -> bool {
    let parts: Vec<&OsStr> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    areas.iter().any(|area| {
        let declared = area.parts();
        declared.len() <= parts.len()
            && declared
                .iter()
                .zip(parts.iter())
                .all(|(want, got)| *got == OsStr::new(want.as_str()))
    })
}

/// True when every status entry is an untracked (`??`) file: the leftovers a seal
/// deliberately keeps. Any tracked change returns false.
pub(super) fn only_untracked(path: &Path) -> Result<bool> {
    let output = status(path, false)?;
    Ok(output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .all(|field| field.starts_with(b"?? ")))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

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
        job.seal("filter-config", &[".".into()])?;
        assert!(job.finish(&room, "filter-config")?.is_none());
        assert_eq!(
            fs::read_to_string(project.join("result"))?,
            "uncommitted job work"
        );
        assert_worktree_removed(&job);
        Ok(())
    }

    #[cfg(unix)]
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
        job.seal("executable", &[".".into()])?;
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

        // A repository the job made inside its checkout and staged as a submodule: a plain
        // `git status` would run Git in it, with its own configuration.
        let inner = tree.path.join("inner");
        fs::create_dir(&inner)?;
        // The job's own Git, which finds the repository it made (roomia's names the checkout).
        let job_git = |args: &[&str]| -> Result<()> {
            let output = crate::test_git(&inner)
                .current_dir(&inner)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@localhost")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@localhost")
                .args(args)
                .output()?;
            ensure!(output.status.success(), "git {args:?} failed");
            Ok(())
        };
        job_git(&["init", "-q"])?;
        fs::write(inner.join("f"), "f\n")?;
        job_git(&["add", "f"])?;
        job_git(&["commit", "-qm", "inner"])?;
        job_git(&["config", "filter.x.clean", "false"])?;
        worktree_git(&tree.path, ["add", "inner"])?;
        let refused = |tree: &Worktree| {
            tree.verify_admin()
                .is_err_and(|error| error.to_string().contains("submodule"))
        };
        assert!(refused(&tree));
        worktree_git(&tree.path, ["rm", "-q", "--cached", "-f", "inner"])?;
        tree.verify_admin()?;
        // Not staged, it stays a leftover even inside the declared paths.
        let head = tree.seal("admin", &["inner".into()])?;
        let tree_of = |head: &str| git_text(&tree.path, &["ls-tree", "-r", head]);
        assert!(!tree_of(&head)?.contains("inner"));
        // In place of a tracked file, roomia's own `git add -u` records a link: taken out again.
        fs::remove_file(tree.path.join("seed"))?;
        fs::rename(&inner, tree.path.join("seed"))?;
        let error = tree.seal("admin", &[]).unwrap_err().to_string();
        assert!(
            error.contains("replaced seed with a Git repository"),
            "{error}"
        );
        assert!(!tree_of("HEAD")?.contains("160000"));
        tree.verify_admin()?;
        // A `.gitmodules` that would hide a link, and a `.git` file redirected by the job:
        // roomia's own Git still names the checkout's admin folder.
        fs::write(
            tree.path.join(".gitmodules"),
            "[submodule \"x\"]\n\tpath = x\n",
        )?;
        assert!(refused(&tree));
        fs::remove_file(tree.path.join(".gitmodules"))?;
        let link = fs::read_to_string(tree.path.join(".git"))?;
        fs::write(tree.path.join(".git"), "gitdir: /elsewhere\n")?;
        assert_eq!(
            Path::new(&git_text(&tree.path, &["rev-parse", "--absolute-git-dir"])?),
            git_dir
        );
        assert!(tree.verify_admin().is_err());
        fs::write(tree.path.join(".git"), link)?;
        // A link the job committed itself.
        worktree_git(&tree.path, ["add", "seed"])?;
        worktree_git(&tree.path, ["commit", "-qm", "link"])?;
        worktree_git(&tree.path, ["rm", "-q", "--cached", "-f", "seed"])?;
        assert!(refused(&tree));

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
        other.remove(&base, &[])?;
        Ok(())
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn seal_refuses_each_tamper_case() -> Result<()> {
        type Tamper = fn(&Worktree) -> Result<()>;
        let cases: [(&str, Tamper, &str); 9] = [
            (
                "config",
                |job| Ok(fs::write(job.git_dir.join("config.worktree"), "[core]\n")?),
                "per-worktree Git configuration",
            ),
            (
                "commondir",
                |job| {
                    let other = job.shared_git_dir.to_str().unwrap();
                    Ok(fs::write(job.git_dir.join("commondir"), other)?)
                },
                "changed the common Git directory",
            ),
            (
                "gitfile",
                |job| Ok(fs::write(job.path.join(".git"), "gitdir: /elsewhere\n")?),
                "changed the .git file",
            ),
            (
                "alternates",
                |job| {
                    let alternates = job.common_git_dir.join("objects/info/alternates");
                    Ok(fs::write(alternates, "/elsewhere\n")?)
                },
                "alternates",
            ),
            (
                "symlink",
                |job| {
                    let link = job.common_git_dir.join("objects/00");
                    Ok(std::os::unix::fs::symlink(&job.shared_objects, link)?)
                },
                "invalid job object",
            ),
            (
                "branch",
                |job| {
                    worktree_git(&job.path, ["switch", "-q", "-c", "elsewhere"])?;
                    Ok(())
                },
                "the job changed branches",
            ),
            (
                "operation",
                |job| Ok(fs::write(job.git_dir.join("MERGE_HEAD"), &job.base)?),
                "a Git operation is in progress",
            ),
            (
                "hidden",
                |job| {
                    worktree_git(&job.path, ["update-index", "--skip-worktree", "seed"])?;
                    Ok(())
                },
                "skip-worktree",
            ),
            (
                "history",
                |job| {
                    let tree = git_text(&job.path, &["write-tree"])?;
                    let root = git_text(&job.path, &["commit-tree", &tree, "-m", "new root"])?;
                    worktree_git(&job.path, ["reset", "-q", "--soft", &root])?;
                    Ok(())
                },
                "no longer descends from its starting commit",
            ),
        ];
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        for (id, tamper, expected) in cases {
            let job = Worktree::create(&room, id)?;
            fs::write(job.path.join("result"), "uncommitted job work")?;
            tamper(&job)?;
            let error = format!("{:#}", job.seal(id, &[]).unwrap_err());
            assert!(error.contains(expected), "{id}: {error}");
            assert_eq!(
                fs::read_to_string(job.path.join("result"))?,
                "uncommitted job work"
            );
            assert_eq!(room_head(&project)?, job.base);
        }
        Ok(())
    }

    #[test]
    fn the_outbox_is_excluded_through_git_path_and_harvested_before_the_seal() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let vault = crate::vault::Vault::init(room.path(), &project)?;
        let job = Worktree::create(&room, "outbox")?;
        assert!(
            job.path.join(".git").is_file(),
            "a worktree has a .git file"
        );
        assert!(job.path.join(OUTBOX).is_dir());
        let exclude = job.path.join(git_text(
            &job.path,
            &["rev-parse", "--git-path", "info/exclude"],
        )?);
        let listed = fs::read_to_string(&exclude)?;
        assert_eq!(listed.matches("/.roomia-outbox/").count(), 1, "{listed}");
        // Preparing again does not repeat the line.
        prepare_outbox(&job.path)?;
        assert_eq!(fs::read_to_string(&exclude)?, listed);

        // Even unharvested, the excluded outbox never reaches the job commit.
        fs::write(job.path.join(OUTBOX).join("seed.md"), "note")?;
        fs::write(job.path.join("work"), "job work")?;
        let head = job.seal("outbox", &[".".into()])?;
        let tree = git_text(&job.path, &["ls-tree", "-r", "--name-only", &head])?;
        assert!(tree.lines().any(|path| path == "work"), "{tree}");
        assert!(!tree.contains(OUTBOX), "{tree}");

        // Harvested before the next seal: moved into the drafts, the checkout outbox empty.
        fs::write(job.path.join(OUTBOX).join("other.md"), "note")?;
        let taken = vault.harvest_outbox("outbox", &job.path)?;
        assert_eq!(taken, ["other.md", "seed.md"]);
        assert_eq!(fs::read_dir(job.path.join(OUTBOX))?.count(), 0);
        assert!(vault.root().join(".drafts/outbox/outbox/seed.md").is_file());
        let head = job.seal("outbox", &[".".into()])?;
        let tree = git_text(&job.path, &["ls-tree", "-r", "--name-only", &head])?;
        assert!(!tree.contains(OUTBOX), "{tree}");
        Ok(())
    }

    #[test]
    fn sealing_a_tree_without_files_and_only_a_report_is_no_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = roomia_platform::fs::canonicalize(dir.path())?.join("project");
        fs::create_dir(&project)?;
        worktree_git(&project, ["init", "-q", "-b", "main"])?;
        worktree_git(&project, ["commit", "-q", "--allow-empty", "-m", "base"])?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "empty-tree")?;
        fs::create_dir_all(job.path.join("deliverables"))?;
        fs::write(job.path.join("deliverables/report.md"), "report")?;

        assert_eq!(job.seal("empty-tree", &[])?, job.base);
        assert_eq!(
            fs::read_to_string(job.path.join("deliverables/report.md"))?,
            "report"
        );
        Ok(())
    }

    #[test]
    fn declared_paths_scope_the_auto_commit_and_keep_the_rest() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "scoped")?;
        // A tracked edit is always committed.
        fs::write(job.path.join("seed"), "job edit\n")?;
        // A new file inside the declared path is committed.
        fs::create_dir(job.path.join("src"))?;
        fs::write(job.path.join("src/new.rs"), "pub fn f() {}\n")?;
        // Undeclared leftovers stay untracked.
        fs::write(job.path.join("stray.rs"), "pub fn stray() {}\n")?;
        fs::create_dir(job.path.join("other"))?;
        fs::write(job.path.join("other/skip"), "skip\n")?;
        // A staged addition outside the declared paths is unstaged and kept too.
        fs::write(job.path.join("staged-out"), "staged\n")?;
        worktree_git(&job.path, ["add", "--", "staged-out"])?;

        let paths = vec!["src".to_owned()];
        let head = job.seal("scoped", &paths)?;
        // Sealing again is idempotent and still accepts the kept leftovers.
        assert_eq!(job.seal("scoped", &paths)?, head);

        let mut changed = job.sealed_paths(&head)?;
        changed.sort();
        assert_eq!(
            changed,
            [PathBuf::from("seed"), PathBuf::from("src/new.rs")]
        );
        let mut kept = job.untracked_files()?;
        kept.sort();
        assert_eq!(
            kept,
            [
                PathBuf::from("other/skip"),
                PathBuf::from("staged-out"),
                PathBuf::from("stray.rs"),
            ]
        );
        assert!(only_untracked(&job.path)?);

        let candidate = job.candidate(&room_head(&project)?)?;
        let error = job.land(&room, &candidate).unwrap_err().to_string();
        assert!(error.contains("Commit the remaining job files"), "{error}");
        assert!(error.contains("stray.rs"), "{error}");
        assert!(!project.join("src/new.rs").exists());

        worktree_git(
            &job.path,
            ["add", "--", "stray.rs", "other/skip", "staged-out"],
        )?;
        job.commit_index(&chair_subject("scoped", true))?;
        let candidate = job.candidate(&room_head(&project)?)?;
        job.land(&room, &candidate)?;
        assert_eq!(fs::read_to_string(project.join("seed"))?, "job edit\n");
        assert_eq!(
            fs::read_to_string(project.join("src/new.rs"))?,
            "pub fn f() {}\n"
        );
        assert_eq!(
            fs::read_to_string(project.join("stray.rs"))?,
            "pub fn stray() {}\n"
        );
        assert_eq!(fs::read_to_string(project.join("staged-out"))?, "staged\n");
        assert_eq!(fs::read_to_string(project.join("other/skip"))?, "skip\n");
        assert!(job.cleanup().is_none());
        Ok(())
    }

    #[test]
    fn declared_paths_accept_files_and_skip_unusable_entries() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "files")?;
        fs::write(job.path.join("exact.txt"), "exact\n")?;
        fs::write(job.path.join("exact.txt.bak"), "near miss\n")?;
        fs::write(job.path.join("outside.txt"), "outside\n")?;

        let paths = vec![
            "exact.txt".to_owned(),
            "../escape".to_owned(),
            String::new(),
        ];
        let head = job.seal("files", &paths)?;
        let mut changed = job.sealed_paths(&head)?;
        changed.sort();
        assert_eq!(changed, [PathBuf::from("exact.txt")]);
        let mut kept = job.untracked_files()?;
        kept.sort();
        assert_eq!(
            kept,
            [PathBuf::from("exact.txt.bak"), PathBuf::from("outside.txt"),]
        );
        Ok(())
    }

    fn write_job_record(room: &Room, id: &str, access: serde_json::Value) -> Result<()> {
        let jobs = room.path().join("jobs");
        fs::create_dir_all(&jobs)?;
        fs::write(
            jobs.join(format!("{id}.json")),
            serde_json::to_vec(&serde_json::json!({
                "id": id,
                "chair": 1,
                "agent": "codex",
                "task": "fixture",
                "started": "2026-12-01T00:00:00Z",
                "status": "running",
                "pid": process::id(),
                "access": access
            }))?,
        )?;
        Ok(())
    }

    fn write_file(root: &Path, name: &str) -> Result<()> {
        let path = root.join(name);
        fs::create_dir_all(path.parent().context("no parent folder")?)?;
        fs::write(path, format!("{name}\n"))?;
        Ok(())
    }

    fn sorted_changes(job: &Worktree, head: &str) -> Result<Vec<String>> {
        let mut changed: Vec<String> = job
            .sealed_paths(head)?
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        changed.sort();
        Ok(changed)
    }

    #[test]
    fn declared_access_commits_new_files_on_every_seal() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, ".gitignore", "*.log\n")?;
        let room = Room::init(&project)?;
        write_job_record(
            &room,
            "access",
            serde_json::json!({
                "edit": ["src/", "one.rs", "plain"],
                "move": ["moved/"],
                "shared": ["lib/mod.rs"],
                "read": ["docs/"]
            }),
        )?;
        let job = Worktree::create(&room, "access")?;
        for name in [
            "src/deep/new.rs",
            "src/build.log",
            "one.rs",
            "one.rs.bak",
            "plain/inner.rs",
            "lib/mod.rs",
            "docs/read.md",
            "named/in-paths.rs",
            "stray.rs",
        ] {
            write_file(&job.path, name)?;
        }
        // A rename into a declared folder stays staged.
        fs::create_dir(job.path.join("moved"))?;
        worktree_git(&job.path, ["mv", "seed", "moved/seed"])?;

        let paths = vec!["named".to_owned()];
        let head = job.seal("access", &paths)?;
        assert_eq!(
            sorted_changes(&job, &head)?,
            [
                "lib/mod.rs",
                "moved/seed",
                "named/in-paths.rs",
                "one.rs",
                "seed",
                "src/deep/new.rs",
            ]
        );

        // Sent back: a later process loads the checkout and seals the new round.
        let job = Worktree::load(&room, "access")?;
        write_file(&job.path, "src/later.rs")?;
        write_file(&job.path, "later-stray.rs")?;
        let head = job.seal("access", &paths)?;
        assert!(sorted_changes(&job, &head)?.contains(&"src/later.rs".to_owned()));
        let mut kept = job.untracked_files()?;
        kept.sort();
        assert_eq!(
            kept,
            [
                "docs/read.md",
                "later-stray.rs",
                "one.rs.bak",
                "plain/inner.rs",
                "stray.rs",
            ]
            .map(PathBuf::from)
        );
        assert!(job.path.join("src/build.log").exists());

        let review = job.review_diff(job.review_base(), &head)?;
        for name in &kept {
            let line = format!("# {name:?}: outside the declared paths");
            assert!(review.contains(&line), "{review}");
        }
        assert!(!review.contains("build.log"), "{review}");
        Ok(())
    }
}
