//! Guard that every local Git write from the Project view goes through.
//!
//! A [`WriteRequest`] records what the person reviewed: the repository, `HEAD`, the index, and
//! the selected paths. [`WriteGuard::acquire`] takes the exclusive workspace lock, the same one
//! landings and shared-checkout jobs take, and refuses the request when any of these changed.
//!
//! Capture the request *before* reading the diff that is shown for review. A change made between
//! the two then refuses the write instead of going unseen.
//!
//! The lock binds roomia only. Another program can still write between the last check and the Git
//! command, so call [`WriteGuard::revalidate`] directly before each write.

use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use roomia_platform::fs::FileKey;
use sha2::{Digest, Sha256};

use super::{
    MAX_METADATA_BYTES, git_cmd, head_oid, path_from_bytes, repo_root, run_git_bounded,
    run_git_raw, trim_line_end, validate_relative_path,
};
use crate::{
    room::Room,
    state,
    workspace::{Access, Workspace},
};

/// Upper bound on the index listing, which has one record of about 100 bytes per tracked file.
const MAX_INDEX_BYTES: usize = 256 * 1024 * 1024;

/// Files and folders in the Git directory that mark an unfinished operation.
const OPERATION_MARKERS: [&str; 6] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
];

/// The repository state a local write was reviewed against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteRequest {
    repository: Repository,
    head: Head,
    /// Unfinished operations, with the digest of each marker file.
    operations: BTreeMap<&'static str, String>,
    /// Digest of all index entries and their flags, without the cached file times.
    index: String,
    /// The selected paths, each with the state of every file it covers.
    paths: BTreeMap<PathBuf, BTreeMap<PathBuf, PathState>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Repository {
    root: PathBuf,
    root_key: FileKey,
    git_dir: PathBuf,
    git_dir_key: FileKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Head {
    /// Full ref name, or `None` when detached.
    reference: Option<Vec<u8>>,
    oid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PathState {
    Missing,
    File {
        digest: String,
        executable: bool,
    },
    Link(PathBuf),
    /// A submodule or nested repository, which Git records by its `HEAD` only.
    Repository(Option<String>),
    /// A folder; its files have entries of their own.
    Folder,
    Other,
}

/// A part of the repository that no longer matches the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StalePart {
    /// The room's workspace or its Git directory is another one.
    Repository,
    /// `HEAD` is on another branch or commit.
    Head,
    /// A merge, rebase, cherry-pick, or revert started, moved on, or ended.
    Operation,
    Index,
    /// This selected path changed in the working tree.
    Path(PathBuf),
}

impl fmt::Display for StalePart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repository => f.write_str("the repository"),
            Self::Head => f.write_str("HEAD"),
            Self::Operation => f.write_str("the Git operation in progress"),
            Self::Index => f.write_str("the index"),
            Self::Path(path) => write!(f, "{}", path.display()),
        }
    }
}

/// Why a local write was refused.
#[derive(Debug)]
pub enum WriteRefused {
    /// These parts changed since the review; never empty.
    Stale(Vec<StalePart>),
    /// The lock or the current state could not be read.
    Failed(anyhow::Error),
}

