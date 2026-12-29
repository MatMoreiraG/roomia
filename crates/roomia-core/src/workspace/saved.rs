use super::*;

impl Worktree {
    /// Saves the work of a job roomia stopped at a limit (C13), without pushing, merging or
    /// testing it, and keeps the checkout:
    /// 1. lists the changed paths, leaving out `target/`, paths under a nested folder with its
    ///    own `.git` (each such folder goes into `nested_git` and is never added) and ignored
    ///    paths;
    /// 2. stages them and scans the staged diff against the starting commit for secrets and
    ///    personal data; on a match nothing is committed and `blocked_by_scan` names each hit;
    /// 3. commits on the job branch (`--no-verify`, author roomia), imports the commit into the
    ///    project as branch `roomia/job/<id>`;
    /// 4. writes `git format-patch base..commit` to `<room>/saved/<id>.patch`, a folder Git
    ///    ignores.
    ///
    /// A job that changed nothing gets no commit and no patch.
    pub(crate) fn save_stop(&self, room: &Room, id: &str) -> Result<SavedWork> {
        self.save_stop_with(room, id, BUILD_WAIT)
    }

    fn save_stop_with(&self, room: &Room, id: &str, build_wait: Duration) -> Result<SavedWork> {
        // A build the agent started can outlive it; let it release `target/` first.
        let build = wait_for_build(&self.path, build_wait);
        let head = self.verified_head()?;
        let mut work = SavedWork {
            base: self.base.clone(),
            worktree: self.path.clone(),
            build,
            ..SavedWork::default()
        };
        let (paths, nested) = self.stop_paths()?;
        work.nested_git = nested;
        if !paths.is_empty() {
            let mut args: Vec<&OsStr> = vec![
                OsStr::new("--literal-pathspecs"),
                OsStr::new("add"),
                OsStr::new("--"),
            ];
            args.extend(paths.iter().map(|path| path.as_os_str()));
            worktree_git(&self.path, args)?;
            work.nested_git.extend(
                self.unstage_gitlinks()?
                    .iter()
                    .map(|path| format!("{}/.git", path.display())),
            );
        }
        let numstat = parse_numstat(
            &worktree_git(
                &self.path,
                [
                    "diff",
                    "--cached",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    &self.base,
                    "--",
                ],
            )?
            .stdout,
        );
        work.files = numstat.iter().map(|file| file.path.clone()).collect();
        work.diff_stat = diff_stat(&numstat);
        if work.files.is_empty() {
            return Ok(work);
        }
        let diff = worktree_git(
            &self.path,
            [
                "diff",
                "--cached",
                "-U0",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                &self.base,
                "--",
            ],
        )?;
        let allowed = [
            room.path().to_path_buf(),
            room.workspace(),
            self.project.clone(),
            self.path.clone(),
        ];
        work.blocked_by_scan = scan_saved_diff(&String::from_utf8_lossy(&diff.stdout), &allowed);
        if !work.blocked_by_scan.is_empty() {
            return Ok(work);
        }
        let staged = !worktree_git(&self.path, ["diff", "--cached", "--name-only", "-z"])?
            .stdout
            .is_empty();
        let commit = if staged {
            worktree_git(
                &self.path,
                [
                    "commit",
                    "-q",
                    "--no-verify",
                    "--author=roomia <roomia@localhost>",
                    "-m",
                    &format!("Saved at limit (job {id})"),
                ],
            )?;
            git_text(&self.path, &["rev-parse", "HEAD"])?
        } else {
            head
        };
        self.import_head(&commit)?;
        let branch = saved_branch(id);
        worktree_git(
            &self.project,
            ["update-ref", &format!("refs/heads/{branch}"), &commit],
        )?;
        let patch = worktree_git(
            &self.project,
            [
                "format-patch",
                "--stdout",
                "--no-signature",
                "--no-color",
                &format!("{}..{commit}", self.base),
            ],
        )?;
        let path = saved_patch_path(room, id)?;
        atomic_write(&path, &patch.stdout)?;
        work.branch = Some(branch);
        work.commit = Some(commit);
        work.patch = Some(path);
        Ok(work)
    }

