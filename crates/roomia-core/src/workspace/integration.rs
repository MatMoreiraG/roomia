use super::*;

/// A detached checkout per workspace, reused across merges, where candidates are tested
/// outside the user's folder. Its Git directory sits next to the checkout rather than in it,
/// so code run in the checkout cannot plant Git configuration that Roomia would later run.
/// Holds a lock for its lifetime, so one process uses it at a time.
pub(crate) struct IntegrationCheckout {
    path: PathBuf,
    git_dir: PathBuf,
    alternates: Vec<u8>,
    _lock: UnlockOnDrop,
}

/// Opens (creating on first use) the integration checkout of the room's workspace. It
/// lives at `<state>/worktrees/<workspace key>.integration`; the dot keeps it apart from
/// job keys, whose ids cannot contain one.
pub(crate) fn integration_checkout(room: &Room) -> Result<IntegrationCheckout> {
    let project = roomia_platform::fs::canonicalize(room.workspace())?;
    let key = storage_key(room, &project)?;
    ensure_checkout_root(&project)?;
    let (_, shared_objects) = shared_git(&project)?;
    let directory = state::directory("worktrees")?;
    state::external(&directory, room)?;
    let root = integration_root(&directory, &key);
    fs::create_dir_all(&root)?;
    let lock = open_lock(&root.join("lock"))?;
    acquire(&lock, Access::Exclusive)?;
    let lock = UnlockOnDrop(lock);
    let git_dir = root.join("git");
    let path = root.join("checkout");
    ensure!(
        shared_objects.to_str().is_some() && path.to_str().is_some(),
        "integration checkout paths must be UTF-8"
    );
    if !fs::symlink_metadata(git_dir.join("HEAD")).is_ok_and(|meta| meta.is_file()) {
        // First use, or an earlier creation was interrupted.
        match fs::remove_dir_all(&git_dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        worktree_git(
            &root,
            [
                OsStr::new("init"),
                OsStr::new("--quiet"),
                OsStr::new("--bare"),
                OsStr::new("--"),
                git_dir.as_os_str(),
            ],
        )?;
        let config = git_dir.join("config");
        worktree_git(
            &git_dir,
            [
                OsStr::new("config"),
                OsStr::new("--file"),
                config.as_os_str(),
                OsStr::new("core.bare"),
                OsStr::new("false"),
            ],
        )?;
    }
    // Read every commit from the project's objects; the private repository keeps no refs.
    let alternates = integration_alternates(&shared_objects)?;
    atomic_write(&git_dir.join("objects/info/alternates"), &alternates)?;
    fs::create_dir_all(&path)?;
    Ok(IntegrationCheckout {
        path,
        git_dir,
        alternates,
        _lock: lock,
    })
}

pub(super) fn integration_root(directory: &Path, key: &str) -> PathBuf {
    directory.join(format!("{key}.integration"))
}

fn integration_alternates(objects: &Path) -> Result<Vec<u8>> {
    let text = objects.to_str().context("Git object path must be UTF-8")?;
    ensure!(!text.contains('\n'), "Git object path contains a newline");
    Ok(format!("{text}\n").into_bytes())
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn prepare_integration_rename(
    base: &Path,
    location: &crate::room_locator::RoomLocation,
) -> Result<Option<crate::room_locator::journal::FileEdit>> {
    use crate::room_locator::journal::FileEdit;

    let Some(path) = integration_dependency(base, &location.workspace_key)? else {
        return Ok(None);
    };
    let (_, objects) = shared_git(&location.recorded_workspace)?;
    let before = FileEdit::read(&path)?;
    ensure!(
        before == integration_alternates(&objects)?,
        "the integration checkout's object alternates changed at {}",
        path.display()
    );
    let after = integration_alternates(&location.remap_path(&objects))?;
    if after == before {
        return Ok(None);
    }
    Ok(Some(FileEdit::new(location, &path, &before, after)?))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn verify_integration_rename(
    base: &Path,
    location: &crate::room_locator::RoomLocation,
) -> Result<()> {
    use crate::room_locator::journal::FileEdit;

    let Some(path) = integration_dependency(base, &location.workspace_key)? else {
        return Ok(());
    };
    let (_, objects) = shared_git(&location.workspace)?;
    ensure!(
        FileEdit::read(&path)? == integration_alternates(&objects)?,
        "the integration checkout's object alternates need repair at {}",
        path.display()
    );
    Ok(())
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn integration_dependency(base: &Path, key: &str) -> Result<Option<PathBuf>> {
    let directory = base.join("worktrees");
    let path = integration_root(&directory, key).join("git/objects/info/alternates");
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(
            roomia_platform::fs::canonicalize(&directory)?.join(path.strip_prefix(&directory)?),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl IntegrationCheckout {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Moves the checkout to `sha` (detached): tracked files are reset, untracked files that
    /// are not ignored are removed, and ignored files such as build directories stay.
    pub(crate) fn checkout(&self, sha: &str) -> Result<()> {
        ensure!(is_commit_id(sha), "invalid commit id {sha}");
        ensure!(
            fs::read(self.git_dir.join("objects/info/alternates"))? == self.alternates,
            "the integration checkout's object alternates changed"
        );
        self.git(&["checkout", "--quiet", "--detach", "--force", sha])?;
        // Twice -f also removes nested Git repositories; ignored files stay without -x.
        self.git(&["clean", "-f", "-f", "-d", "--quiet"])?;
        ensure!(
            self.git(&["rev-parse", "HEAD"])?.stdout.trim_ascii() == sha.as_bytes(),
            "the integration checkout did not reach {sha}"
        );
        Ok(())
    }

    /// Frees build output over `cap` bytes ([`build_cache::prune_integration`]) and returns
    /// the lines for the merge log. This value holds the checkout's lock, so no gate builds here.
    pub(crate) fn prune_build(&self, cap: u64) -> Vec<String> {
        let trash = self.path.with_file_name("build-trash");
        build_cache::prune_integration(&self.path, &trash, cap, |folder| {
            let folder = folder.to_str().context("build folder path is not UTF-8")?;
            let files = self.git(&["--literal-pathspecs", "ls-files", "-z", "--", folder])?;
            Ok(!files.stdout.is_empty())
        })
    }

    fn git(&self, args: &[&str]) -> Result<process::Output> {
        let mut cmd = git_command(&self.path);
        cmd.arg(format!("--git-dir={}", self.git_dir.display()))
            .arg(format!("--work-tree={}", self.path.display()))
            .args(args);
        let output = cmd.output().context("could not run git")?;
        ensure!(
            output.status.success(),
            "git {} failed in the integration checkout: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn integration_checkout_keeps_ignored_build_output_and_drops_other_files() -> Result<()> {
        let (_dir, project) = worktree_project()?;
        commit_file(&project, ".gitignore", "target/\n")?;
        let first = commit_file(&project, "src", "one")?;
        let room = Room::init(&project)?;
        let checkout = integration_checkout(&room)?;
        let path = checkout.path().to_owned();
        assert!(!path.starts_with(&project));
        checkout.checkout(&first)?;
        assert_eq!(fs::read_to_string(path.join("src"))?, "one");
        assert!(!path.join(".git").exists());

        fs::create_dir(path.join("target"))?;
        fs::write(path.join("target/cache"), "build output")?;
        fs::write(path.join("stray"), "test output")?;
        fs::write(path.join("src"), "edited by a test")?;
        worktree_git(&path, ["init", "-q", "nested"])?;
        let second = commit_file(&project, "added", "two")?;
        drop(checkout);

        let checkout = integration_checkout(&room)?;
        assert_eq!(checkout.path(), path);
        checkout.checkout(&second)?;
        assert_eq!(
            fs::read_to_string(path.join("target/cache"))?,
            "build output"
        );
        assert!(!path.join("stray").exists());
        assert!(!path.join("nested").exists());
        assert_eq!(fs::read_to_string(path.join("src"))?, "one");
        assert_eq!(fs::read_to_string(path.join("added"))?, "two");
        assert!(checkout.git(&["symbolic-ref", "-q", "HEAD"]).is_err());
        assert!(checkout.checkout("not-a-commit").is_err());

        // Back to an older commit: files it lacks go away, build output stays.
        checkout.checkout(&first)?;
        assert!(!path.join("added").exists());
        assert!(path.join("target/cache").is_file());
        assert_eq!(room_head(&project)?, second);
        Ok(())
    }
}