impl fmt::Display for WriteRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale(parts) => {
                let parts: Vec<_> = parts.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "changed since the review: {}; review the changes again",
                    parts.join(", ")
                )
            }
            Self::Failed(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for WriteRefused {}

impl From<anyhow::Error> for WriteRefused {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

impl WriteRequest {
    /// Records the current state of the room's repository and of `paths`, which are relative to
    /// the repository root. A folder covers its tracked files and its untracked files that are not
    /// ignored. `paths` may be empty for a write that touches no selected file.
    ///
    /// Fails unless the room's workspace is the repository root: the lock of a subfolder would not
    /// keep out writers in the rest of the repository.
    pub fn capture(room: &Room, paths: &[PathBuf]) -> Result<Self> {
        let paths = paths
            .iter()
            .map(|path| selected_path(path))
            .collect::<Result<Vec<_>>>()?;
        Self::capture_paths(room, paths)
    }

    fn capture_paths(room: &Room, paths: Vec<PathBuf>) -> Result<Self> {
        let repository = Repository::read(room)?;
        let root = &repository.root;
        Ok(Self {
            head: Head::read(root)?,
            operations: operations(&repository.git_dir)?,
            index: index_digest(root)?,
            paths: paths
                .into_iter()
                .map(|path| {
                    let states = selection(root, &path)
                        .with_context(|| format!("could not read {}", path.display()))?;
                    Ok((path, states))
                })
                .collect::<Result<_>>()?,
            repository,
        })
    }

    /// The parts that differ from the current state of the room's repository.
    fn stale_parts(&self, room: &Room) -> Result<Vec<StalePart>> {
        // Another repository makes the other comparisons meaningless.
        if Repository::read(room)? != self.repository {
            return Ok(vec![StalePart::Repository]);
        }
        let now = Self::capture_paths(room, self.paths.keys().cloned().collect())?;
        if now.repository != self.repository {
            return Ok(vec![StalePart::Repository]);
        }
        let mut stale = Vec::new();
        if now.head != self.head {
            stale.push(StalePart::Head);
        }
        if now.operations != self.operations {
            stale.push(StalePart::Operation);
        }
        if now.index != self.index {
            stale.push(StalePart::Index);
        }
        stale.extend(
            self.paths
                .iter()
                .filter(|(path, states)| now.paths.get(*path) != Some(*states))
                .map(|(path, _)| StalePart::Path(path.clone())),
        );
        Ok(stale)
    }
}

/// Exclusive use of the room's workspace for one reviewed write, until dropped.
#[must_use = "the workspace is unlocked when the guard is dropped"]
pub struct WriteGuard<'a> {
    room: &'a Room,
    request: &'a WriteRequest,
    _workspace: Workspace,
}

impl fmt::Debug for WriteGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteGuard")
            .field("request", self.request)
            .finish_non_exhaustive()
    }
}

impl<'a> WriteGuard<'a> {
    /// Waits for the exclusive workspace lock, then checks `request` against the current state.
    ///
    /// Blocks while a landing or a shared-checkout job holds the lock, so call it off the UI
    /// thread. A refusal releases the lock.
    pub fn acquire(room: &'a Room, request: &'a WriteRequest) -> Result<Self, WriteRefused> {
        let workspace = Workspace::lock(room, Access::Exclusive)
            .context("could not lock the workspace for a Git write")?;
        let guard = Self {
            room,
            request,
            _workspace: workspace,
        };
        guard.revalidate()?;
        Ok(guard)
    }

    /// Checks the request again and returns the repository root to write in.
    ///
    /// Call it directly before the write. After the guarded write itself has changed `HEAD`, the
    /// index, or a selected path, it refuses: a second write needs a new review.
    pub fn revalidate(&self) -> Result<&Path, WriteRefused> {
        let stale = self.request.stale_parts(self.room)?;
        if stale.is_empty() {
            Ok(&self.request.repository.root)
        } else {
            Err(WriteRefused::Stale(stale))
        }
    }
}

impl Repository {
    fn read(room: &Room) -> Result<Self> {
        let workspace = roomia_platform::fs::canonicalize(room.workspace())
            .context("could not resolve workspace")?;
        let root = roomia_platform::fs::canonicalize(repo_root(&workspace)?)?;
        ensure!(
            root == workspace,
            "Git writes need the room's workspace to be the repository root {}",
            root.display()
        );
        let mut cmd = git_cmd(&root);
        cmd.args(["rev-parse", "--absolute-git-dir"]);
        let out = run_git_bounded(cmd, MAX_METADATA_BYTES, false, false)?;
        let git_dir =
            roomia_platform::fs::canonicalize(path_from_bytes(trim_line_end(&out.stdout)))?;
        Ok(Self {
            root_key: roomia_platform::fs::path_key(&root, false)?,
            git_dir_key: roomia_platform::fs::path_key(&git_dir, false)?,
            root,
            git_dir,
        })
    }
}

impl Head {
    fn read(root: &Path) -> Result<Self> {
        let mut cmd = git_cmd(root);
        cmd.args(["symbolic-ref", "-q", "HEAD"]);
        let (status, stdout, stderr, _) = run_git_raw(cmd, MAX_METADATA_BYTES, false)?;
        // `-q` makes a detached HEAD exit 1 without a message.
        ensure!(
            status.success() || status.code() == Some(1),
            "could not read HEAD: {}",
            String::from_utf8_lossy(&stderr).trim()
        );
        Ok(Self {
            reference: status.success().then(|| trim_line_end(&stdout).to_vec()),
            oid: head_oid(root)?,
        })
    }
}

