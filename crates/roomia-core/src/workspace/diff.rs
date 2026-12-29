use super::*;

/// One file a sealed job changes, from `git diff --numstat`. Binary files have no line counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

/// The files the sealed job head `head` changes against the starting commit of the job's
/// checkout (`git diff --numstat base..head`). Read-only: no state folder is created and no
/// lock is taken. The job's commits live in its private Git directory until it lands, so a
/// job whose checkout was removed has nothing to read.
pub(crate) fn sealed_numstat(room: &Room, id: &str, head: &str) -> Result<Vec<ChangedFile>> {
    ensure!(is_commit_id(head), "invalid job head {head:?}");
    let (git_dir, source) = sealed_git(room, id)?;
    merge_numstat(&git_dir, &source.base, head)
}

pub(crate) fn merge_numstat(dir: &Path, base: &str, head: &str) -> Result<Vec<ChangedFile>> {
    let range = format!("{base}..{head}");
    let output = worktree_git(
        dir,
        [
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            &range,
            "--",
        ],
    )?;
    Ok(parse_numstat(&output.stdout))
}

/// The private Git directory of job `id`'s checkout and the commit the job started from,
/// read from the worktree record without creating anything.
pub(crate) fn sealed_git(room: &Room, id: &str) -> Result<(PathBuf, MergeSource)> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid job id {id:?}"
    );
    let directory = roomia_platform::fs::canonicalize(state::base_path()?.join("worktrees"))
        .context("no job checkouts")?;
    let project = crate::room_locator::checkout_project(room)?;
    let layout = Layout::in_directory(room, id, project, &directory)?;
    let record_path = layout.job_dir().join(RECORD);
    ensure!(
        fs::symlink_metadata(&record_path)
            .with_context(|| format!("no checkout for job {id}"))?
            .is_file(),
        "worktree record {} must be a regular file",
        record_path.display()
    );
    let record: Record<MergeSource> = serde_json::from_slice(&fs::read(&record_path)?)
        .with_context(|| format!("invalid worktree record {}", record_path.display()))?;
    ensure!(
        record.version == RECORD_VERSION,
        "unsupported worktree record"
    );
    Ok((layout.common_git_dir, record.worktree))
}

/// Where a sealed job started and which branch it was queued for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MergeSource {
    pub base: String,
    pub target: String,
}

/// How the room branch already holds a sealed job's work (issue 123).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Holds {
    /// The job changed nothing (its head is its starting commit, or the same tree).
    Nothing,
    /// The job head itself is on the branch (a fast-forward or a merge of it).
    Commits,
    /// Every file the job changed is on the branch exactly as the job left it (a cherry-pick,
    /// a copy, a chair commit of the same changes), so merging the job would add nothing.
    Changes,
}

/// Whether `current` already holds the work between `base` and `head`, read in the Git
/// directory `dir` (which must reach all three commits). The test the merge queue's candidate
/// uses for "the room branch already holds the job's work", shared with the landed-outside
/// check so both agree.
pub(crate) fn holds_job_work(
    dir: &Path,
    base: &str,
    head: &str,
    current: &str,
) -> Result<Option<Holds>> {
    if head == base {
        return Ok(Some(Holds::Nothing));
    }
    let names = changed_names(dir, base, head)?;
    if names.is_empty() {
        return Ok(Some(Holds::Nothing));
    }
    if head == current || is_ancestor(dir, head, current)? {
        return Ok(Some(Holds::Commits));
    }
    if same_paths(dir, head, current, &names)? {
        return Ok(Some(Holds::Changes));
    }
    Ok(None)
}

pub(crate) fn changed_names(dir: &Path, base: &str, head: &str) -> Result<Vec<u8>> {
    Ok(worktree_git(
        dir,
        [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            base,
            head,
        ],
    )?
    .stdout)
}

pub(crate) fn same_paths(dir: &Path, head: &str, current: &str, names: &[u8]) -> Result<bool> {
    // Compare content and mode with literal pathspecs kept under the argument limits.
    for chunk in path_chunks(names) {
        let output = git_command(dir)
            .args([
                "--literal-pathspecs",
                "diff",
                "--quiet",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                head,
                current,
                "--",
            ])
            .args(chunk)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("could not run git")?;
        match output.status.code() {
            Some(0) => {}
            Some(1) => return Ok(false),
            _ => anyhow::bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }
    Ok(true)
}

/// NUL-separated Git paths in groups of at most 64 KiB, to pass after `--`.
pub(crate) fn path_chunks(nul_paths: &[u8]) -> Vec<Vec<Cow<'_, OsStr>>> {
    const CHUNK: usize = 64 * 1024;
    let mut chunks: Vec<Vec<Cow<'_, OsStr>>> = Vec::new();
    let mut size = CHUNK;
    for path in nul_paths.split(|byte| *byte == 0).filter(|p| !p.is_empty()) {
        if size + path.len() > CHUNK {
            chunks.push(Vec::new());
            size = 0;
        }
        size += path.len() + 1;
        if let Some(chunk) = chunks.last_mut() {
            chunk.push(roomia_platform::fs::os_str_from_bytes(path));
        }
    }
    chunks
}

