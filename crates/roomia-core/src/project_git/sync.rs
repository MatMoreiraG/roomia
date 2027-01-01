//! Fetch and explicit fast-forward synchronization for the Project view.
//!
//! [`fetch`] only updates the remote-tracking ref of the current branch's upstream. Integrating it
//! is a separate step: show the [`SyncPreview`], then pass it to [`fast_forward`], which never
//! merges, rebases, stashes, or overwrites local work.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    MAX_METADATA_BYTES, git_cmd, repo_root, resolve_commit, run_git_bounded,
    write_guard::{WriteGuard, WriteRequest},
};
use crate::room::Room;

/// The current branch compared with its upstream, as last fetched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPreview {
    pub branch: String,
    /// Full ref name of the upstream, normally a remote-tracking ref.
    pub upstream: String,
    pub head_oid: String,
    pub upstream_oid: String,
    /// Commits only on the current branch.
    pub ahead: u64,
    /// Commits only on the upstream.
    pub behind: u64,
}

impl SyncPreview {
    pub fn diverged(&self) -> bool {
        self.ahead > 0 && self.behind > 0
    }

    /// Whether to offer [`fast_forward`]. Local changes can still make it refuse.
    pub fn can_fast_forward(&self) -> bool {
        self.ahead == 0 && self.behind > 0
    }
}

/// The current branch and its configured upstream, whose tracking ref may not exist yet.
struct Tracking {
    branch: String,
    upstream: String,
    remote: String,
    remote_ref: String,
}

impl Tracking {
    fn read(root: &Path) -> Result<Self> {
        let mut head = git_cmd(root);
        head.args(["symbolic-ref", "-q", "HEAD"]);
        let out =
            run_git_bounded(head, MAX_METADATA_BYTES, false, false).context("HEAD is detached")?;
        let reference = std::str::from_utf8(&out.stdout)
            .context("local branch name is not UTF-8")?
            .trim_end();
        let branch = reference
            .strip_prefix("refs/heads/")
            .context("HEAD is not on a local branch")?;

        let mut cmd = git_cmd(root);
        cmd.args([
            "for-each-ref",
            "--format=%(upstream)%00%(upstream:remotename)%00%(upstream:remoteref)",
            reference,
        ]);
        let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
        let text = std::str::from_utf8(&out.stdout).context("upstream name is not UTF-8")?;
        let mut fields = text.trim_end_matches(['\r', '\n']).split('\0');
        let mut field = || fields.next().unwrap_or_default().to_owned();
        let (upstream, remote, remote_ref) = (field(), field(), field());
        // An unborn branch has no ref to list.
        ensure!(!text.is_empty(), "HEAD has no commit yet");
        ensure!(!upstream.is_empty(), "branch {branch:?} has no upstream");
        Ok(Self {
            branch: branch.to_owned(),
            upstream,
            remote,
            remote_ref,
        })
    }
}

/// Compares the current branch with its upstream without contacting the remote.
pub fn preview(repo: &Path) -> Result<SyncPreview> {
    let root = repo_root(repo)?;
    let tracking = Tracking::read(&root)?;
    let head_oid = resolve_commit(&root, "HEAD")?;
    let upstream_oid = resolve_commit(&root, &tracking.upstream)
        .context("the upstream is missing locally; fetch first")?;

    let mut cmd = git_cmd(&root);
    cmd.args([
        "rev-list",
        "--left-right",
        "--count",
        &format!("{head_oid}...{upstream_oid}"),
    ]);
    let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
    let counts = String::from_utf8_lossy(&out.stdout);
    let mut counts = counts.split_whitespace();
    let mut count = || -> Result<u64> {
        counts
            .next()
            .context("missing commit count")?
            .parse()
            .context("invalid commit count")
    };
    let (ahead, behind) = (count()?, count()?);

    Ok(SyncPreview {
        branch: tracking.branch,
        upstream: tracking.upstream,
        head_oid,
        upstream_oid,
        ahead,
        behind,
    })
}