fn operations(git_dir: &Path) -> Result<BTreeMap<&'static str, String>> {
    let mut found = BTreeMap::new();
    for name in OPERATION_MARKERS {
        let path = git_dir.join(name);
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                found.insert(name, state::digest(&fs::read(&path)?));
            }
            Ok(_) => {
                found.insert(name, String::new());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(found)
}

/// Digests the entries, not the index file: `git status` rewrites that file to refresh file times.
fn index_digest(root: &Path) -> Result<String> {
    let mut cmd = git_cmd(root);
    cmd.args(["ls-files", "--stage", "-v", "-z"]);
    let out = run_git_bounded(cmd, MAX_INDEX_BYTES, false, false)?;
    Ok(state::digest(&out.stdout))
}

fn selected_path(path: &Path) -> Result<PathBuf> {
    validate_relative_path(path)?;
    let path: PathBuf = path
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .collect();
    ensure!(
        !path.as_os_str().is_empty(),
        "select files or folders, not the whole repository"
    );
    Ok(path)
}

fn selection(root: &Path, path: &Path) -> Result<BTreeMap<PathBuf, PathState>> {
    let state = path_state(root, path)?;
    let mut states = BTreeMap::new();
    if state == PathState::Folder {
        let mut cmd = git_cmd(root);
        cmd.args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ])
        .arg(path.as_os_str());
        let out = run_git_bounded(cmd, MAX_INDEX_BYTES, false, false)?;
        for file in out
            .stdout
            .split(|&b| b == 0)
            .filter(|file| !file.is_empty())
        {
            let file = path_from_bytes(file);
            let state = path_state(root, &file)?;
            states.insert(file, state);
        }
    }
    states.insert(path.to_owned(), state);
    Ok(states)
}

/// Reads one path as Git sees it: links are not followed, and nothing exists behind a link.
fn path_state(root: &Path, path: &Path) -> Result<PathState> {
    let mut full = root.to_owned();
    let mut meta = None;
    for part in path.components() {
        if meta
            .as_ref()
            .is_some_and(|meta: &fs::Metadata| !meta.is_dir())
        {
            return Ok(PathState::Missing);
        }
        full.push(part);
        meta = match fs::symlink_metadata(&full) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(PathState::Missing);
            }
            Err(error) => return Err(error.into()),
        };
    }
    let meta = meta.context("empty path")?;
    Ok(if meta.is_symlink() {
        PathState::Link(fs::read_link(&full)?)
    } else if meta.is_file() {
        let mut hasher = Sha256::new();
        io::copy(&mut File::open(&full)?, &mut hasher)?;
        PathState::File {
            digest: format!("{:x}", hasher.finalize()),
            executable: roomia_platform::fs::is_executable(&full, &meta),
        }
    } else if !meta.is_dir() {
        PathState::Other
    } else if fs::symlink_metadata(full.join(".git")).is_ok() {
        PathState::Repository(head_oid(&full)?)
    } else {
        PathState::Folder
    })
}

#[cfg(test)]
mod tests {
    use std::fs::TryLockError;

    use roomia_platform::fs::FileLock as _;

    use super::*;
    use crate::state::test_state::StateHome;

    struct Fixture {
        temp: tempfile::TempDir,
        project: PathBuf,
        room: Room,
        _state: StateHome,
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = crate::test_git(dir)
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.test"])
            .args(args)
            .output()
            .expect("run test git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path) -> Result<()> {
        fs::create_dir_all(dir.join("dir"))?;
        git(dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join("a.txt"), "a\n")?;
        fs::write(dir.join("b.txt"), "b\n")?;
        fs::write(dir.join("dir/c.txt"), "c\n")?;
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        Ok(())
    }

    fn fixture() -> Result<Fixture> {
        let temp = tempfile::tempdir()?;
        let base = roomia_platform::fs::canonicalize(temp.path())?;
        let state = StateHome::set(base.join("state"));
        let project = base.join("project");
        init_repo(&project)?;
        let room = Room::init_with_workspace(base.join("room"), Some(&project))?;
        Ok(Fixture {
            temp,
            project,
            room,
            _state: state,
        })
    }

