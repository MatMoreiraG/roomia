use super::*;

pub(super) fn worktree_project() -> Result<(tempfile::TempDir, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let project = roomia_platform::fs::canonicalize(dir.path())?.join("project");
    fs::create_dir(&project)?;
    worktree_git(&project, ["init", "-q", "-b", "main"])?;
    fs::write(project.join("seed"), "shared object")?;
    worktree_git(&project, ["add", "seed"])?;
    worktree_git(&project, ["commit", "-q", "-m", "base"])?;
    Ok((dir, project))
}

pub(super) fn commit_file(path: &Path, name: &str, content: &str) -> Result<String> {
    fs::write(path.join(name), content)?;
    worktree_git(path, ["add", "--", name])?;
    worktree_git(path, ["commit", "-qm", name])?;
    git_text(path, &["rev-parse", "HEAD"])
}

pub(super) fn assert_worktree_retained(job: &Worktree, head: &str) -> Result<()> {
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

pub(super) fn assert_worktree_removed(job: &Worktree) {
    assert!(!job.common_git_dir.parent().unwrap().exists());
    assert!(worktree_git(&job.project, ["show-ref", "--verify", &job.base_ref]).is_err());
}

pub(super) fn room_head(project: &Path) -> Result<String> {
    git_text(project, &["rev-parse", "HEAD"])
}
