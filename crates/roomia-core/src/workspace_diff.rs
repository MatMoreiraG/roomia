use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
    process::{Command, Stdio},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

pub(crate) type Paths = BTreeSet<Vec<u8>>;

pub(crate) struct Changes {
    pub paths: Paths,
    pub working: Paths,
    pub committed: Paths,
}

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
                let (ctime, ctime_nsec) = roomia_platform::fs::change_time(&metadata);
                (
                    metadata.len(),
                    ctime,
                    ctime_nsec,
                    roomia_platform::fs::file_mode(&metadata),
                    roomia_platform::fs::file_key(&metadata).map_or(0, |key| key.inode()),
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
                // Git would run inside each submodule with that repository's configuration,
                // which the agent can replace (a submodule's `.git`) or add (a Git link it
                // staged in a job checkout). Changes inside submodules are not listed.
                "--ignore-submodules=all",
                "-z",
                "--",
                ".",
            ]))
            .ok_or_else(|| io::Error::other("could not read workspace git status"))?;
            for line in status.split(|byte| *byte == 0) {
                if let [x, y, b' ', path @ ..] = line
                    && let Some(path) = path.strip_prefix(prefix)
                    && !ignored(
                        workspace,
                        &roomia_platform::fs::path_from_bytes(path),
                        state,
                    )
                {
                    files.push((
                        path.to_vec(),
                        Change::new(
                            [*x, *y],
                            &workspace.join(roomia_platform::fs::path_from_bytes(path)),
                        ),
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

    pub(crate) fn changes(&self, after: &Self, workspace: &Path) -> Option<Changes> {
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
        let mut working = before
            .keys()
            .chain(after_files.keys())
            .filter(|path| before.get(*path) != after_files.get(*path))
            .map(|path| (*path).clone())
            .collect::<Paths>();
        let mut committed = Paths::new();
        if self.head != after.head {
            let mut command = git(workspace);
            if let (Some(before), Some(after)) = (&self.head, &after.head) {
                command.args([
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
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
                committed.extend(
                    output
                        .split(|byte| *byte == 0)
                        .filter(|path| {
                            !path.is_empty()
                                && !room_state(
                                    workspace,
                                    &roomia_platform::fs::path_from_bytes(path),
                                )
                        })
                        .map(<[u8]>::to_vec),
                );
                // Git status is relative to the captured HEAD (including staged changes).
                // A clean path changed by this commit has no independent working-tree change.
                working.retain(|path| !committed.contains(path) || after_files.contains_key(path));
            } else if working.is_empty() {
                return None;
            }
        }
        Some(Changes {
            paths: working.union(&committed).cloned().collect(),
            working,
            committed,
        })
    }
}

pub(crate) fn display(paths: &Paths) -> String {
    paths
        .iter()
        .map(|path| String::from_utf8_lossy(path).replace(['\r', '\n'], " "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Paths a warning names before it summarises the rest.
const WARNING_PATHS: usize = 5;

/// A bounded, single-line list of `paths` for a warning: the count, the first few paths and where
/// to see the others, so a call that touched thousands of files cannot flood a job result.
pub(crate) fn summary(paths: &Paths, workspace: &Path) -> String {
    let shown = paths
        .iter()
        .take(WARNING_PATHS)
        .map(|path| String::from_utf8_lossy(path).replace(['\r', '\n'], " "))
        .collect::<Vec<_>>()
        .join(", ");
    let more = paths.len().saturating_sub(WARNING_PATHS);
    if more == 0 {
        return shown;
    }
    format!(
        "{} paths: {shown} and {more} more (see `git -C {} status`)",
        paths.len(),
        crate::trust::shell_quote(&workspace.to_string_lossy())
    )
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
                roomia_platform::fs::git_path_bytes(relative).into_owned(),
                Change::new(*b"??", &path),
            ));
        }
    }
    Ok(())
}

/// Entries visited by one `scan`, so a huge tree stays cheap to poll.
const SCAN_LIMIT: usize = 20_000;

/// Calls `visit` with every file under `dir` and its modification time. Skips `.git`,
/// `node_modules`, room bookkeeping and symlinks, and gives up after `SCAN_LIMIT` entries. Cargo
/// `target` directories (next to a `Cargo.toml`) share a separate budget of `SCAN_LIMIT` entries.
/// `visit` gets each `target` path once, with the newest non-future mtime among the first two levels.
pub(crate) fn scan(workspace: &Path, dir: &Path, mut visit: impl FnMut(&Path, SystemTime)) {
    // A trailing slash makes symlink_metadata follow a directory symlink.
    let mut pending = vec![dir.components().as_path().to_owned()];
    let mut seen = 0;
    let mut target_budget = SCAN_LIMIT;
    let now = SystemTime::now();
    while let Some(dir) = pending.pop() {
        if !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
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
                || entry.file_name() == "node_modules"
                || path
                    .strip_prefix(workspace)
                    .is_ok_and(|relative| room_state(workspace, relative))
            {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                if entry.file_name() == "target" && dir.join("Cargo.toml").is_file() {
                    if let Some(newest) = target_mtime(&path, &mut target_budget, now) {
                        visit(&path, newest);
                    }
                    continue;
                }
                pending.push(path);
            } else if let Ok(modified) = metadata.modified() {
                visit(&path, modified);
            }
        }
    }
}

/// Newest mtime among the entries of a cargo `target` directory and their direct children.
fn target_mtime(target: &Path, budget: &mut usize, now: SystemTime) -> Option<SystemTime> {
    let mut newest = None;
    let mut top = vec![target.to_owned()];
    for depth in 0..2 {
        let mut next = Vec::new();
        for dir in top {
            if *budget == 0 {
                return newest;
            }
            if !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
                continue;
            }
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if *budget == 0 {
                    return newest;
                }
                *budget -= 1;
                let path = entry.path();
                let Ok(metadata) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if metadata.is_symlink() {
                    continue;
                }
                newest = newest.max(metadata.modified().ok().filter(|modified| *modified <= now));
                if depth == 0 && metadata.is_dir() {
                    next.push(path);
                }
            }
        }
        top = next;
    }
    newest
}

fn ignored(workspace: &Path, relative: &Path, state: Option<&Path>) -> bool {
    state.is_some_and(|state| relative.starts_with(state)) || room_state(workspace, relative)
}

fn room_state(workspace: &Path, relative: &Path) -> bool {
    relative
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty())
        .any(|path| {
            let name = roomia_platform::fs::os_str_to_bytes(path.file_name().unwrap_or_default());
            if matches!(&*name, b"vault" | b"vault-index.json")
                && let Some(room) = path.parent().map(|dir| workspace.join(dir))
                && room.join("sessions.json").is_file()
                && room.join("vault/.git").exists()
            {
                return true;
            }
            let internal = matches!(
                &*name,
                b"jobs"
                    | b"mail"
                    | b"costs.log"
                    | b"mcp.log"
                    | b"mcp.log.old"
                    | b"sessions.json"
                    | b"minutes.md"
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
    #[cfg(test)]
    let mut cmd = crate::test_git(workspace);
    #[cfg(not(test))]
    let mut cmd = roomia_platform::programs::git();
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
        let changes = before.changes(&after, &root).unwrap();
        assert_eq!(changes.paths, Paths::from([b"tracked.txt".to_vec()]));
        assert_eq!(changes.committed, changes.paths);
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
                .paths
                .contains(b"new.txt".as_slice())
        );
        Ok(())
    }

    #[test]
    fn scan_skips_node_modules_and_summarizes_cargo_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("Cargo.toml"), "")?;
        fs::create_dir_all(root.join("node_modules/pkg"))?;
        fs::write(root.join("node_modules/pkg/a.js"), "x")?;
        fs::create_dir_all(root.join("target/debug/deps"))?;
        fs::write(root.join("target/debug/deps/lib.rlib"), "x")?;
        fs::create_dir_all(root.join("sub/target"))?;
        fs::write(root.join("sub/target/plain.txt"), "x")?;
        let mut seen = Vec::new();
        scan(root, root, |path, _| {
            seen.push(
                path.strip_prefix(root)
                    .unwrap()
                    .display()
                    .to_string()
                    .replace('\\', "/"),
            );
        });
        seen.sort();
        assert_eq!(seen, ["Cargo.toml", "sub/target/plain.txt", "target"]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_symlink_entries_and_roots() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let root = dir.path().join("root");
        fs::create_dir(&root)?;
        let source = root.join("source");
        fs::write(&source, "")?;
        symlink(&root, root.join("loop"))?;
        symlink(&source, root.join("file-link"))?;
        symlink(root.join("missing"), root.join("dangling"))?;
        let mut seen = Vec::new();
        scan(&root, &root, |path, _| seen.push(path.to_owned()));
        assert_eq!(seen, [source]);
        seen.clear();
        for name in ["loop", "loop/"] {
            let link = root.join(name);
            scan(&link, &link, |path, _| seen.push(path.to_owned()));
            assert!(seen.is_empty(), "{name}: {seen:?}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cargo_manifest_still_marks_the_target_directory() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let root = dir.path().join("workspace");
        let target = root.join("target");
        fs::create_dir_all(&target)?;
        fs::write(target.join("artifact"), "")?;
        let manifest = dir.path().join("Cargo.toml");
        fs::write(&manifest, "")?;
        symlink(manifest, root.join("Cargo.toml"))?;
        let mut seen = Vec::new();
        scan(&root, &root, |path, _| seen.push(path.to_owned()));
        assert_eq!(seen, [target]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cargo_target_summary_ignores_symlinks() -> Result<()> {
        use std::{os::unix::fs::symlink, time::Duration};

        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("Cargo.toml"), "")?;
        let target = root.join("target");
        fs::create_dir(&target)?;
        let artifact = fs::File::create(target.join("artifact"))?;
        artifact.set_modified(SystemTime::now() - Duration::from_secs(60))?;
        symlink(root, target.join("loop"))?;
        let mut summary = None;
        scan(root, root, |path, modified| {
            if path == target {
                summary = Some(modified);
            }
        });
        assert_eq!(summary, Some(artifact.metadata()?.modified()?));
        Ok(())
    }

    #[test]
    fn cargo_target_cannot_exhaust_the_workspace_scan_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("Cargo.toml"), "")?;
        fs::create_dir_all(root.join("target/debug"))?;
        for n in 0..SCAN_LIMIT {
            fs::File::create(root.join("target/debug").join(n.to_string()))?;
        }
        fs::create_dir(root.join("src"))?;
        let source = root.join("src/lib.rs");
        fs::write(&source, "")?;
        let mut seen = Vec::new();
        scan(root, root, |path, _| seen.push(path.to_owned()));
        assert!(seen.contains(&root.join("target")));
        assert!(seen.contains(&source));
        Ok(())
    }

    #[test]
    #[ignore = "benchmark: ROOMIA_SCAN_DIR=<dir> cargo test -p roomia-core bench_scan -- --ignored --nocapture"]
    fn bench_scan() {
        let dir = std::path::PathBuf::from(std::env::var("ROOMIA_SCAN_DIR").unwrap_or(".".into()));
        for _ in 0..3 {
            let start = std::time::Instant::now();
            let mut entries = 0;
            scan(&dir, &dir, |_, _| entries += 1);
            eprintln!("visited {entries} files in {:?}", start.elapsed());
        }
    }
}