    impl Fixture {
        fn capture(&self, paths: &[&str]) -> Result<WriteRequest> {
            let paths: Vec<_> = paths.iter().map(PathBuf::from).collect();
            WriteRequest::capture(&self.room, &paths)
        }

        fn stale(&self, request: &WriteRequest) -> Vec<StalePart> {
            match WriteGuard::acquire(&self.room, request) {
                Ok(_) => Vec::new(),
                Err(WriteRefused::Stale(parts)) => parts,
                Err(WriteRefused::Failed(error)) => panic!("{error:#}"),
            }
        }
    }

    fn path(name: &str) -> StalePart {
        StalePart::Path(name.into())
    }

    #[test]
    fn unchanged_request_holds_the_exclusive_lock_until_dropped() -> Result<()> {
        let fixture = fixture()?;
        fs::write(fixture.project.join("a.txt"), "edited\n")?;
        let request = fixture.capture(&["a.txt", "./dir"])?;
        // Neither an unselected file nor refreshed file times make the request stale.
        fs::write(fixture.project.join("b.txt"), "unselected\n")?;
        fs::write(fixture.project.join("dir/c.txt"), "c\n")?;
        git(
            &fixture.project,
            &["update-index", "-q", "--really-refresh", "dir/c.txt"],
        );

        let guard = WriteGuard::acquire(&fixture.room, &request)?;
        assert_eq!(guard.revalidate()?, fixture.project);

        let key = crate::workspace::storage_key(&fixture.room, &fixture.project)?;
        let lock = state::directory("workspaces")?
            .join(key)
            .with_extension("lock");
        let contender = File::options().read(true).write(true).open(lock)?;
        assert!(matches!(
            contender.try_lock_file_shared(),
            Err(TryLockError::WouldBlock)
        ));
        drop(guard);
        contender.try_lock_file()?;
        Ok(())
    }

    #[test]
    fn changed_head_index_and_operation_are_stale() -> Result<()> {
        let fixture = fixture()?;
        let project = &fixture.project;

        let request = fixture.capture(&[])?;
        git(project, &["commit", "-q", "--allow-empty", "-m", "next"]);
        assert_eq!(fixture.stale(&request), [StalePart::Head]);

        // Another branch and a detached HEAD at the same commit are different targets.
        let request = fixture.capture(&[])?;
        git(project, &["checkout", "-q", "-b", "other"]);
        assert_eq!(fixture.stale(&request), [StalePart::Head]);
        let request = fixture.capture(&[])?;
        git(project, &["checkout", "-q", "--detach"]);
        assert_eq!(fixture.stale(&request), [StalePart::Head]);

        let request = fixture.capture(&["a.txt"])?;
        fs::write(project.join("b.txt"), "staged\n")?;
        git(project, &["add", "b.txt"]);
        assert_eq!(fixture.stale(&request), [StalePart::Index]);

        let request = fixture.capture(&[])?;
        git(project, &["update-index", "--assume-unchanged", "a.txt"]);
        assert_eq!(fixture.stale(&request), [StalePart::Index]);

        let request = fixture.capture(&[])?;
        fs::write(project.join(".git/MERGE_HEAD"), "0\n")?;
        assert_eq!(fixture.stale(&request), [StalePart::Operation]);
        Ok(())
    }

    #[test]
    fn unborn_head_is_guarded() -> Result<()> {
        let fixture = fixture()?;
        git(&fixture.project, &["checkout", "-q", "--orphan", "fresh"]);
        let request = fixture.capture(&["a.txt"])?;
        assert_eq!(request.head.oid, None);
        assert_eq!(fixture.stale(&request), []);
        git(&fixture.project, &["commit", "-q", "-m", "first"]);
        assert_eq!(fixture.stale(&request), [StalePart::Head]);
        Ok(())
    }

