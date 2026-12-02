use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    process::{Command, Stdio},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

pub(crate) type Paths = BTreeSet<Vec<u8>>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Change {
    status: [u8; 2],
    metadata: Option<(u64, i64, i64, u32, u64)>,
}

impl Change {
    fn new(status: [u8; 2], path: &Path) -> Self {
        Self {
            status,
            metadata: fs::symlink_metadata(path).ok().map(|metadata| {
                (
                    metadata.len(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                    metadata.mode(),
                    metadata.ino(),
                )
            }),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct WorkspaceDiff {
    head: Option<String>,
    files: Vec<(Vec<u8>, Change)>,
}

impl WorkspaceDiff {
    pub(crate) fn capture(workspace: &Path, state: Option<&Path>) -> io::Result<Self> {
        if output(git(workspace).args(["rev-parse", "--is-inside-work-tree"]))
            .is_some_and(|bytes| bytes == b"true\n")
        {
            let prefix = output(git(workspace).args(["rev-parse", "--show-prefix"]))
                .ok_or_else(|| io::Error::other("could not read workspace git prefix"))?;
            let prefix = prefix.strip_suffix(b"\n").unwrap_or(&prefix);
            return Self::capture_git(workspace, state, prefix, || git_head(workspace));
        }
        let mut files = Vec::new();
        walk(workspace, workspace, state, &mut files)?;
        Ok(Self { head: None, files })
    }

    fn capture_git(
        workspace: &Path,
        state: Option<&Path>,
        prefix: &[u8],
        mut read_head: impl FnMut() -> Option<String>,
    ) -> io::Result<Self> {
        let mut head = read_head();
        for _ in 0..3 {
            let mut files = Vec::new();
            let status = output(git(workspace).args([
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=all",
                "-z",
                "--",
                ".",
            ]))
            .ok_or_else(|| io::Error::other("could not read workspace git status"))?;
            for line in status.split(|byte| *byte == 0) {
                if let [x, y, b' ', path @ ..] = line
                    && let Some(path) = path.strip_prefix(prefix)
                    && !ignored(workspace, Path::new(OsStr::from_bytes(path)), state)
                {
                    files.push((
                        path.to_vec(),
                        Change::new([*x, *y], &workspace.join(OsStr::from_bytes(path))),
                    ));
                }
            }
            let after = read_head();
            if head == after {
                return Ok(Self { head, files });
            }
            head = after;
        }
        Err(io::Error::other(
            "workspace HEAD kept changing during capture",
        ))
    }

    pub(crate) fn changes(&self, after: &Self, workspace: &Path) -> Option<Paths> {
        let before = self
            .files
            .iter()
            .map(|(path, change)| (path, change))
            .collect::<BTreeMap<_, _>>();
        let after_files = after
            .files
            .iter()
            .map(|(path, change)| (path, change))
            .collect::<BTreeMap<_, _>>();
        let mut changed = before
            .keys()
            .chain(after_files.keys())
            .filter(|path| before.get(*path) != after_files.get(*path))
            .map(|path| (*path).clone())
            .collect::<Paths>();
        if self.head != after.head {
            let mut command = git(workspace);
            if let (Some(before), Some(after)) = (&self.head, &after.head) {
                command.args([
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--name-only",
                    "--relative",
                    "-z",
                    before,
                    after,
                    "--",
                    ".",
                ]);
            } else {
                command.args([
                    "ls-tree",
                    "-r",
                    "--name-only",
                    "-z",
                    self.head.as_ref().or(after.head.as_ref()).unwrap(),
                    "--",
                    ".",
                ]);
            }
            // Keep paths seen in the filesystem if the repository or an object disappeared.
            if let Some(output) = output(&mut command) {
                changed.extend(
                    output
                        .split(|byte| *byte == 0)
                        .filter(|path| {
                            !path.is_empty()
                                && !room_state(workspace, Path::new(OsStr::from_bytes(path)))
                        })
                        .map(<[u8]>::to_vec),
                );
            } else if changed.is_empty() {
                return None;
            }
        }
        Some(changed)
    }
}

pub(crate) fn display(paths: &Paths) -> String {
    paths
        .iter()
        .map(|path| String::from_utf8_lossy(path).replace(['\r', '\n'], " "))
        .collect::<Vec<_>>()
        .join("\n")
}

fn walk(
    workspace: &Path,
    dir: &Path,
    state: Option<&Path>,
    files: &mut Vec<(Vec<u8>, Change)>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(workspace).expect("workspace entry");
        if entry.file_name() == ".git" || ignored(workspace, relative, state) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            walk(workspace, &path, state, files)?;
        } else {
            files.push((
                relative.as_os_str().as_bytes().to_vec(),
                Change::new(*b"??", &path),
            ));
        }
    }
    Ok(())
}

/// Entries visited by one `scan`, so a huge tree stays cheap to poll.
const SCAN_LIMIT: usize = 50_000;

/// Calls `visit` with every file under `dir` and its modification time. Skips `.git`, room
/// bookkeeping and symlinks, and gives up after `SCAN_LIMIT` entries.
pub(crate) fn scan(workspace: &Path, dir: &Path, mut visit: impl FnMut(&Path, SystemTime)) {
    let mut pending = vec![dir.to_owned()];
    let mut seen = 0;
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > SCAN_LIMIT {
                return;
            }
            let path = entry.path();
            if entry.file_name() == ".git"
                || path
                    .strip_prefix(workspace)
                    .is_ok_and(|relative| room_state(workspace, relative))
            {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(path);
            } else if let Ok(modified) = metadata.modified() {
                visit(&path, modified);
            }
        }
    }
}

