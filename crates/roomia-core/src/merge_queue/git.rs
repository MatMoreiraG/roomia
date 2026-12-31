use super::*;

pub(super) fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    roomia_platform::fs::open_nofollow(path, &mut options)
}

pub(super) fn project_head(room: &Room) -> Result<String> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    git_text(&project, &["rev-parse", "--verify", "HEAD^{commit}"])
}

/// The job's sealed head changes nothing against the room branch: its tree equals the tree at
/// the merge base with the room checkout's HEAD (also true when the head is already on it).
pub fn adds_nothing(room: &Room, id: &str) -> Result<bool> {
    let pending = PendingMerge::load(room, id)?;
    let path = pending.worktree.path.as_path();
    let room_head = project_head(room)?;
    let base = git_text(path, &["merge-base", &room_head, &pending.head])?;
    Ok(git_text(path, &["rev-parse", &format!("{base}^{{tree}}")])?
        == git_text(path, &["rev-parse", &format!("{}^{{tree}}", pending.head)])?)
}

/// A status refresh may see a blocked job between the fast-forward and recovery.
/// Both individual and batch landings save the candidate on each member's entry.
pub(crate) fn landed_candidate(room: &Room, id: &str) -> Result<bool> {
    let queue = Queue {
        dir: snapshot_dir(room)?,
    };
    let room_key = registry::storage_key(&registry::directory()?, room)?;
    let suffix = format!("-{room_key}-{id}.json");
    for path in queue.entries()? {
        if !file_name(&path).ends_with(&suffix) {
            continue;
        }
        // As in `is_landing`, an entry nobody can read or place does not hold the job.
        let Ok(Some(entry)) = read_entry(&path) else {
            continue;
        };
        if entry.id == id
            && entry.state == EntryState::Landing
            && entry.room.path(&path).is_ok_and(|path| path == room.path())
            && let Some(commit) = entry.candidate.as_ref().and_then(Candidate::commit)
            && on_branch(room, entry.target(), commit)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The queue is landing the job, or a dead process moved the room branch and no recovery has
/// recorded it yet. A cancel, a close and a dismissal ask this under the jobs lock, which the
/// `Landing` mark is also written under.
///
/// While someone has the turn, a `Landing` entry counts whoever queued it: the process that lands a
/// batch has it, and so has the Git command of a killed one, which still moves the branch.
pub(crate) fn is_landing(room: &Room, id: &str) -> Result<bool> {
    let queue = Queue::open(room)?;
    let room_key = registry::storage_key(&registry::directory()?, room)?;
    let suffix = format!("-{room_key}-{id}.json");
    for path in queue.entries()? {
        if !file_name(&path).ends_with(&suffix) {
            continue;
        }
        let Ok(Some(entry)) = read_entry(&path) else {
            continue;
        };
        let reached = |commit: &str| on_branch(room, entry.target(), commit).unwrap_or(false);
        if entry.state == EntryState::Landing
            && (entry.holder_alive(room.path())
                // Without the queue lock, which a folder rename holds while it reads the jobs.
                || queue.try_lock_turn()?.is_none()
                || entry
                    .candidate
                    .as_ref()
                    .and_then(Candidate::commit)
                    .is_some_and(reached))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `branch`, a full ref name, holds `commit`. The room checkout's `HEAD` says nothing about
/// a landing: it can be detached or on another branch.
pub(super) fn on_branch(room: &Room, branch: &str, commit: &str) -> Result<bool> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    branch_holds(&project, branch, commit)
}

/// [`on_branch`] in the canonical `project`. An error is never an answer: taking it for a no could
/// land work twice.
pub(super) fn branch_holds(project: &Path, branch: &str, commit: &str) -> Result<bool> {
    let output = git(project)
        .args(["cat-file", "-e", commit])
        .output()
        .context("could not run git")?;
    match output.status.code() {
        Some(0) => {}
        // A commit the project does not have cannot be on its branch.
        Some(1) => return Ok(false),
        _ => bail!(
            "git cat-file failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
    let tip = format!("{branch}^{{commit}}");
    let tip = git_text(project, &["rev-parse", "--verify", &tip])?;
    workspace::is_ancestor(project, commit, &tip)
}

pub(super) fn abort_conflict(path: &Path, head: &str, parent: &str) -> Result<()> {
    if git_text(path, &["rev-parse", "--verify", "MERGE_HEAD"])
        .as_deref()
        .ok()
        == Some(parent)
        && git_text(path, &["rev-parse", "HEAD"]).as_deref().ok() == Some(head)
    {
        git_text(path, &["merge", "--abort"])?;
    }
    Ok(())
}

pub(super) fn unmerged_paths(path: &Path) -> Result<BTreeSet<PathBuf>> {
    let output = git(path).args(["ls-files", "-u", "-z"]).output()?;
    ensure!(output.status.success(), "could not read the unmerged index");
    Ok(output
        .stdout
        .split(|&byte| byte == 0)
        .filter_map(|entry| entry.splitn(2, |&byte| byte == b'\t').nth(1))
        .map(|path| roomia_platform::fs::path_from_bytes(path).into_owned())
        .collect())
}

pub(super) fn has_merge_markers(path: &Path) -> bool {
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let Ok(file) = platform::os::fs::open_nofollow(path, OpenOptions::new().read(true)) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .any(|line| {
            line.strip_suffix(" HEAD")
                .is_some_and(|prefix| !prefix.is_empty() && prefix.bytes().all(|byte| byte == b'<'))
        })
}

pub(super) fn ensure_no_conflict_markers(path: &Path) -> Result<()> {
    let output = git(path)
        .env("LC_ALL", "C")
        .args(["diff", "--cached", "--check", "--"])
        .output()
        .context("could not check the resolution for conflict markers")?;
    let markers: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.ends_with(": leftover conflict marker"))
        .map(str::to_owned)
        .collect();
    ensure!(
        markers.is_empty(),
        "conflict markers remain in the proposed resolution: {}",
        markers.join(", ")
    );
    ensure!(
        output
            .status
            .code()
            .is_some_and(|code| matches!(code, 0 | 2)),
        "could not check the resolution for conflict markers: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub(super) fn git_text(path: &Path, args: &[&str]) -> Result<String> {
    let output = git(path).args(args).output().context("could not run git")?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.first().unwrap_or(&""),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

/// Git with hooks, fsmonitor and inherited Git variables off, naming roomia's own folders.
pub(super) fn git(path: &Path) -> Command {
    workspace::git_command(path)
}

#[cfg(test)]
#[cfg(unix)]
mod landed_candidate_tests {
    use super::*;
    use crate::merge_queue::test_support::Fixture;

    #[test]
    fn an_unreadable_or_foreign_entry_does_not_hold_a_landing() -> Result<()> {
        let fx = Fixture::new()?;
        let queue = fx.queue()?;
        let entry = fx.dead_entry("q1abc", EntryState::Landing, &fx.base, 0);
        fs::write(queue.append(&fx.room, &entry)?, "{")?;
        // Another room's entry of a job with the same id.
        let foreign = format!("{:020}-{}-q1abc.json", 99, "0".repeat(64));
        fs::write(queue.dir.join(foreign), "{")?;
        assert!(!landed_candidate(&fx.room, "q1abc")?);
        Ok(())
    }
}
