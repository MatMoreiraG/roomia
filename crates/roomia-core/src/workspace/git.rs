use super::*;

pub(super) fn shared_git(project: &Path) -> Result<(PathBuf, PathBuf)> {
    let shared_git_dir = roomia_platform::fs::canonicalize(PathBuf::from(git_text(
        project,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?))?;
    let shared_objects = roomia_platform::fs::canonicalize(shared_git_dir.join("objects"))?;
    Ok((shared_git_dir, shared_objects))
}

/// Roomia never runs `git init`: a room needs its workspace to be a git repository, because every
/// chair works in its own git worktree. Fails with the message for the user when `folder` (or the
/// nearest existing folder above it) is not inside a repository, before any room file is made.
pub fn require_git_repository(folder: &Path) -> Result<()> {
    let start = folder
        .ancestors()
        .find(|dir| dir.is_dir())
        .unwrap_or(folder);
    let start = if start.as_os_str().is_empty() {
        Path::new(".")
    } else {
        start
    };
    let output = git_command(start)
        .args(["rev-parse", "--git-dir"])
        .output()
        .context("git is not installed or not on PATH; roomia needs git to give each chair its own worktree")?;
    ensure!(
        output.status.success(),
        "{} is not a git repository. roomia gives each chair its own git worktree, so the \
         project folder must be a git repository. roomia does not run `git init` for you. \
         Run this in the folder, then try again:\n\n  git init && git add -A && git commit --allow-empty -m \"first commit\"",
        folder.display()
    );
    Ok(())
}

pub(super) fn ensure_checkout_root(project: &Path) -> Result<()> {
    ensure!(
        roomia_platform::fs::canonicalize(Path::new(&git_text(
            project,
            &["rev-parse", "--show-toplevel"]
        )?))?
            == project,
        "worktree mode requires the workspace to be the Git checkout root"
    );
    Ok(())
}

/// Checks, and with `create` makes, every folder from `root` down to `dir` one at a time,
/// refusing a symlink or anything that is not a folder, so a copy cannot leave `root`.
pub(super) fn plain_dirs(root: &Path, dir: &Path, create: bool) -> Result<()> {
    let relative = dir
        .strip_prefix(root)
        .context("the deliverable folder is outside the deliverables folder")?;
    let mut current = root.to_owned();
    let parts = std::iter::once(None).chain(relative.components().map(Some));
    for part in parts {
        match part {
            Some(std::path::Component::Normal(part)) => current.push(part),
            Some(_) => anyhow::bail!("the deliverable folder is not a plain path"),
            None => {}
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                metadata.is_dir(),
                "{} is a link or not a folder",
                current.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(());
                }
                if part.is_none() {
                    fs::create_dir_all(&current)?;
                } else {
                    fs::create_dir(&current)?;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn ensure_idle(git_dir: &Path) -> Result<()> {
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        ensure!(
            !git_dir.join(name).try_exists()?,
            "a Git operation is in progress in {}",
            git_dir.display()
        );
    }
    Ok(())
}

pub(super) fn status(path: &Path, ignored: bool) -> Result<Vec<u8>> {
    // `.gitmodules` can name a submodule's own `ignore`; only the command line wins over it.
    let mut args = vec![
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
    ];
    if ignored {
        args.push("--ignored=matching");
    }
    Ok(worktree_git(path, args)?.stdout)
}

pub(super) fn ensure_visible_index(path: &Path) -> Result<()> {
    let output = worktree_git(path, ["ls-files", "-v", "-z"])?;
    ensure!(
        !output.stdout.split(|byte| *byte == 0).any(|entry| {
            entry
                .first()
                .is_some_and(|tag| *tag == b'S' || tag.is_ascii_lowercase())
        }),
        "Git index hides paths marked skip-worktree or assume-unchanged in {}",
        path.display()
    );
    Ok(())
}

pub(crate) fn is_ancestor(path: &Path, older: &str, newer: &str) -> Result<bool> {
    let output = git_command(path)
        .args(["merge-base", "--is-ancestor", older, newer])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

pub(super) fn nul_paths(bytes: &[u8]) -> Vec<PathBuf> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| roomia_platform::fs::path_from_bytes(path).into_owned())
        .collect()
}

/// The Git repositories a call's role hooks guard (comms C12): the common Git dir of the folder
/// the call runs in and, for a job in its own checkout, of the room's workspace. Commits in any
/// other repository (a test's temporary `git init`, a dependency's checkout) are not the job's
/// and pass. Folders that are not in a Git repository add nothing.
pub(crate) fn git_scope(room: &Room) -> Vec<PathBuf> {
    let mut folders = vec![room.workspace()];
    if let Ok(original) = Room::open(room.path()) {
        folders.push(original.workspace());
    }
    let mut scope = Vec::new();
    for folder in folders {
        let Ok(dir) = git_text(
            &folder,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ) else {
            continue;
        };
        let dir = Path::new(&dir);
        let dir = roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !scope.contains(&dir) {
            scope.push(dir);
        }
    }
    scope
}

pub(super) fn git_text(path: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(worktree_git(path, args)?.stdout)?
        .trim_end_matches('\n')
        .into())
}

/// The patch a review shows, from `base` to `head`.
pub(super) fn patch_between(path: &Path, base: &str, head: &str) -> Result<Vec<u8>> {
    Ok(worktree_git(
        path,
        [
            "diff",
            "--binary",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            base,
            head,
            "--",
        ],
    )?
    .stdout)
}

/// A patch as text, with the bytes that are not UTF-8 escaped.
pub(super) fn patch_text(patch: Vec<u8>) -> String {
    // A UTF-8 patch, the usual case, keeps git's buffer instead of being copied.
    match String::from_utf8(patch) {
        Ok(patch) => patch,
        Err(error) => {
            let mut text = String::new();
            for chunk in error.into_bytes().utf8_chunks() {
                text.push_str(chunk.valid());
                for byte in chunk.invalid() {
                    text.extend(std::ascii::escape_default(*byte).map(char::from));
                }
            }
            text
        }
    }
}

pub(super) fn worktree_git(
    path: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<process::Output> {
    worktree_git_holding(path, args, None)
}

/// As [`worktree_git`]. With `lock`, a file this process has locked, Git gets it as its standard
/// input, which it does not read. On Unix the lock belongs to the open file both share, so it
/// stays held until Git exits, even when this process is killed first.
pub(crate) fn worktree_git_holding(
    path: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    lock: Option<&File>,
) -> Result<process::Output> {
    let mut args = args.into_iter();
    let operation = args.next().context("missing Git operation")?;
    let mut cmd = git_command(path);
    cmd.arg(operation.as_ref()).args(args);
    if let Some(lock) = lock {
        let lock = lock.try_clone().context("could not share the lock file")?;
        cmd.stdin(Stdio::from(lock));
    }
    if matches!(operation.as_ref().to_str(), Some("commit" | "commit-tree")) {
        cmd.env("GIT_AUTHOR_NAME", "Roomia")
            .env("GIT_AUTHOR_EMAIL", "roomia@localhost")
            .env("GIT_COMMITTER_NAME", "Roomia")
            .env("GIT_COMMITTER_EMAIL", "roomia@localhost");
    }
    let output = cmd.output().context("could not run git")?;
    ensure!(
        output.status.success(),
        "{}",
        git_failure_message(
            &operation.as_ref().to_string_lossy(),
            &output.status,
            &String::from_utf8_lossy(&output.stderr),
            &String::from_utf8_lossy(&output.stdout),
        )
    );
    Ok(output)
}

fn git_failure_message(
    operation: &str,
    status: &process::ExitStatus,
    stderr: &str,
    stdout: &str,
) -> String {
    match roomia_platform::process::exit_signal(status) {
        Some(signal) => format!(
            "git {operation} failed ({status}): {}\n{stderr}{stdout}",
            git_signal_explanation(signal)
        ),
        None => format!("git {operation} failed ({status}): {stderr}{stdout}"),
    }
}

/// Explains a signal that ended a git subprocess.
fn git_signal_explanation(signal: i32) -> String {
    match signal {
        9 => "git was killed by a signal (signal 9, SIGKILL). This is usually the operating \
              system, the sandbox or a memory limit ending it (out of memory), or something \
              stopping the process from outside. roomia did not send it. Check the kernel log \
              (for example `journalctl -k | grep -i -E \"killed process|oom\"`) and retry with \
              `roomia merge retry`."
            .into(),
        15 => "git was killed by a signal (signal 15, SIGTERM), sent from outside git.".into(),
        2 => "git was killed by a signal (signal 2, SIGINT, an interrupt).".into(),
        other => format!("git was killed by a signal (signal {other}), sent from outside git."),
    }
}

pub(crate) fn git_command(path: &Path) -> Command {
    #[cfg(test)]
    let mut cmd = crate::test_git(path);
    #[cfg(not(test))]
    let mut cmd = roomia_platform::programs::git();
    cmd.current_dir(path)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Hooks and the file-system monitor are off already (see `programs::git`).
        .args(["-c", "commit.gpgSign=false", "-c", "maintenance.auto=false"]);
    // Job branches and checkouts nest deep; without this Git for Windows stops at 260
    // characters.
    #[cfg(windows)]
    cmd.args(["-c", "core.longPaths=true"]);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        cmd.env_remove(key);
    }
    // Roomia names its own Git folders under `<state>/worktrees/<key>/` instead of letting
    // Git look for them. `git` is a job's common Git directory or the integration repository,
    // both bare, which `programs::git` finds only when named. In a job `checkout` the `.git`
    // file is the job's to write (the check's test commands too), so its admin folder is
    // named directly; verify_admin checks what that folder points to.
    let worktrees = state::base_path()
        .and_then(|base| Ok(roomia_platform::fs::canonicalize(base.join("worktrees"))?));
    if let Ok(worktrees) = worktrees
        && let Some(dir) = path
            .ancestors()
            .find(|dir| dir.parent().and_then(Path::parent) == Some(worktrees.as_path()))
        && let Some(key) = dir.parent()
    {
        if dir == path && dir.file_name() == Some(OsStr::new("git")) {
            cmd.env("GIT_DIR", path);
        } else if dir.file_name() == Some(OsStr::new("checkout")) {
            // The integration checkout uses its bare repository directly. A job checkout
            // without its admin folder fails instead of reading the `.git` file.
            let git = if key.extension() == Some(OsStr::new("integration")) {
                key.join("git")
            } else {
                key.join("git/worktrees/checkout")
            };
            cmd.env("GIT_DIR", git).env("GIT_WORK_TREE", dir);
        }
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn plain_dirs_refuses_a_linked_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("deliverables");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside)?;
        plain_dirs(&root, &root.join("a/b"), true)?;
        assert!(root.join("a/b").is_dir());
        std::os::unix::fs::symlink(&outside, root.join("link"))?;
        assert!(plain_dirs(&root, &root.join("link/x"), true).is_err());
        assert!(plain_dirs(&root, &root.join("link/x"), false).is_err());
        assert!(!outside.join("x").exists());
        assert!(plain_dirs(&root, &temp.path().join("elsewhere"), true).is_err());
        Ok(())
    }

    #[test]
    fn git_signal_explanations() {
        assert!(git_signal_explanation(9).contains("memory"));
        assert!(git_signal_explanation(15).contains("SIGTERM"));
        assert!(git_signal_explanation(2).contains("SIGINT"));
        assert!(git_signal_explanation(6).contains("signal 6"));
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn sigkill_import_message_explains_the_signal() -> Result<()> {
        let status = Command::new("sh").args(["-c", "kill -9 $$"]).status()?;
        let error = Err::<(), _>(anyhow::anyhow!(git_failure_message("-c", &status, "", "")))
            .context("could not import the job commit")
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.starts_with("could not import the job commit: git -c failed"));
        assert!(text.contains("signal 9"));
        assert!(text.contains("memory"));
        assert!(text.contains("merge retry"));
        let ok = Command::new("sh").args(["-c", "exit 3"]).status()?;
        assert!(!git_failure_message("-c", &ok, "bad", "").contains("signal"));
        Ok(())
    }
}