    #[test]
    fn changed_selected_paths_are_stale() -> Result<()> {
        let fixture = fixture()?;
        let project = &fixture.project;
        fs::write(project.join("new.txt"), "new\n")?;
        let request = fixture.capture(&["a.txt", "b.txt", "dir", "new.txt", "absent.txt"])?;
        assert_eq!(fixture.stale(&request), []);

        // The same length, so only the content tells.
        fs::write(project.join("a.txt"), "z\n")?;
        fs::write(project.join("new.txt"), "neu\n")?;
        assert_eq!(fixture.stale(&request), [path("a.txt"), path("new.txt")]);
        fs::write(project.join("a.txt"), "a\n")?;
        fs::write(project.join("new.txt"), "new\n")?;
        assert_eq!(fixture.stale(&request), []);

        fs::remove_file(project.join("b.txt"))?;
        fs::write(project.join("absent.txt"), "")?;
        fs::write(project.join("dir/untracked.txt"), "")?;
        assert_eq!(
            fixture.stale(&request),
            [path("absent.txt"), path("b.txt"), path("dir")]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn modes_and_links_are_compared_without_following_links() -> Result<()> {
        use std::os::unix::fs::symlink;

        let fixture = fixture()?;
        let project = &fixture.project;
        let outside = fixture.temp.path().join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("c.txt"), "c\n")?;
        symlink(outside.join("c.txt"), project.join("link"))?;
        let request = fixture.capture(&["a.txt", "dir/c.txt", "link"])?;

        fs::write(outside.join("c.txt"), "changed\n")?;
        assert_eq!(fixture.stale(&request), []);
        roomia_platform::fs::set_executable(&project.join("a.txt"))?;
        assert_eq!(fixture.stale(&request), [path("a.txt")]);

        // The same content reached through a linked parent is not the reviewed file.
        fs::write(outside.join("c.txt"), "c\n")?;
        fs::remove_dir_all(project.join("dir"))?;
        symlink(&outside, project.join("dir"))?;
        assert_eq!(fixture.stale(&request), [path("a.txt"), path("dir/c.txt")]);
        Ok(())
    }

    #[test]
    fn replaced_git_directory_is_stale() -> Result<()> {
        let fixture = fixture()?;
        let request = fixture.capture(&["a.txt"])?;
        // Both directories exist at once, so the copy cannot reuse the inode.
        let copy = fixture.temp.path().join("copy");
        init_repo(&copy)?;
        fs::rename(
            fixture.project.join(".git"),
            fixture.temp.path().join("old-git"),
        )?;
        fs::rename(copy.join(".git"), fixture.project.join(".git"))?;
        assert_eq!(fixture.stale(&request), [StalePart::Repository]);
        Ok(())
    }

    #[test]
    fn change_made_while_waiting_or_under_the_guard_is_refused() -> Result<()> {
        let fixture = fixture()?;
        let request = fixture.capture(&["a.txt"])?;
        let holder = Workspace::lock(&fixture.room, Access::Shared)?;
        let state = roomia_platform::fs::canonicalize(fixture.temp.path())?.join("state");
        std::thread::scope(|scope| -> Result<()> {
            let waiting = scope.spawn(|| {
                let _state = StateHome::set(state);
                WriteGuard::acquire(&fixture.room, &request).map(drop)
            });
            fs::write(fixture.project.join("a.txt"), "while waiting\n")?;
            drop(holder);
            let refused = waiting.join().expect("waiting writer").unwrap_err();
            assert!(matches!(&refused, WriteRefused::Stale(parts) if *parts == [path("a.txt")]));
            assert!(refused.to_string().contains("a.txt"));
            Ok(())
        })?;

        let request = fixture.capture(&["a.txt"])?;
        let guard = WriteGuard::acquire(&fixture.room, &request)?;
        fs::write(fixture.project.join("a.txt"), "outside roomia\n")?;
        assert!(matches!(
            guard.revalidate(),
            Err(WriteRefused::Stale(parts)) if parts == [path("a.txt")]
        ));
        Ok(())
    }

    #[test]
    fn unsafe_selections_and_subfolder_workspaces_fail() -> Result<()> {
        let fixture = fixture()?;
        for bad in ["", ".", "../room", "/etc/hosts"] {
            assert!(fixture.capture(&[bad]).is_err(), "accepted {bad:?}");
        }
        let room = Room::init_with_workspace(
            fixture.temp.path().join("nested-room"),
            Some(&fixture.project.join("dir")),
        )?;
        let error = WriteRequest::capture(&room, &[]).unwrap_err();
        assert!(error.to_string().contains("repository root"));
        Ok(())
    }
}
