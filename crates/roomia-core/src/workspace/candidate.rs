use super::*;

impl Worktree {
    /// Prepares landing the sealed job on `project_head` without taking the workspace lock
    /// and without touching either checkout. Imports the job head into the project and, when
    /// both sides changed, writes an unreferenced merge commit with `project_head` as first
    /// parent.
    pub(crate) fn candidate(&self, project_head: &str) -> Result<Candidate> {
        self.candidate_for(project_head, None)
    }

    pub(crate) fn candidate_for(
        &self,
        project_head: &str,
        expected: Option<&str>,
    ) -> Result<Candidate> {
        let head = self.sealed_head()?;
        ensure!(
            expected.is_none_or(|expected| expected == head),
            "the job commit changed during the merge"
        );
        let project = &self.project;
        let current = git_text(
            project,
            &[
                "rev-parse",
                "--verify",
                &format!("{project_head}^{{commit}}"),
            ],
        )?;
        ensure!(
            is_ancestor(project, self.room_start(), &current)?,
            "the room branch moved away from the job's starting commit"
        );
        if head == self.base || head == current {
            return Ok(Candidate::UpToDate);
        }
        self.import_head(&head)?;
        // The merge queue waits for this; the check here keeps every other way in safe. It
        // comes before the comparison below, which would take a job that undoes its parent's
        // change for landed work.
        if let Some(parent) = self.unlanded_parents(&current)?.first() {
            anyhow::bail!(
                "the job started from commit {} of job {}, which is not on the room branch; \
                 nothing landed",
                parent.commit,
                parent.job
            );
        }
        if holds_job_work(project, &self.base, &head, &current)?.is_some() {
            return Ok(Candidate::UpToDate);
        }
        if is_ancestor(project, &current, &head)? {
            return Ok(Candidate::FastForward(head));
        }
        let merged = merge_commit(project, &current, &head, &merge_subject(&self.id))?;
        Ok(match merged {
            Ok(commit) => Candidate::Merge(commit),
            Err(paths) => Candidate::Conflict(paths),
        })
    }