    /// The changed paths [`Worktree::save_stop`] may stage, and the nested folders holding their
    /// own `.git` it found and left out. Ignored paths never show in `git status`.
    pub(super) fn stop_paths(&self) -> Result<(Vec<PathBuf>, Vec<String>)> {
        let output = worktree_git(
            &self.path,
            [
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
                "--ignore-submodules=dirty",
            ],
        )?;
        let mut paths = Vec::new();
        let mut nested = BTreeSet::new();
        for field in output.stdout.split(|byte| *byte == 0) {
            if field.len() < 4 || field[2] != b' ' {
                continue;
            }
            let raw = &field[3..];
            let path = roomia_platform::fs::path_from_bytes(raw.strip_suffix(b"/").unwrap_or(raw))
                .into_owned();
            // A tracked file the job replaced with a folder is listed without `/`.
            let is_dir = raw.ends_with(b"/")
                || fs::symlink_metadata(self.path.join(&path)).is_ok_and(|meta| meta.is_dir());
            if let Some(folder) = self.nested_git_folder(&path, is_dir) {
                nested.insert(folder);
                continue;
            }
            if build_output(&self.path, &path) {
                continue;
            }
            paths.push(path);
        }
        Ok((paths, nested.into_iter().collect()))
    }

    /// The nearest folder at or above `path` (inside the checkout) that holds its own `.git`.
    fn nested_git_folder(&self, path: &Path, is_dir: bool) -> Option<String> {
        let mut folders: Vec<&Path> = path.ancestors().skip(1).collect();
        folders.reverse();
        if is_dir {
            folders.push(path);
        }
        folders
            .into_iter()
            .filter(|folder| !folder.as_os_str().is_empty())
            .find(|folder| fs::symlink_metadata(self.path.join(folder).join(".git")).is_ok())
            .map(|folder| format!("{}/.git", folder.display()))
    }
}

/// How long [`Worktree::save_stop`] waits for a build still holding its lock in `target/`.
const BUILD_WAIT: Duration = Duration::from_secs(10);
/// The room folder for saved patches; it holds a `.gitignore` of `*`, so Git never sees it.
pub(crate) const SAVED_DIR: &str = "saved";

/// What the build in the checkout was doing when the job stopped, as far as roomia knows.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Build {
    #[default]
    Unknown,
    Passed,
    Failed,
    /// A build still held its lock after the wait: its output may be half written.
    Interrupted,
}

impl Build {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

/// The `work` record of a job stopped at a limit (C13): where its work was saved and the facts
/// the leader needs. Git fields come from [`Worktree::save_stop`]; the adapter adds the rest.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct SavedWork {
    /// `roomia/job/<id>` in the project; none when nothing was committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The room commit the job started from.
    pub base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<PathBuf>,
    /// The job checkout, kept.
    pub worktree: PathBuf,
    #[serde(default)]
    pub files: Vec<String>,
    /// `+added -removed` over `files`.
    #[serde(default)]
    pub diff_stat: String,
    /// Nested folders with their own `.git`, never added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_git: Vec<String>,
    #[serde(default)]
    pub build: Build,
    /// `path:line kind` for every secret or personal-data hit that kept the save from
    /// committing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by_scan: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress: Option<String>,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub seconds: f64,
    /// The jobs this one continues through `from_saved`, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
    #[serde(default)]
    pub depth: usize,
}

/// Where a `from_saved` job starts: the saved commit of job `job` and that job's base.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SavedStart {
    pub job: String,
    pub commit: String,
    pub base: String,
    /// The pending jobs whose work `base` holds, which the new job must wait for too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<Parent>,
}

/// The branch a stopped job's work is saved on.
pub(crate) fn saved_branch(id: &str) -> String {
    format!("roomia/job/{id}")
}

/// `<room>/saved/<id>.patch`, creating the folder and its ignore file.
pub(super) fn saved_patch_path(room: &Room, id: &str) -> Result<PathBuf> {
    let dir = room.path().join(SAVED_DIR);
    fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        atomic_write(&ignore, b"*\n")?;
    }
    Ok(dir.join(format!("{id}.patch")))
}

/// Whether the project branch `roomia/job/<id>` exists and points at `commit`.
pub(crate) fn saved_branch_at(room: &Room, id: &str, commit: &str) -> bool {
    let Ok(project) = crate::room_locator::checkout_project(room) else {
        return false;
    };
    git_text(
        &project,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{}", saved_branch(id)),
        ],
    )
    .is_ok_and(|head| head == commit)
}