fn ignored(workspace: &Path, relative: &Path, state: Option<&Path>) -> bool {
    state.is_some_and(|state| relative.starts_with(state)) || room_state(workspace, relative)
}

fn room_state(workspace: &Path, relative: &Path) -> bool {
    relative
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty())
        .any(|path| {
            let name = path.file_name().unwrap_or_default().as_bytes();
            let internal = matches!(
                name,
                b"jobs" | b"costs.log" | b"sessions.json" | b"minutes.md"
            ) || name.starts_with(b".roomia-") && name.ends_with(b".tmp")
                || [
                    b".codex".as_slice(),
                    b".claude",
                    b".agy",
                    b".opencode",
                    b".local",
                ]
                .iter()
                .any(|agent| {
                    name.strip_prefix(*agent)
                        .is_some_and(|suffix| matches!(suffix, b".lock" | b".interrupted"))
                });
            internal
                && path
                    .parent()
                    .is_some_and(|dir| workspace.join(dir).join("sessions.json").is_file())
        })
}

fn output(cmd: &mut Command) -> Option<Vec<u8>> {
    let output = cmd.output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn git_head(workspace: &Path) -> Option<String> {
    output(git(workspace).args(["rev-parse", "--verify", "HEAD"]))
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned())
}

fn git(workspace: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0");
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};

    fn run(path: &Path, args: &[&str]) -> Result<()> {
        let output = git(path).args(args).output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn repository(path: &Path) -> Result<()> {
        fs::create_dir(path)?;
        run(path, &["init", "-q"])?;
        fs::write(path.join("tracked.txt"), "first")?;
        run(path, &["add", "tracked.txt"])?;
        commit(path)
    }

    fn commit(path: &Path) -> Result<()> {
        run(
            path,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qam",
                "snapshot",
            ],
        )
    }

    #[test]
    fn retries_if_head_moves_during_status_capture() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        repository(&root)?;
        let before = WorkspaceDiff::capture(&root, None)?;
        fs::write(root.join("tracked.txt"), "second")?;
        let mut reads = 0;
        let after = WorkspaceDiff::capture_git(&root, None, b"", || {
            reads += 1;
            if reads == 2 {
                commit(&root).unwrap();
            }
            git_head(&root)
        })?;
        assert_ne!(after.head, before.head);
        assert!(after.files.is_empty());
        assert_eq!(
            before.changes(&after, &root),
            Some(Paths::from([b"tracked.txt".to_vec()]))
        );
        Ok(())
    }

    #[test]
    fn preserves_filesystem_changes_if_git_disappears() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        repository(&root)?;
        let before = WorkspaceDiff::capture(&root, None)?;
        fs::rename(root.join(".git"), dir.path().join("removed-git"))?;
        fs::write(root.join("new.txt"), "new")?;
        let after = WorkspaceDiff::capture(&root, None)?;
        assert!(
            before
                .changes(&after, &root)
                .unwrap()
                .contains(b"new.txt".as_slice())
        );
        Ok(())
    }
}