    /// Paths the job changed since it started (`base..head`). `head` must be in the project,
    /// which `candidate` ensures for any head it did not report as up to date.
    #[allow(dead_code)] // For the merge queue (issue 72), not wired yet.
    pub(crate) fn changed_paths(&self, head: &str) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.project,
            [
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-only",
                &self.base,
                head,
            ],
        )?;
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| roomia_platform::fs::path_from_bytes(path).into_owned())
            .collect())
    }

    /// The job's change to Rust files (`base..head`) as a unified diff. `head` must be in the
    /// project, as for [`Worktree::changed_paths`].
    pub(crate) fn rust_diff(&self, head: &str) -> Result<String> {
        let output = worktree_git(
            &self.project,
            [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--unified=3",
                &self.base,
                head,
                "--",
                "*.rs",
            ],
        )?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Paths the job changed since it started, read in the job's own checkout, where a sealed
    /// head exists before the merge queue imports it into the project.
    pub(crate) fn sealed_paths(&self, head: &str) -> Result<Vec<PathBuf>> {
        self.paths_between(&self.base, head)
    }

    /// Paths changed from `from` to `head`, read in the job's own checkout.
    pub(crate) fn paths_between(&self, from: &str, head: &str) -> Result<Vec<PathBuf>> {
        let output = worktree_git(
            &self.path,
            [
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-only",
                from,
                head,
            ],
        )?;
        Ok(nul_paths(&output.stdout))
    }

    /// Commits in this fresh checkout the change from the landed commit `head` of the project
    /// back to `target` (a commit or tree, see [`Worktree::revert_target`]), as a new commit on
    /// the checkout's start, and returns the files it changes: none when that work is no longer
    /// there. The inner error names the paths where the change does not apply, and then nothing
    /// was committed.
    pub(crate) fn commit_revert(
        &self,
        head: &str,
        target: &str,
        subject: &str,
    ) -> Result<Result<Vec<PathBuf>, Vec<String>>> {
        let current = git_text(&self.path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        let tree = match replayed_tree(&self.path, head, target, &current)? {
            Ok(tree) => tree,
            Err(paths) => return Ok(Err(paths)),
        };
        if tree == git_text(&self.path, &["rev-parse", "--verify", "HEAD^{tree}"])? {
            return Ok(Ok(Vec::new()));
        }
        let commit = git_text(
            &self.path,
            &["commit-tree", &tree, "-p", &current, "-m", subject],
        )?;
        // The checkout was just made, so it holds nothing to lose.
        worktree_git(&self.path, ["reset", "-q", "--hard", &commit])?;
        Ok(Ok(self.paths_between(&current, &commit)?))
    }

    /// Those of `files` that neither `paths` nor the job's declared `access` covers.
    pub(crate) fn undeclared(&self, paths: &[String], mut files: Vec<PathBuf>) -> Vec<PathBuf> {
        let declared = self.declared(paths);
        files.retain(|file| !declared.covers(file));
        files
    }

    /// Untracked files the seal left out of the commit, kept deliverables aside.
    pub(crate) fn left_out_files(&self, paths: &[String]) -> Result<Vec<PathBuf>> {
        let deliverables = self.deliverable_paths(paths)?;
        let mut files = self.untracked_files()?;
        files.retain(|file| !deliverables.contains(file));
        Ok(files)
    }

    /// [`documentation_only`] for the merge candidate `commit`, which must be in the project.
    pub(crate) fn candidate_documentation_only(
        &self,
        changed: &[PathBuf],
        commit: &str,
    ) -> Result<bool> {
        documentation_only(&self.project, changed, commit)
    }

    pub(crate) fn review_base(&self) -> &str {
        &self.base
    }

    /// The patch the leader reviews, followed by the untracked files it leaves out.
    pub(crate) fn review_diff(&self, base: &str, head: &str) -> Result<String> {
        let mut diff = patch_text(self.review_patch(base, head)?);
        diff.push_str(&self.left_out_note()?);
        Ok(diff)
    }

    /// Every untracked, non-ignored file still in the checkout, one per line with the reason
    /// the seal left it out. Names are quoted, so none can pose as a line of the patch.
    fn left_out_note(&self) -> Result<String> {
        let files = self.untracked_files()?;
        if files.is_empty() {
            return Ok(String::new());
        }
        let paths = self
            .jobs
            .as_ref()
            .map(|jobs| jobs.declared_paths(&self.id))
            .unwrap_or_default();
        let declared = self.declared(&paths);
        let mut note = String::from(
            "\n# Untracked files left out of this commit; they stay in the job checkout and \
             hold the merge:\n",
        );
        for file in files {
            let reason = if file.as_os_str().as_encoded_bytes().ends_with(b"/") {
                "a Git repository inside the checkout"
            } else if declared.covers(&file) {
                "declared, but not in this commit"
            } else {
                "outside the declared paths and access.edit/access.move"
            };
            note.push_str(&format!("# {file:?}: {reason}\n"));
        }
        Ok(note)
    }

    fn review_patch(&self, base: &str, head: &str) -> Result<Vec<u8>> {
        patch_between(&self.path, base, head)
    }

    /// Keep the sealed changes on the usual saved-work branch and leave the checkout intact.
    pub(crate) fn save_review(&self, room: &Room, base: &str, head: &str) -> Result<SavedWork> {
        let output = worktree_git(
            &self.path,
            [
                "diff",
                "--numstat",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                base,
                head,
                "--",
            ],
        )?;
        let stats = parse_numstat(&output.stdout);
        let patch = self.review_patch(base, head)?;
        let path = saved_patch_path(room, &self.id)?;
        atomic_write(&path, &patch)?;
        self.import_head(head)?;
        let branch = saved_branch(&self.id);
        worktree_git(
            &self.project,
            ["update-ref", &format!("refs/heads/{branch}"), head],
        )?;
        Ok(SavedWork {
            branch: Some(branch),
            commit: Some(head.into()),
            base: base.into(),
            patch: Some(path),
            worktree: self.path.clone(),
            files: stats.iter().map(|file| file.path.clone()).collect(),
            diff_stat: diff_stat(&stats),
            ..SavedWork::default()
        })
    }

    /// Untracked regular files, including ignored ones, in `deliverables/` or the call's
    /// declared files and directories, and the files its `access` says it writes.
    pub(crate) fn deliverable_paths(&self, paths: &[String]) -> Result<Vec<PathBuf>> {
        let mut named = self.named_paths(paths);
        named.extend(self.access_files());
        self.untracked_in(&named)
    }

    /// As [`Worktree::deliverable_paths`], for a job that landed a commit. A declared directory
    /// then holds source next to build output, and only the ignored files are left untracked in
    /// it, so of the declared paths only those of files count.
    pub(crate) fn landed_deliverables(&self, paths: &[String]) -> Result<Vec<PathBuf>> {
        let mut named = self.named_paths(paths);
        named.retain(|path| !self.path.join(path).is_dir());
        named.extend(self.access_files());
        self.untracked_in(&named)
    }

    /// The files named in the job's `access.edit` and `access.move`. An entry with a trailing `/`,
    /// or one that is a folder in the checkout, is left out: what Git ignores there is mostly
    /// build output.
    fn access_files(&self) -> Vec<PathBuf> {
        let mut files = self.declared(&[]).files;
        files.retain(|file| !self.path.join(file).is_dir());
        files
    }

    /// The call's declared files and directories, without one that is the whole workspace.
    fn named_paths(&self, paths: &[String]) -> Vec<PathBuf> {
        declared_areas(&self.project, paths)
            .iter()
            .filter(|area| !area.parts().is_empty())
            .map(|area| area.parts().iter().collect())
            .collect()
    }

    /// Untracked regular files in `deliverables/` and at or below the paths of `named`.
    fn untracked_in(&self, named: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let mut args: Vec<&OsStr> = ["--literal-pathspecs", "ls-files", "--others", "-z", "--"]
            .iter()
            .map(OsStr::new)
            .collect();
        args.push(OsStr::new("deliverables/"));
        args.extend(named.iter().map(|path| path.as_os_str()));
        let mut files = Vec::new();
        for file in nul_paths(&worktree_git(&self.path, args)?.stdout) {
            let source = self.path.join(&file);
            // A link, also in a parent folder, could point anywhere outside the checkout.
            if fs::symlink_metadata(&source).is_ok_and(|metadata| metadata.is_file())
                && roomia_platform::fs::canonicalize(&source)? == source
            {
                files.push(file);
            }
        }
        Ok(files)
    }

    /// Copies the files found by [`Worktree::deliverable_paths`] before cleanup. A file the
    /// room already holds with the same content is left out, and a different one is never
    /// overwritten. Returns each copied file, relative to the checkout, with its copy.
    pub(crate) fn keep_deliverables(
        &self,
        room: &Room,
        files: &[PathBuf],
    ) -> Result<Vec<(PathBuf, PathBuf)>> {
        let mut kept = Vec::new();
        for file in files {
            let source = self.path.join(file);
            ensure!(
                roomia_platform::fs::canonicalize(&source)? == source,
                "the deliverable path was redirected"
            );
            let content = fs::read(&source)?;
            let same = |path: &Path| fs::read(path).is_ok_and(|other| other == content);
            if same(&self.project.join(file)) {
                continue;
            }
            let name = file
                .strip_prefix("deliverables")
                .ok()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(file);
            ensure!(
                name.components()
                    .all(|part| matches!(part, std::path::Component::Normal(_))),
                "the deliverable path leaves the deliverables folder: {}",
                file.display()
            );
            let root = room.deliverables();
            let wanted = root.join(name);
            let parent = wanted
                .parent()
                .context("deliverable has no parent folder")?
                .to_owned();
            plain_dirs(&root, &parent, false)?;
            let mut copy = wanted.clone();
            let mut attempt = 1;
            while fs::symlink_metadata(&copy).is_ok() && !same(&copy) {
                let mut other = wanted.file_stem().unwrap_or_default().to_owned();
                other.push(format!("-{}", self.id));
                if attempt > 1 {
                    other.push(format!("-{attempt}"));
                }
                if let Some(extension) = wanted.extension() {
                    other.push(".");
                    other.push(extension);
                }
                copy = wanted.with_file_name(other);
                attempt += 1;
            }
            if fs::symlink_metadata(&copy).is_ok() {
                continue;
            }
            plain_dirs(&root, &parent, true)?;
            roomia_platform::fs::open_nofollow(
                &copy,
                OpenOptions::new().write(true).create_new(true),
            )
            .and_then(|mut target| target.write_all(&content))
            .with_context(|| format!("could not keep {} as {}", file.display(), copy.display()))?;
            kept.push((file.clone(), copy));
        }
        Ok(kept)
    }
}

/// Whether a change to `path` alone cannot change what the tests see: a Markdown file, or a
/// page or picture under the root `docs/`. Anything in a test or fixture folder is test input.
fn is_documentation(path: &Path) -> bool {
    let mut parts = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>();
    let Some(name) = parts.pop() else {
        return false;
    };
    if parts
        .iter()
        .any(|part| matches!(part.as_str(), "test" | "tests" | "fixtures" | "testdata"))
    {
        return false;
    }
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("md" | "markdown") => true,
        Some("adoc" | "rst" | "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "pdf") => {
            parts.first().is_some_and(|part| part == "docs")
        }
        _ => false,
    }
}