/// The manual Git steps to recover a kept job checkout (`roomia job ID --recover`).
pub fn recovery_for(room: &Room, id: &str) -> Result<String> {
    Ok(Worktree::load(room, id)?.recovery())
}

/// Waits up to `wait` while a build holds a Cargo lock in the checkout's `target/`.
fn wait_for_build(checkout: &Path, wait: Duration) -> Build {
    let locks: Vec<PathBuf> = fs::read_dir(checkout.join("target"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(".cargo-lock"))
        .filter(|path| path.is_file())
        .collect();
    let held = |path: &PathBuf| {
        File::open(path)
            .is_ok_and(|file| matches!(file.try_lock_file(), Err(TryLockError::WouldBlock)))
    };
    let deadline = std::time::Instant::now() + wait;
    loop {
        if !locks.iter().any(held) {
            return Build::Unknown;
        }
        if std::time::Instant::now() >= deadline {
            return Build::Interrupted;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Build output a save never commits: the top-level `target/` and the `target/` of any crate.
fn build_output(checkout: &Path, path: &Path) -> bool {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        if component.as_os_str() == "target"
            && (prefix.as_os_str().is_empty()
                || checkout.join(&prefix).join("Cargo.toml").is_file())
        {
            return true;
        }
        prefix.push(component);
    }
    false
}

pub(super) fn diff_stat(files: &[ChangedFile]) -> String {
    let added: u64 = files.iter().filter_map(|file| file.added).sum();
    let removed: u64 = files.iter().filter_map(|file| file.removed).sum();
    format!("+{added} -{removed}")
}

/// Secret and personal-data hits in the added lines of a unified diff, as `path:line kind`.
/// Personal data is an email address or a home folder path outside `allowed`.
fn scan_saved_diff(diff: &str, allowed: &[PathBuf]) -> Vec<String> {
    let mut hits = Vec::new();
    let mut file = String::new();
    let mut line = 0usize;
    for text in diff.lines() {
        if let Some(path) = text.strip_prefix("+++ ") {
            file = path.strip_prefix("b/").unwrap_or(path).to_owned();
            continue;
        }
        if let Some(range) = text.strip_prefix("@@ ") {
            line = range
                .split_whitespace()
                .find_map(|part| part.strip_prefix('+'))
                .and_then(|start| start.split(',').next()?.parse().ok())
                .unwrap_or(1);
            continue;
        }
        let Some(added) = text.strip_prefix('+') else {
            continue;
        };
        let mut kinds: Vec<&str> = crate::vault::coverage::scan_secrets(added)
            .into_iter()
            .map(|finding| finding.kind.name())
            .collect();
        if has_email(added) {
            kinds.push("email");
        }
        if has_foreign_home_path(added, allowed) {
            kinds.push("home-path");
        }
        for kind in kinds {
            hits.push(format!("{file}:{line} {kind}"));
        }
        line += 1;
    }
    hits
}

/// An address such as `name@host.tld`. Placeholder domains (`example.com`, `localhost`) and
/// no-reply addresses are not personal data.
fn has_email(line: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-');
    line.match_indices('@').any(|(at, _)| {
        let local: String = line[..at]
            .chars()
            .rev()
            .take_while(|c| word(*c))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let domain: String = line[at + 1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            .collect();
        let domain = domain.trim_end_matches('.').to_ascii_lowercase();
        let tld = domain.rsplit('.').next().unwrap_or_default();
        !local.is_empty()
            && domain.contains('.')
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_ascii_alphabetic())
            && !local.to_ascii_lowercase().starts_with("noreply")
            && !["example.com", "example.org", "example.net"]
                .iter()
                .any(|placeholder| {
                    domain == *placeholder || domain.ends_with(&format!(".{placeholder}"))
                })
    })
}

/// A `/home/<user>/` or `/Users/<user>/` path that is not inside one of `allowed`.
fn has_foreign_home_path(line: &str, allowed: &[PathBuf]) -> bool {
    ["/home/", "/Users/"].iter().any(|root| {
        line.match_indices(root).any(|(at, _)| {
            let path: String = line[at..]
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '`' | ')' | ','))
                .collect();
            let user = path[root.len()..].split('/').next().unwrap_or_default();
            !user.is_empty()
                && !allowed
                    .iter()
                    .any(|inside| Path::new(&path).starts_with(inside))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    // C13: saving the work of a job stopped at a limit.

    fn saved_files(project: &Path, commit: &str) -> Result<Vec<String>> {
        Ok(
            git_text(project, &["ls-tree", "-r", "--name-only", commit])?
                .lines()
                .map(str::to_owned)
                .collect(),
        )
    }

    fn missing_branch(project: &Path, id: &str) -> bool {
        worktree_git(
            project,
            [
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/roomia/job/{id}"),
            ],
        )
        .is_err()
    }

    #[test]
    fn save_stop_commits_and_writes_patch() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let room_head = git_text(&project, &["rev-parse", "HEAD"])?;
        let job = Worktree::create(&room, "stop1")?;
        // One commit the agent made itself, one tracked edit and one new file left uncommitted.
        commit_file(&job.path, "first.rs", "fn first() {}\n")?;
        fs::write(job.path.join("seed"), "shared object\nmore\n")?;
        fs::create_dir(job.path.join("src"))?;
        fs::write(job.path.join("src/new.rs"), "pub fn new() {}\n")?;

        let work = job.save_stop_with(&room, "stop1", Duration::ZERO)?;

        assert_eq!(work.files, ["first.rs", "seed", "src/new.rs"]);
        assert_eq!(work.diff_stat, "+4 -1");
        assert_eq!(work.base, room_head);
        assert_eq!(work.worktree, job.path);
        assert_eq!(work.build, Build::Unknown);
        assert!(work.blocked_by_scan.is_empty() && work.nested_git.is_empty());
        assert_eq!(work.branch.as_deref(), Some("roomia/job/stop1"));
        let commit = work.commit.clone().unwrap();
        // The branch is in the project; nothing merged, the room branch did not move.
        assert_eq!(
            git_text(&project, &["rev-parse", "refs/heads/roomia/job/stop1"])?,
            commit
        );
        assert!(saved_branch_at(&room, "stop1", &commit));
        assert_eq!(git_text(&project, &["rev-parse", "HEAD"])?, room_head);
        assert_eq!(git_text(&project, &["remote"])?, "");
        assert_eq!(
            git_text(&project, &["log", "-1", "--format=%an|%s", &commit])?,
            "roomia|Saved at limit (job stop1)"
        );
        assert_eq!(
            saved_files(&project, &commit)?,
            ["first.rs", "seed", "src/new.rs"]
        );
        // The patch holds the whole job on top of its base, in a folder Git ignores.
        let patch = work.patch.clone().unwrap();
        assert_eq!(patch, room.path().join("saved/stop1.patch"));
        let text = fs::read_to_string(&patch)?;
        assert!(text.contains("Subject: [PATCH 1/2] first.rs"), "{text}");
        assert!(text.contains("Saved at limit (job stop1)"), "{text}");
        assert!(text.contains("+pub fn new() {}"), "{text}");
        assert_eq!(
            fs::read_to_string(room.path().join("saved/.gitignore"))?,
            "*\n"
        );
        worktree_git(
            &project,
            [
                OsStr::new("check-ignore"),
                OsStr::new("-q"),
                patch.as_os_str(),
            ],
        )?;
        // The checkout stays, clean, at the saved commit.
        assert_worktree_retained(&job, &commit)?;
        assert!(status(&job.path, false)?.is_empty());
        Ok(())
    }

    #[test]
    fn save_stop_skips_target_and_nested_git() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        fs::write(project.join(".gitignore"), "*.log\n")?;
        worktree_git(&project, ["add", ".gitignore"])?;
        worktree_git(&project, ["commit", "-qm", "ignore logs"])?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "nested")?;
        fs::write(job.path.join("kept.rs"), "kept\n")?;
        fs::write(job.path.join("debug.log"), "ignored\n")?;
        fs::create_dir_all(job.path.join("target/debug"))?;
        fs::write(job.path.join("target/debug/out"), "build output\n")?;
        // A crate's own target folder is build output too; a plain folder named target is not.
        fs::create_dir_all(job.path.join("crate/target"))?;
        fs::write(job.path.join("crate/Cargo.toml"), "[package]\n")?;
        fs::write(job.path.join("crate/target/out"), "build output\n")?;
        fs::create_dir_all(job.path.join("docs/target"))?;
        fs::write(job.path.join("docs/target/page.md"), "a page\n")?;
        // A clone the agent made inside its checkout: never added, only reported.
        // Made outside: roomia's own Git in the checkout names the checkout's repository.
        let outside = tempfile::tempdir()?;
        worktree_git(outside.path(), ["init", "-q", "-b", "main"])?;
        commit_file(outside.path(), "lib.rs", "nested\n")?;
        fs::create_dir_all(job.path.join("vendor"))?;
        fs::rename(outside.path(), job.path.join("vendor/lib"))?;

        let work = job.save_stop_with(&room, "nested", Duration::ZERO)?;

        assert_eq!(
            work.files,
            ["crate/Cargo.toml", "docs/target/page.md", "kept.rs"]
        );
        assert_eq!(work.nested_git, ["vendor/lib/.git"]);
        let commit = work.commit.unwrap();
        assert_eq!(
            saved_files(&project, &commit)?,
            [
                ".gitignore",
                "crate/Cargo.toml",
                "docs/target/page.md",
                "kept.rs",
                "seed"
            ]
        );
        // No gitlink either.
        assert!(
            !git_text(&project, &["ls-tree", "-r", &commit])?.contains("commit "),
            "a nested repository was added"
        );
        // Left in the checkout untouched.
        assert!(job.path.join("target/debug/out").is_file());
        assert!(job.path.join("vendor/lib/.git").is_dir());
        Ok(())
    }

    #[test]
    fn save_stop_blocked_by_secret() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "secret")?;
        fs::write(
            job.path.join("config.rs"),
            "fn main() {}\nconst KEY: &str = \"sk-ant-api03-abcdefghijklmnop\";\n",
        )?;
        fs::write(
            job.path.join("notes.md"),
            "plain\ncontact jane.doe@corp.io\nsee /home/someone/private/file\n",
        )?;
        // Paths inside the room and placeholder addresses are not personal data.
        fs::write(
            job.path.join("ok.md"),
            format!(
                "built in {}\nmail noreply@github.com or dev@example.com\n",
                job.path.display()
            ),
        )?;
        let head = git_text(&job.path, &["rev-parse", "HEAD"])?;

        let work = job.save_stop_with(&room, "secret", Duration::ZERO)?;

        assert_eq!(
            work.blocked_by_scan,
            [
                "config.rs:2 anthropic-key",
                "notes.md:2 email",
                "notes.md:3 home-path"
            ]
        );
        assert_eq!(work.files.len(), 3);
        assert!(work.branch.is_none() && work.commit.is_none() && work.patch.is_none());
        assert!(missing_branch(&project, "secret"));
        assert!(!room.path().join("saved/secret.patch").exists());
        // Nothing committed; the files stay in the kept checkout.
        assert_eq!(git_text(&job.path, &["rev-parse", "HEAD"])?, head);
        assert!(job.path.join("config.rs").is_file());
        Ok(())
    }

    #[test]
    fn save_stop_no_files() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "empty")?;

        let work = job.save_stop_with(&room, "empty", Duration::ZERO)?;

        assert!(work.files.is_empty());
        assert_eq!(work.diff_stat, "+0 -0");
        assert!(work.branch.is_none() && work.commit.is_none() && work.patch.is_none());
        assert!(missing_branch(&project, "empty"));
        assert!(!room.path().join("saved/empty.patch").exists());
        assert!(job.path.is_dir());
        Ok(())
    }

    #[test]
    fn save_stop_while_cargo_runs() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "building")?;
        fs::write(job.path.join("lib.rs"), "pub fn lib() {}\n")?;
        fs::create_dir_all(job.path.join("target/debug"))?;
        fs::write(job.path.join("target/debug/half"), "half written\n")?;
        let lock = File::create(job.path.join("target/debug/.cargo-lock"))?;
        lock.lock_file()?;

        let started = std::time::Instant::now();
        let work = job.save_stop_with(&room, "building", Duration::from_millis(300))?;
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(work.build, Build::Interrupted);
        assert_eq!(work.files, ["lib.rs"]);
        let files = saved_files(&project, work.commit.as_deref().unwrap())?;
        assert!(
            files.iter().all(|file| !file.starts_with("target")),
            "{files:?}"
        );
        drop(lock);

        // A build that lets go during the wait is waited for, not reported.
        let other = Worktree::create(&room, "built")?;
        fs::create_dir_all(other.path.join("target/debug"))?;
        let lock = File::create(other.path.join("target/debug/.cargo-lock"))?;
        lock.lock_file()?;
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(lock);
        });
        let work = other.save_stop_with(&room, "built", Duration::from_secs(10))?;
        release.join().unwrap();
        assert_eq!(work.build, Build::Unknown);
        Ok(())
    }

    #[test]
    fn two_jobs_stop_together() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let first = Worktree::create(&room, "pair-a")?;
        let second = Worktree::create(&room, "pair-b")?;
        fs::write(first.path.join("a.rs"), "a\n")?;
        fs::write(second.path.join("b.rs"), "b\n")?;

        let (a, b) = thread::scope(|scope| {
            let a = scope.spawn(|| first.save_stop_with(&room, "pair-a", Duration::ZERO));
            let b = scope.spawn(|| second.save_stop_with(&room, "pair-b", Duration::ZERO));
            (a.join().unwrap(), b.join().unwrap())
        });
        let (a, b) = (a?, b?);

        assert_eq!(a.branch.as_deref(), Some("roomia/job/pair-a"));
        assert_eq!(b.branch.as_deref(), Some("roomia/job/pair-b"));
        assert_ne!(a.commit, b.commit);
        assert_ne!(a.patch, b.patch);
        assert_eq!(
            saved_files(&project, a.commit.as_deref().unwrap())?,
            ["a.rs", "seed"]
        );
        assert_eq!(
            saved_files(&project, b.commit.as_deref().unwrap())?,
            ["b.rs", "seed"]
        );
        assert!(fs::read_to_string(a.patch.unwrap())?.contains("a.rs"));
        assert!(fs::read_to_string(b.patch.unwrap())?.contains("b.rs"));
        Ok(())
    }

    #[test]
    fn from_saved_starts_at_saved_commit() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let parent = Worktree::create(&room, "parent")?;
        for name in ["one.rs", "two.rs"] {
            fs::write(parent.path.join(name), name)?;
        }
        let work = parent.save_stop_with(&room, "parent", Duration::ZERO)?;
        let saved = SavedStart {
            job: "parent".into(),
            commit: work.commit.clone().unwrap(),
            base: work.base.clone(),
            parents: Vec::new(),
        };
        // The room branch moves on; the saved work still starts from an ancestor of it.
        commit_file(&project, "room.rs", "room\n")?;

        let child = Worktree::create_from(&room, "child", Some(&saved))?;
        assert_eq!(fs::read_to_string(child.path.join("one.rs"))?, "one.rs");
        assert_eq!(fs::read_to_string(child.path.join("two.rs"))?, "two.rs");
        assert_eq!(child.base, saved.base);
        assert_eq!(git_text(&child.path, &["rev-parse", "HEAD"])?, saved.commit);
        // The child's work lands with the parent's.
        fs::write(child.path.join("three.rs"), "three")?;
        child.seal("child", &[".".into()])?;
        assert!(child.finish(&room, "child")?.is_none());
        for name in ["one.rs", "two.rs", "three.rs", "room.rs"] {
            assert!(project.join(name).is_file(), "{name}");
        }

        // A commit that is not there is refused, never a clean checkout.
        let missing = SavedStart {
            commit: "1".repeat(40),
            ..saved.clone()
        };
        let error = Worktree::create_from(&room, "orphan", Some(&missing))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("job parent has no saved work"), "{error}");
        let not_an_id = SavedStart {
            commit: "HEAD".into(),
            ..saved
        };
        let error = Worktree::create_from(&room, "garbage", Some(&not_an_id))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("job parent has no saved work"), "{error}");
        Ok(())
    }

    #[test]
    fn saved_diff_scan_finds_personal_data() {
        let allowed = [PathBuf::from("/home/me/project")];
        assert!(has_email("write to a.person@mail.corp-example.com today"));
        assert!(!has_email("noreply@anthropic.com"));
        assert!(!has_email("user@example.com and x@sub.example.org"));
        assert!(!has_email("crate@1.2.3 and @handle"));
        assert!(has_foreign_home_path("cd /home/other/secret", &allowed));
        assert!(has_foreign_home_path("open \"/Users/bob/x\"", &allowed));
        assert!(!has_foreign_home_path(
            "cargo in /home/me/project/target",
            &allowed
        ));
        assert!(!has_foreign_home_path("a /home/ alone", &allowed));
        let diff = "diff --git a/x b/x\n+++ b/x\n@@ -0,0 +4,2 @@\n+fine\n+mail bo@corp.io\n";
        assert_eq!(scan_saved_diff(diff, &allowed), ["x:5 email"]);
    }
}
