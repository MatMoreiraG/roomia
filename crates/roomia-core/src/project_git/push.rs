//! Preview and publish one branch, independent of Git's default push refspecs.

use std::path::Path;
use std::process::Output;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::repo_root;
use crate::workspace;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushCommit {
    pub sha: String,
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPreview {
    pub branch: String,
    pub head: String,
    pub remote: String,
    pub push_url: String,
    /// Fully qualified destination, including refs/heads/.
    pub destination: String,
    /// None means the destination branch must still be absent.
    pub remote_head: Option<String>,
    pub set_upstream: bool,
    pub commits: Vec<PushCommit>,
}

/// Use the configured upstream, falling back to the same branch on origin or the sole remote.
pub fn preview_push(repo: &Path) -> Result<PushPreview> {
    let root = repo_root(repo)?;
    preview(&root)
}

/// Revalidate the entire preview before publishing the exact approved commit.
pub fn push(repo: &Path, approved: &PushPreview) -> Result<()> {
    let root = repo_root(repo)?;
    let current = preview(&root).context("cannot refresh push preview")?;
    ensure!(&current == approved, "stale push preview, preview again");

    // A raw object ID pins the source even if the worktree changes during push.
    // Leave Git's fast-forward protection enabled and suppress implicit extra refs.
    let refspec = format!("{}:{}", current.head, current.destination);
    git(
        &root,
        &[
            "push",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            &current.remote,
            &refspec,
        ],
    )?;

    // Git cannot infer a local tracking branch from an object ID refspec.
    if current.set_upstream {
        let tracking = format!("refs/remotes/{}/{}", current.remote, current.branch);
        git(
            &root,
            &[
                "branch",
                &format!("--set-upstream-to={tracking}"),
                "--",
                &current.branch,
            ],
        )
        .context("push succeeded but setting upstream failed")?;
    }
    Ok(())
}

fn preview(root: &Path) -> Result<PushPreview> {
    let (branch, head) = local_head(root)?;
    let remote = config(root, &format!("branch.{branch}.remote"))?;
    let merge = config(root, &format!("branch.{branch}.merge"))?;
    let (remote, destination, set_upstream) = match (remote, merge) {
        (Some(remote), Some(merge)) => (remote, merge, false),
        (None, None) => {
            let names = git(root, &["remote"])?;
            let remote = match names.lines().collect::<Vec<_>>().as_slice() {
                [] => bail!("no Git remote configured"),
                [only] => *only,
                names if names.contains(&"origin") => "origin",
                _ => bail!("ambiguous push destination, configure an upstream"),
            };
            (remote.to_owned(), format!("refs/heads/{branch}"), true)
        }
        _ => bail!("incomplete upstream configuration"),
    };
    ensure!(
        !remote.is_empty() && remote != "." && !remote.starts_with('-'),
        "invalid remote"
    );
    ensure!(
        destination.starts_with("refs/heads/"),
        "expected a branch"
    );
    git(root, &["check-ref-format", &destination])?;

    let urls = git(root, &["remote", "get-url", "--push", "--all", &remote])?;
    ensure!(urls.lines().count() == 1, "expected a single push URL");
    let push_url = urls.lines().next().context("missing push URL")?.to_owned();
    ensure!(!push_url.is_empty(), "empty push URL");
    // Tracking refs may be stale, and the fetch and push URLs may differ.
    let heads = git(root, &["ls-remote", "--heads", "--", &push_url])?;
    let mut remote_head = None;
    let mut tips = Vec::new();
    for line in heads.lines() {
        let (sha, name) = line.split_once('\t').context("invalid remote ref")?;
        ensure!(
            matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid remote object ID"
        );
        if name == destination {
            remote_head = Some(sha.to_owned());
        }
        tips.push(sha);
    }

    let mut args = vec![
        "log",
        "--no-show-signature",
        "--no-patch",
        "-z",
        "--format=%H %s",
        &head,
    ];
    if let Some(old) = &remote_head {
        git(root, &["merge-base", "--is-ancestor", old, &head])
            .context("cannot confirm a fast-forward, fetch and integrate remote changes")?;
        args.extend(["--not", old.as_str()]);
    } else if !tips.is_empty() {
        // On creation, exclude history already published on other remote branches.
        args.push("--not");
        args.extend(tips);
    }
    let log = git(root, &args).context("cannot list outgoing commits, fetch and preview again")?;
    let commits = log
        .split_terminator('\0')
        .map(|entry| {
            let (sha, subject) = entry.split_once(' ').context("invalid commit summary")?;
            Ok(PushCommit {
                sha: sha.to_owned(),
                subject: subject.to_owned(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let (checked_branch, checked_head) = local_head(root)?;
    ensure!(
        checked_branch == branch && checked_head == head,
        "branch changed during push preview"
    );
    Ok(PushPreview {
        branch,
        head,
        remote,
        push_url,
        destination,
        remote_head,
        set_upstream,
        commits,
    })
}

fn local_head(root: &Path) -> Result<(String, String)> {
    let name = git(root, &["symbolic-ref", "--quiet", "HEAD"])
        .context("push requires a checked out branch")?;
    let branch = name
        .trim_end()
        .strip_prefix("refs/heads/")
        .context("invalid branch")?;
    let head = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    Ok((branch.to_owned(), head.trim().to_owned()))
}

fn config(root: &Path, key: &str) -> Result<Option<String>> {
    let output = run(root, &["config", "--get-all", key])?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let values = checked(output)?;
    ensure!(values.lines().count() == 1, "ambiguous {key}");
    Ok(values.lines().next().map(str::to_owned))
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    checked(run(root, args)?)
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = workspace::git_command(root);
    cmd.arg("--literal-pathspecs")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .context("run git")
}

fn checked(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "git failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn repository() -> Result<TempDir> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--initial-branch=main", "."])?;
        git(root, &["config", "user.name", "Push Test"])?;
        git(root, &["config", "user.email", "push@example.invalid"])?;
        git(
            root,
            &["init", "--bare", "--initial-branch=main", "remote.git"],
        )?;
        git(root, &["remote", "add", "origin", "./remote.git"])?;
        commit(root, "first")?;
        Ok(dir)
    }

    fn commit(root: &Path, subject: &str) -> Result<()> {
        git(
            root,
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", subject],
        )?;
        Ok(())
    }

    fn remote_tip(root: &Path) -> Result<String> {
        let args = ["--git-dir=remote.git", "rev-parse", "refs/heads/main"];
        Ok(git(root, &args)?.trim().to_owned())
    }

    #[test]
    fn first_push_sets_upstream_and_next_preview_only_lists_new_commits() -> Result<()> {
        let dir = repository()?;
        let root = dir.path();
        let first = preview_push(root)?;
        assert_eq!(first.remote, "origin");
        assert_eq!(first.push_url, "./remote.git");
        assert_eq!(first.destination, "refs/heads/main");
        assert_eq!(first.remote_head, None);
        assert!(first.set_upstream);
        assert_eq!(first.commits.len(), 1);
        assert_eq!(first.commits[0].sha, first.head);
        assert_eq!(first.commits[0].subject, "first");
        push(root, &first)?;
        assert_eq!(remote_tip(root)?, first.head);
        let upstream = git(root, &["rev-parse", "--abbrev-ref", "@{upstream}"])?;
        assert_eq!(upstream.trim(), "origin/main");

        commit(root, "second")?;
        let next = preview_push(root)?;
        assert!(!next.set_upstream);
        assert_eq!(next.remote_head.as_ref(), Some(&first.head));
        assert_eq!(next.commits.len(), 1);
        assert_eq!(next.commits[0].subject, "second");
        push(root, &next)?;
        assert_eq!(remote_tip(root)?, next.head);
        Ok(())
    }

    #[test]
    fn honors_an_upstream_with_a_different_branch_name() -> Result<()> {
        let dir = repository()?;
        let root = dir.path();
        push(root, &preview_push(root)?)?;
        git(root, &["branch", "-m", "local"])?;
        commit(root, "from local")?;
        let approved = preview_push(root)?;
        assert_eq!(approved.branch, "local");
        assert_eq!(approved.destination, "refs/heads/main");
        push(root, &approved)?;
        assert_eq!(remote_tip(root)?, approved.head);
        Ok(())
    }

    #[test]
    fn rejects_a_changed_branch_even_at_the_same_commit() -> Result<()> {
        let dir = repository()?;
        let root = dir.path();
        let first = preview_push(root)?;
        git(root, &["checkout", "-b", "topic"])?;
        assert!(push(root, &first).is_err());
        let topic = preview_push(root)?;
        commit(root, "unapproved")?;
        assert!(push(root, &topic).is_err());
        assert!(git(root, &["ls-remote", "--heads", "origin"])?.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_a_remote_rewind_even_when_push_would_fast_forward() -> Result<()> {
        let dir = repository()?;
        let root = dir.path();
        let first = preview_push(root)?;
        push(root, &first)?;
        commit(root, "second")?;
        push(root, &preview_push(root)?)?;
        commit(root, "third")?;
        let approved = preview_push(root)?;
        git(
            root,
            &[
                "--git-dir=remote.git",
                "update-ref",
                "refs/heads/main",
                &first.head,
            ],
        )?;
        assert!(push(root, &approved).is_err());
        assert_eq!(remote_tip(root)?, first.head);
        Ok(())
    }

    #[test]
    fn rejects_a_changed_push_url_even_for_an_empty_remote() -> Result<()> {
        let dir = repository()?;
        let root = dir.path();
        let approved = preview_push(root)?;
        git(root, &["init", "--bare", "other.git"])?;
        git(
            root,
            &["remote", "set-url", "--push", "origin", "./other.git"],
        )?;
        assert!(push(root, &approved).is_err());
        assert!(git(root, &["ls-remote", "--heads", "./other.git"])?.is_empty());
        Ok(())
    }

    #[test]
    fn refuses_non_fast_forward_and_keeps_remote_history() -> Result<()> {
        let dir = repository()?;
        let root = dir.path();
        let initial = preview_push(root)?;
        push(root, &initial)?;
        commit(root, "published")?;
        let published = preview_push(root)?;
        push(root, &published)?;
        git(root, &["reset", "--soft", &initial.head])?;
        commit(root, "divergent")?;
        assert!(preview_push(root).is_err());
        assert_eq!(remote_tip(root)?, published.head);
        Ok(())
    }
}