/// The lowercased file names of the string literals inside the `include_str!`,
/// `include_bytes!` and `include!` calls of a Rust source, `concat!` arguments too.
fn included_names(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    for call in ["include_str!", "include_bytes!", "include!"] {
        for (at, _) in source.match_indices(call) {
            let mut chars = source[at + call.len()..].trim_start().chars();
            if !matches!(chars.next(), Some('(' | '[' | '{')) {
                continue;
            }
            let mut depth = 1_usize;
            let mut literal: Option<String> = None;
            while let Some(next) = chars.next() {
                if let Some(text) = literal.as_mut() {
                    match next {
                        '\\' => text.extend(chars.next()),
                        '"' => {
                            let name = text.rsplit(['/', '\\']).next().unwrap_or_default();
                            names.push(name.to_lowercase());
                            literal = None;
                        }
                        other => text.push(other),
                    }
                    continue;
                }
                match next {
                    '"' => literal = Some(String::new()),
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
            }
        }
    }
    names
}

/// Whether `changed` is not empty and holds only documentation that no Rust source of `commit`
/// includes at compile time. Includes are matched by file name alone, so a doubt runs the tests.
fn documentation_only(dir: &Path, changed: &[PathBuf], commit: &str) -> Result<bool> {
    if changed.is_empty() || !changed.iter().all(|path| is_documentation(path)) {
        return Ok(false);
    }
    let names: BTreeSet<String> = changed
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_lowercase())
        .collect();
    let found = git_command(dir)
        .args([
            "grep",
            "-z",
            "-l",
            "-I",
            "-E",
            "-e",
            "include(_str|_bytes)?!",
            commit,
            "--",
            "*.rs",
        ])
        .output()
        .context("could not run git")?;
    // Exit 1 means no file matches.
    ensure!(
        matches!(found.status.code(), Some(0 | 1)),
        "git grep failed: {}",
        String::from_utf8_lossy(&found.stderr).trim()
    );
    for source in nul_paths(&found.stdout) {
        // `git grep` names each file as `<commit>:<path>`, which is also the blob's name.
        let args: [&OsStr; 3] = ["cat-file".as_ref(), "blob".as_ref(), source.as_os_str()];
        let blob = worktree_git(dir, args)?;
        if included_names(&String::from_utf8_lossy(&blob.stdout))
            .iter()
            .any(|name| names.contains(name))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn only_markdown_and_docs_pages_are_documentation() {
        for path in [
            "README.md",
            "crates/NOTES.md",
            "docs/a.md",
            "docs/img/a.png",
        ] {
            assert!(is_documentation(Path::new(path)), "{path}");
        }
        for path in [
            "src/lib.rs",
            "docs/build.py",
            "docs/requirements.txt",
            "assets/a.png",
            "crates/x/tests/fixtures/a.md",
            "Makefile",
        ] {
            assert!(!is_documentation(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn included_names_reads_every_include_call() {
        // Assembled so that this source does not itself include the names.
        let source = format!(
            "const A: &str = {s}!(\n    \"../a/One.md\"\n);\n\
             #![doc = {s}!(concat!(\"../\", \"two.md\"))]\n\
             const B: &[u8] = {b}![\"three.png\"];\n\
             // {s} is named here, and \"four.md\" is not included.\n",
            s = "include_str",
            b = "include_bytes",
        );
        assert_eq!(
            included_names(&source),
            ["one.md", "", "two.md", "three.png"]
        );
    }

    #[test]
    fn candidate_lists_conflicting_paths_without_touching_either_checkout() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "conflict-paths")?;
        fs::write(job.path.join("seed"), "job edit\n")?;
        fs::write(job.path.join("other"), "job other\n")?;
        fs::write(job.path.join("clean"), "job only\n")?;
        let head = job.seal("conflict-paths", &[".".into()])?;
        assert_eq!(job.seal("conflict-paths", &[".".into()])?, head);
        commit_file(&project, "seed", "room edit\n")?;
        let current = commit_file(&project, "other", "room other\n")?;

        let candidate = job.candidate(&current)?;
        assert_eq!(
            candidate,
            Candidate::Conflict(vec!["other".into(), "seed".into()])
        );
        assert!(!job.shared_git_dir.join("MERGE_HEAD").exists());
        assert!(!job.git_dir.join("MERGE_HEAD").exists());
        assert_eq!(room_head(&project)?, current);
        assert_eq!(fs::read_to_string(project.join("seed"))?, "room edit\n");
        assert!(dirty_tracked(&project)?.is_empty());
        assert!(!project.join("clean").exists());
        assert!(matches!(
            job.land(&room, &candidate),
            Err(LandError::Conflict(paths)) if paths.len() == 2
        ));
        assert_eq!(room_head(&project)?, current);
        assert_worktree_retained(&job, &head)?;
        Ok(())
    }
}
