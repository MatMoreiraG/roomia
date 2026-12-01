use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(PartialEq, Eq)]
struct Change {
    status: [u8; 2],
    metadata: Option<(u64, i64, i64, u32)>,
}

pub(crate) struct WorkspaceDiff {
    root: PathBuf,
    head: Option<String>,
    before: BTreeMap<OsString, Change>,
}

impl WorkspaceDiff {
    pub(crate) fn capture(workspace: &Path) -> Option<Self> {
        let root = output(git(workspace).args(["rev-parse", "--show-toplevel"]))?;
        let root = root.strip_suffix(b"\n")?;
        let root = PathBuf::from(OsStr::from_bytes(root));
        Some(Self {
            before: status(&root)?,
            head: head(&root),
            root,
        })
    }

    pub(crate) fn changes(self) -> Option<String> {
        let after = status(&self.root)?;
        let current_head = head(&self.root);
        let mut parts = Vec::new();
        if let Some(head) = self.head.as_deref()
            && self.head != current_head
        {
            parts.push(stat(git(&self.root).args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat",
                head,
                "HEAD",
                "--",
            ]))?);
        }
        let changed = self
            .before
            .keys()
            .chain(after.keys())
            .filter(|path| self.before.get(*path) != after.get(*path))
            .collect::<BTreeSet<_>>();
        let (tracked, other): (Vec<_>, Vec<_>) = changed.into_iter().partition(|path| {
            after
                .get(*path)
                .is_some_and(|change| change.status != *b"??")
                && current_head.is_some()
        });
        if !tracked.is_empty() {
            let mut cmd = git(&self.root);
            cmd.args([
                "--literal-pathspecs",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat",
                "HEAD",
                "--",
            ]);
            cmd.args(&tracked);
            let diff = stat(&mut cmd)?;
            if diff.is_empty() {
                parts.extend(
                    tracked
                        .into_iter()
                        .map(|path| path.to_string_lossy().into_owned()),
                );
            } else {
                parts.push(diff);
            }
        }
        parts.extend(
            other
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned()),
        );
        if parts.iter().all(String::is_empty) {
            return None;
        }
        Some(parts.join("\n"))
    }
}

fn head(root: &Path) -> Option<String> {
    let bytes = output(git(root).args(["rev-parse", "--verify", "HEAD"]))?;
    Some(String::from_utf8(bytes).ok()?.trim().into())
}

fn status(root: &Path) -> Option<BTreeMap<OsString, Change>> {
    let bytes = output(git(root).args([
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain=v1",
        "--no-renames",
        "--untracked-files=all",
        "-z",
    ]))?;
    Some(
        bytes
            .split(|byte| *byte == 0)
            .filter_map(|line| {
                let [x, y, b' ', path @ ..] = line else {
                    return None;
                };
                let path = OsStr::from_bytes(path);
                let metadata = fs::symlink_metadata(root.join(path)).ok().map(|metadata| {
                    (
                        metadata.len(),
                        metadata.ctime(),
                        metadata.ctime_nsec(),
                        metadata.mode(),
                    )
                });
                Some((
                    path.to_owned(),
                    Change {
                        status: [*x, *y],
                        metadata,
                    },
                ))
            })
            .collect(),
    )
}

fn stat(cmd: &mut Command) -> Option<String> {
    Some(String::from_utf8_lossy(&output(cmd)?).trim_end().to_owned())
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
