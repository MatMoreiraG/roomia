use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    process::{Command, Stdio},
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
        let mut files = Vec::new();
        let head = if output(git(workspace).args(["rev-parse", "--is-inside-work-tree"]))
            .is_some_and(|bytes| bytes == b"true\n")
        {
            let prefix = output(git(workspace).args(["rev-parse", "--show-prefix"]))
                .ok_or_else(|| io::Error::other("could not read workspace git prefix"))?;
            let prefix = prefix.strip_suffix(b"\n").unwrap_or(&prefix);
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
            output(git(workspace).args(["rev-parse", "--verify", "HEAD"]))
                .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned())
        } else {
            walk(workspace, workspace, state, &mut files)?;
            None
        };
        Ok(Self { head, files })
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
                    self.head.as_ref().or(after.head.as_ref())?,
                ]);
            }
            changed.extend(
                output(&mut command)?
                    .split(|byte| *byte == 0)
                    .filter(|path| {
                        !path.is_empty()
                            && !room_state(workspace, Path::new(OsStr::from_bytes(path)))
                    })
                    .map(<[u8]>::to_vec),
            );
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

fn git(workspace: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0");
    cmd
}