/// `git diff --numstat -z --no-renames` output: `ADDED\tREMOVED\tPATH\0` per file, `-` for the
/// counts of a binary file.
pub(super) fn parse_numstat(bytes: &[u8]) -> Vec<ChangedFile> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .filter_map(|record| {
            let text = String::from_utf8_lossy(record);
            let mut fields = text.splitn(3, '\t');
            let added = fields.next()?.parse().ok();
            let removed = fields.next()?.parse().ok();
            Some(ChangedFile {
                path: fields.next()?.trim_start_matches('\n').to_owned(),
                added,
                removed,
            })
        })
        .collect()
}

/// Paths changed in the checkout at `dir`: tracked changes against `base` (default `HEAD`) and
/// untracked files that are not ignored. Used by `roomia check` to pick the commands.
pub fn changed_in_checkout(dir: &Path, base: Option<&str>) -> Result<Vec<PathBuf>> {
    let base = base.unwrap_or("HEAD");
    let tracked = worktree_git(
        dir,
        [
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=dirty",
            base,
            "--",
        ],
    )?;
    let untracked = worktree_git(dir, ["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut paths = nul_paths(&tracked.stdout);
    for path in nul_paths(&untracked.stdout) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// The commit the own changes of `head` start at. For a landed job `from` is the room branch
/// before the landing and `base` the commit the job started from.
///
/// The fork of `head` from `from` alone is not enough: a job started from pending jobs has their
/// commits, or a merge of them that the room branch never gets, in `base`, and the fork lies
/// before some of that work. So the diff starts at `base`, unless the job took in newer room
/// commits since (a conflict resolution or a rebase), which the fork then shows.
pub(super) fn own_start(
    project: &Path,
    from: &str,
    head: &str,
    base: Option<&str>,
) -> Result<String> {
    let base =
        base.filter(|base| is_commit_id(base) && is_ancestor(project, base, head).unwrap_or(false));
    let Some(base) = base else {
        return git_text(project, &["merge-base", from, head]);
    };
    for fork in git_text(project, &["merge-base", "--all", from, head])?.lines() {
        if !is_ancestor(project, fork, base)? {
            return Ok(fork.to_owned());
        }
    }
    Ok(base.to_owned())
}

/// What the commit `head` of the project adds itself (see [`own_start`]), and the commit the
/// diff starts at, so work of others that was already in `from` or in `base` is left out.
pub(crate) fn diff_from(
    project: &Path,
    from: &str,
    head: &str,
    base: Option<&str>,
) -> Result<(String, String)> {
    let start = own_start(project, from, head, base)?;
    let diff = patch_text(patch_between(project, &start, head)?);
    Ok((start, diff))
}

/// The files `head` changes itself, as [`diff_from`] shows them.
pub(crate) fn numstat_from(
    project: &Path,
    from: &str,
    head: &str,
    base: Option<&str>,
) -> Result<Vec<ChangedFile>> {
    let start = own_start(project, from, head, base)?;
    merge_numstat(project, &start, head)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn sealed_numstat_counts_each_files_lines_against_the_base() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        let room = Room::init(&project)?;
        let job = Worktree::create(&room, "counted")?;
        fs::write(job.path.join("new.txt"), "a\nb\n")?;
        fs::write(job.path.join("blob.bin"), [0u8, 1, 2, 0])?;
        let head = job.seal("counted", &[".".into()])?;
        let mut files = sealed_numstat(&room, "counted", &head)?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let file = |path: &str, added, removed| ChangedFile {
            path: path.into(),
            added,
            removed,
        };
        assert_eq!(
            files,
            [
                file("blob.bin", None, None),
                file("new.txt", Some(2), Some(0))
            ]
        );
        assert!(sealed_numstat(&room, "missing", &head).is_err());
        assert!(sealed_numstat(&room, "counted", "HEAD").is_err());
        assert!(sealed_numstat(&room, "../counted", &head).is_err());
        assert_eq!(
            parse_numstat(b"1\t2\ta b.rs\0-\t-\timg.png\0"),
            [
                file("a b.rs", Some(1), Some(2)),
                file("img.png", None, None)
            ]
        );
        Ok(())
    }
}