/// Fetches the upstream of the current branch and returns the new comparison. It contacts the
/// remote, so it can take long.
///
/// It takes no [`WriteGuard`]: only the upstream's remote-tracking ref moves, and holding the
/// workspace lock over the network would stall landings.
pub fn fetch(repo: &Path) -> Result<SyncPreview> {
    let root = repo_root(repo)?;
    let tracking = Tracking::read(&root)?;
    // A local upstream, or a refspec that maps into local branches, must not be written.
    ensure!(
        tracking.remote != "." && tracking.upstream.starts_with("refs/remotes/"),
        "the upstream of {:?} is not a remote-tracking branch",
        tracking.branch
    );
    let mut cmd = git_cmd(&root);
    cmd.args([
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-prune",
        "--no-recurse-submodules",
        // Without this, configured refspecs could update other refs as well.
        "--refmap=",
        "--",
        &tracking.remote,
        &format!("+{}:{}", tracking.remote_ref, tracking.upstream),
    ]);
    run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)
        .with_context(|| format!("could not fetch from {:?}", tracking.remote))?;
    preview(&root)
}

/// Moves the current branch and worktree to the reviewed upstream commit.
///
/// Capture `request` (with no selected paths) before `reviewed`. Refuses when either is stale, when
/// the branches diverged, or when Git would overwrite a modified, untracked, or ignored file.
/// Local changes to other files are kept.
pub fn fast_forward(room: &Room, request: &WriteRequest, reviewed: &SyncPreview) -> Result<()> {
    let guard = WriteGuard::acquire(room, request)?;
    let root = guard.revalidate()?;
    ensure!(
        preview(root)? == *reviewed,
        "the branch or its upstream changed since the review; review again"
    );
    ensure!(
        !reviewed.diverged(),
        "the branch and its upstream diverged; integrate them yourself"
    );
    ensure!(reviewed.can_fast_forward(), "nothing to fast-forward");

    let mut cmd = git_cmd(guard.revalidate()?);
    cmd.args([
        "merge",
        "--ff-only",
        // These override what the repository's configuration may ask for.
        "--no-squash",
        "--no-autostash",
        "--no-overwrite-ignore",
        // A long summary would exceed the output bound and stop Git halfway.
        "--quiet",
        "--no-stat",
        &reviewed.upstream_oid,
    ]);
    run_git_bounded(cmd, MAX_METADATA_BYTES, false, false).context("could not fast-forward")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;
    use crate::state::test_state::StateHome;

    fn git(root: &Path, args: &[&str]) -> Result<()> {
        let mut cmd = crate::test_git(root);
        cmd.args(["-c", "user.name=Ada", "-c", "user.email=ada@example.test"])
            .args(args);
        run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
        Ok(())
    }

    fn commit(root: &Path, file: &str, text: &str) -> Result<()> {
        fs::write(root.join(file), text)?;
        git(root, &["add", "-f", file])?;
        git(root, &["commit", "-qm", file])
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        /// Another clone, which moves the remote on.
        other: PathBuf,
        project: PathBuf,
        room: Room,
        _state: StateHome,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let base = roomia_platform::fs::canonicalize(temp.path())?;
            let state = StateHome::set(base.join("state"));
            let (other, project) = (base.join("other"), base.join("project"));
            git(&base, &["init", "-q", "--bare", "-b", "main", "origin"])?;
            git(&base, &["clone", "-q", "origin", "other"])?;
            git(&other, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
            fs::write(other.join(".gitignore"), "/ignored\n")?;
            git(&other, &["add", ".gitignore"])?;
            commit(&other, "file", "base")?;
            git(&other, &["push", "-q", "origin", "main"])?;
            git(&base, &["clone", "-q", "origin", "project"])?;
            let room = Room::init_with_workspace(base.join("room"), Some(&project))?;
            Ok(Self {
                _temp: temp,
                other,
                project,
                room,
                _state: state,
            })
        }

        fn push(&self, file: &str, text: &str) -> Result<()> {
            commit(&self.other, file, text)?;
            git(&self.other, &["push", "-q", "origin", "main"])
        }

        fn request(&self) -> Result<WriteRequest> {
            WriteRequest::capture(&self.room, &[])
        }

        fn sync(&self, reviewed: &SyncPreview) -> Result<()> {
            fast_forward(&self.room, &self.request()?, reviewed)
        }
    }

    #[test]
    fn fetch_moves_only_the_tracking_ref_until_fast_forwarded() -> Result<()> {
        let fixture = Fixture::new()?;
        let project = &fixture.project;
        let start = preview(project)?;
        assert!(!start.can_fast_forward());
        assert!(fixture.sync(&start).is_err());

        fixture.push("file", "next")?;
        let fetched = fetch(project)?;
        assert_eq!((fetched.ahead, fetched.behind), (0, 1));
        assert_eq!(fetched.head_oid, start.head_oid);
        assert_eq!(fs::read_to_string(project.join("file"))?, "base");

        // Changes to files the upstream did not touch are kept.
        fs::write(project.join(".gitignore"), "/ignored\n/mine\n")?;
        fixture.sync(&fetched)?;
        assert_eq!(resolve_commit(project, "HEAD")?, fetched.upstream_oid);
        assert_eq!(fs::read_to_string(project.join("file"))?, "next");
        assert_eq!(
            fs::read_to_string(project.join(".gitignore"))?,
            "/ignored\n/mine\n"
        );
        Ok(())
    }

    #[test]
    fn refuses_to_overwrite_local_work() -> Result<()> {
        for (file, staged) in [
            ("file", false),
            ("file", true),
            ("new", false),
            ("ignored", false),
        ] {
            let fixture = Fixture::new()?;
            let project = &fixture.project;
            fixture.push(file, "theirs")?;
            let fetched = fetch(project)?;
            fs::write(project.join(file), "mine")?;
            if staged {
                git(project, &["add", file])?;
            }
            // Configuration must not turn the refusal into a stash.
            git(project, &["config", "merge.autoStash", "true"])?;
            assert!(fixture.sync(&fetched).is_err(), "overwrote {file}");
            assert_eq!(fs::read_to_string(project.join(file))?, "mine");
            assert_eq!(resolve_commit(project, "HEAD")?, fetched.head_oid);
        }
        Ok(())
    }

    #[test]
    fn refuses_diverged_branches_and_stale_reviews() -> Result<()> {
        let fixture = Fixture::new()?;
        let project = &fixture.project;
        fixture.push("theirs", "1")?;
        let reviewed = fetch(project)?;
        fixture.push("theirs", "2")?;
        fetch(project)?;
        assert!(fixture.sync(&reviewed).is_err());

        let request = fixture.request()?;
        commit(project, "mine", "mine")?;
        let diverged = preview(project)?;
        assert!(diverged.diverged());
        assert!(!diverged.can_fast_forward());
        assert!(fast_forward(&fixture.room, &request, &diverged).is_err());
        assert!(fixture.sync(&diverged).is_err());
        assert_eq!(resolve_commit(project, "HEAD")?, diverged.head_oid);
        Ok(())
    }

    #[test]
    fn needs_a_branch_with_a_remote_upstream() -> Result<()> {
        let fixture = Fixture::new()?;
        let project = &fixture.project;
        git(project, &["switch", "-qc", "local"])?;
        assert!(preview(project).is_err());
        assert!(fetch(project).is_err());
        git(project, &["branch", "--set-upstream-to=main"])?;
        assert!(fetch(project).is_err());
        git(project, &["switch", "-q", "--detach"])?;
        assert!(preview(project).is_err());

        // A missing tracking ref is restored by a fetch.
        git(project, &["switch", "-q", "main"])?;
        git(project, &["update-ref", "-d", "refs/remotes/origin/main"])?;
        assert!(preview(project).is_err());
        assert_eq!(fetch(project)?.behind, 0);
        Ok(())
    }
}
