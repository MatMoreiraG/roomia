//! Rooms on disk: creating and opening a room, its workspace path, and the board, minutes, cost,
//! session and atomic file helpers the commands share.
use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::adapter::{CallMetrics, Effort, Usage};
pub use crate::room_identity::RoomId;

pub(crate) mod writes;

/// One line of `costs.log`: what a call used and where it ran.
#[derive(Debug, Serialize, Deserialize)]
pub struct CostEntry {
    pub time: DateTime<Utc>,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub seconds: f64,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(flatten)]
    pub metrics: CallMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_totals: Option<Usage>,
}

impl CostEntry {
    pub(crate) fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            cached_tokens: self.cached_tokens,
            output_tokens: self.output_tokens,
        }
    }
}

/// An initialized room directory together with the workspace its jobs run in.
pub struct Room {
    path: PathBuf,
    workspace: PathBuf,
    isolated: bool,
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    directory: crate::room_identity::DirectoryId,
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    workspace_directory: Option<crate::room_identity::DirectoryId>,
    /// The UUID the marker held when the room was opened.
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    room_id: Option<RoomId>,
}

/// The room a long-lived writer (a job runner, a leader) opened: its directory identity and
/// UUID. Such a writer keeps the room's absolute path, so after a move a new room can reuse
/// that path. Each write first opens the path and checks it against the fence, and a mismatch
/// refuses the write with [`RoomMoved`] instead of writing into the other room. Writers that
/// open files relative to the returned handle cannot be redirected after the check.
#[derive(Clone, Debug, Default)]
pub(crate) struct RoomFence {
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    directory: Option<crate::room_identity::DirectoryId>,
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    id: Option<RoomId>,
}

/// A write refused because the room path no longer names the room the writer opened.
#[derive(Debug)]
pub struct RoomMoved {
    path: PathBuf,
    reason: &'static str,
}

impl std::fmt::Display for RoomMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "room path {} {}; this process opened the room before it moved and no longer \
             writes there",
            self.path.display(),
            self.reason
        )
    }
}

impl std::error::Error for RoomMoved {}

impl RoomFence {
    /// Open the room directory at `path` and check that it is still the fenced room. `None`
    /// for an unfenced writer (no recorded identity, or a platform without one).
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    pub(crate) fn open(&self, path: &Path) -> Result<Option<File>> {
        let Some(directory) = &self.directory else {
            return Ok(None);
        };
        let moved = |reason| {
            anyhow::Error::new(RoomMoved {
                path: path.to_owned(),
                reason,
            })
        };
        let handle = match roomia_platform::fs::open_dir_nofollow(path) {
            Ok(handle) => handle,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(moved("is gone"));
            }
            Err(error) => {
                return Err(error).with_context(|| format!("opening room {}", path.display()));
            }
        };
        if crate::room_identity::DirectoryId::of_file(&handle)? != *directory {
            return Err(moved("now names another directory"));
        }
        #[cfg(unix)]
        let marker = || read_marker_at(&handle);
        #[cfg(windows)]
        let marker = || crate::room_identity::read_marker(path);
        if let Some(id) = &self.id
            && marker()?.as_ref() != Some(id)
        {
            return Err(moved("now holds another room UUID"));
        }
        Ok(Some(handle))
    }

    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    )))]
    pub(crate) fn open(&self, _path: &Path) -> Result<Option<File>> {
        Ok(None)
    }

    /// Check that `path` still names the fenced room.
    pub(crate) fn check(&self, path: &Path) -> Result<()> {
        self.open(path).map(drop)
    }
}

/// The room UUID in the marker of the directory `room`, read relative to the handle.
#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
fn read_marker_at(room: &File) -> Result<Option<RoomId>> {
    use nix::{
        errno::Errno,
        fcntl::{OFlag, openat},
        sys::stat::Mode,
    };

    let marker = match openat(
        room,
        crate::room_identity::MARKER,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(error).context("reading the room identity marker"),
    };
    let mut text = String::new();
    marker.take(64).read_to_string(&mut text)?;
    Ok(text.trim_end().strip_prefix("1 ").and_then(RoomId::parse))
}

/// Create (if missing) and open the directory `name` inside the verified directory `parent`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn open_child_directory(parent: &File, name: &std::ffi::OsStr) -> Result<File> {
    use nix::{
        errno::Errno,
        fcntl::{OFlag, openat},
        sys::stat::{Mode, mkdirat},
    };

    let open = || {
        openat(
            parent,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
    };
    let directory = match open() {
        Err(Errno::ENOENT) => {
            match mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("creating {}", Path::new(name).display()));
                }
            }
            open()
        }
        other => other,
    };
    Ok(directory
        .with_context(|| format!("opening {}", Path::new(name).display()))?
        .into())
}

impl Room {
    /// Creates the room files at `path`, keeping any that already exist.
    pub fn init(path: impl AsRef<Path>) -> Result<Self> {
        Self::init_with_workspace(path, None)
    }

    /// Like [`Self::init`], also recording a separate workspace path.
    pub fn init_with_workspace(path: impl AsRef<Path>, workspace: Option<&Path>) -> Result<Self> {
        Self::init_files(
            path.as_ref(),
            workspace,
            crate::roles::ROOM_DEFAULTS,
            &default_routing(),
        )
    }

    /// Creates a new room whose room.toml and routing.toml come from `profile`. Refuses a
    /// directory that already holds a room or either configuration file, so a profile never
    /// overwrites settings.
    pub fn init_from_profile(
        path: impl AsRef<Path>,
        workspace: Option<&Path>,
        profile: &crate::profile::Rendered,
    ) -> Result<Self> {
        let path = path.as_ref();
        for name in ["sessions.json", "room.toml", "routing.toml"] {
            anyhow::ensure!(
                !path.join(name).try_exists()?,
                "{} already exists; a profile only sets up a new room",
                path.join(name).display()
            );
        }
        Self::init_files(path, workspace, &profile.room, &profile.routing)
    }

    fn init_files(
        path: &Path,
        workspace: Option<&Path>,
        room_config: &str,
        routing: &str,
    ) -> Result<Self> {
        let resolved_workspace = workspace
            .map(|dir| -> Result<PathBuf> {
                let dir = roomia_platform::fs::canonicalize(dir)
                    .context("could not resolve workspace")?;
                anyhow::ensure!(dir.is_dir(), "workspace path is not a directory");
                Ok(dir)
            })
            .transpose()?;
        fs::create_dir_all(path.join("deliverables"))?;
        let room_canon =
            roomia_platform::fs::canonicalize(path).context("could not resolve room directory")?;
        let setting = resolved_workspace
            .map(|dir| -> Result<String> {
                let stored = relative_workspace(&room_canon, &dir);
                Ok(stored
                    .to_str()
                    .context("workspace path must be UTF-8")?
                    .to_owned())
            })
            .transpose()?;
        let lock = roomia_platform::fs::open_dir_lock(path)?;
        lock.lock_file()?;
        for (name, contents) in [
            ("minutes.md", ""),
            ("board.md", ""),
            ("costs.log", ""),
            ("sessions.json", "{}\n"),
            ("routing.toml", routing),
            ("room.toml", room_config),
        ] {
            let file = path.join(name);
            if !file.try_exists()? {
                atomic_write(&file, contents.as_bytes())?;
            }
        }
        if let Some(setting) = setting {
            let config = path.join("room.toml");
            let mut document = match fs::read_to_string(&config) {
                Ok(existing) => existing
                    .parse::<toml_edit::DocumentMut>()
                    .context("could not parse room.toml")?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
                Err(error) => return Err(error.into()),
            };
            if document
                .get("workspace")
                .is_some_and(|item| !item.is_table_like())
            {
                document["workspace"] = toml_edit::value(setting);
            } else {
                let table = document
                    .entry("workspace")
                    .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
                    .as_table_like_mut()
                    .context("[workspace] must be a table")?;
                table.insert("path", toml_edit::value(setting));
            }
            crate::roles::canonicalize_room(&mut document);
            atomic_write(&config, document.to_string().as_bytes())?;
        }
        let room = Self::open(path)?;
        drop(lock);
        crate::room_identity::enroll_if_possible(room.path())?;
        Ok(room)
    }

    /// Finds the room directory: `explicit` (or a project directory holding `.roomia`), else the
    /// nearest `.roomia` from `start` upward, else `./room`.
    pub fn locate(explicit: Option<&Path>, start: &Path) -> PathBuf {
        let initialized = Self::is_initialized;
        if let Some(path) = explicit {
            let inner = path.join(".roomia");
            return if !initialized(path) && initialized(&inner) {
                inner
            } else {
                path.to_owned()
            };
        }
        let legacy = start.join("room");
        if initialized(&legacy) {
            return legacy;
        }
        start
            .ancestors()
            .map(|dir| dir.join(".roomia"))
            .find(|dir| initialized(dir))
            .unwrap_or(legacy)
    }

    /// Opens an existing room, resolving the workspace from its room.toml.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path =
            roomia_platform::fs::canonicalize(path.as_ref()).context("could not open room")?;
        anyhow::ensure!(path.is_dir(), "room path is not a directory");
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        let directory = crate::room_identity::DirectoryId::of_link_path(&path)?;
        anyhow::ensure!(Self::is_initialized(&path), "room is not initialized");
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        let room_id = crate::room_identity::read_marker(&path).ok().flatten();
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        if let Some(id) = &room_id {
            crate::room_locator::check_pending(id)?;
        }
        let workspace = match fs::read_to_string(path.join("room.toml")) {
            Ok(text) => parse_workspace(&text).context("could not parse room.toml")?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let workspace = workspace
            .map(|ws| resolve_workspace(&path, &ws))
            .unwrap_or_else(|| path.clone());
        let room = Self {
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            directory,
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            workspace_directory: workspace_directory(&workspace),
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            room_id,
            path,
            workspace,
            isolated: false,
        };
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        anyhow::ensure!(
            crate::room_identity::DirectoryId::of_link_path(&room.path)? == room.directory,
            "room directory changed while opening {}",
            room.path.display()
        );
        Ok(room)
    }

    /// Open a verified room for reading, following its workspace if the on-disk setting still
    /// points to the recorded location of a moved workspace.
    pub fn open_located(location: &crate::room_locator::RoomLocation) -> Result<Self> {
        let mut room = Self::open(&location.room)?;
        anyhow::ensure!(
            room.path == location.room && room.id()?.as_ref() == Some(&location.id),
            "room identity changed"
        );
        if room.workspace == location.recorded_workspace {
            room.workspace.clone_from(&location.workspace);
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            {
                room.workspace_directory = workspace_directory(&room.workspace);
            }
        }
        Ok(room)
    }

    pub(crate) fn is_initialized(path: &Path) -> bool {
        path.join("sessions.json").is_file()
    }

    pub(crate) fn ensure_routing_config(&self) -> Result<PathBuf> {
        let lock = roomia_platform::fs::open_dir_lock(&self.path)?;
        lock.lock_file()?;
        let _guard = crate::state::UnlockOnDrop(lock);
        let routing = default_routing();
        for (name, default) in [
            ("routing.toml", routing.as_str()),
            ("room.toml", crate::roles::ROOM_DEFAULTS),
        ] {
            let path = self.path.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    anyhow::ensure!(metadata.is_file(), "{name} must be a regular file")
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    atomic_write(&path, default.as_bytes())?
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(self.path.join("routing.toml"))
    }

    /// The room directory holding the board, minutes, costs and sessions.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the room-local marker, if enrolled. A copied marker can carry the same ID.
    pub fn id(&self) -> Result<Option<RoomId>> {
        crate::room_identity::read_marker(self.path())
    }

    /// The identity a writer holding this room's path checks before each write.
    pub(crate) fn fence(&self) -> RoomFence {
        RoomFence {
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            directory: Some(self.directory.clone()),
            // A room enrolled after it was opened has its marker read now; the directory
            // check still refuses a path that names another directory.
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            id: self.room_id.clone().or_else(|| self.id().ok().flatten()),
        }
    }

    /// Open the room file `name` for appending (and reading with `read`). On Linux the file is
    /// opened relative to the room directory after checking the fence, so a process that opened
    /// this room before a move never appends to a new room at the old path.
    fn open_for_append(&self, name: &str, read: bool) -> Result<File> {
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        if let Some(room) = self.fence().open(&self.path)? {
            use nix::{
                fcntl::{OFlag, openat},
                sys::stat::Mode,
            };

            let access = if read { OFlag::O_RDWR } else { OFlag::O_WRONLY };
            return Ok(openat(
                &room,
                name,
                access | OFlag::O_APPEND | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("opening {}", self.path.join(name).display()))?
            .into());
        }
        // Windows locks a file only through a handle that may read or write it, and an
        // append-only handle may do neither.
        Ok(OpenOptions::new()
            .read(read || cfg!(windows))
            .append(true)
            .open(self.path.join(name))?)
    }

    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    pub(crate) fn verify_directory(&self) -> Result<()> {
        anyhow::ensure!(
            crate::room_identity::DirectoryId::of_link_path(&self.path)? == self.directory,
            "room directory changed at {}",
            self.path.display()
        );
        if let Some(id) = self.id()? {
            crate::room_locator::check_pending(&id)?;
        }
        Ok(())
    }

    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    pub(crate) fn verify_workspace(
        &self,
        canonical: &Path,
    ) -> Result<crate::room_identity::DirectoryId> {
        let current = crate::room_identity::DirectoryId::of_link_path(canonical)?;
        anyhow::ensure!(
            self.workspace_directory
                .as_ref()
                .is_none_or(|directory| directory == &current),
            "workspace directory changed at {}",
            canonical.display()
        );
        Ok(current)
    }

    /// Records this room's identity and freezes its current storage keys. Verifies ownership
    /// against the registry if the marker already exists.
    pub fn enroll(&self) -> Result<RoomId> {
        crate::room_identity::enroll(self.path())
    }

    /// The folder jobs run in, the room directory unless room.toml sets another.
    pub fn workspace(&self) -> PathBuf {
        self.workspace.clone()
    }

    pub(crate) fn in_worktree(&self, workspace: &Path) -> Self {
        Self {
            path: self.path.clone(),
            workspace: workspace.into(),
            isolated: true,
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            directory: self.directory.clone(),
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            workspace_directory: workspace_directory(workspace),
            #[cfg(any(
                windows,
                target_os = "macos",
                all(target_os = "linux", target_env = "gnu")
            ))]
            room_id: self.room_id.clone(),
        }
    }

    pub(crate) fn deliverables(&self) -> PathBuf {
        if self.isolated {
            &self.workspace
        } else {
            &self.path
        }
        .join("deliverables")
    }

    pub(crate) fn notes_dir(&self) -> Option<&Path> {
        (self.workspace != self.path).then_some(&self.path)
    }

    /// Appends one dated entry from `author` to the end of the minutes.
    pub fn append_minutes(&self, author: &str, text: &str) -> Result<()> {
        self.append(
            "minutes.md",
            &format!("\n## {} — {author}\n\n{text}\n", Utc::now().to_rfc3339()),
        )
    }

    /// The last `n` dated minutes entries, oldest first; empty text for zero.
    pub fn recent_minutes(&self, n: usize) -> Result<String> {
        if n == 0 {
            return Ok(String::new());
        }

        let mut file = File::open(self.path.join("minutes.md"))?;
        file.lock_file_shared()?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;

        let start = text
            .rmatch_indices("\n## ")
            .filter(|&(index, heading)| {
                text[index + heading.len()..]
                    .lines()
                    .next()
                    .and_then(|line| line.split_once(" — "))
                    .is_some_and(|(time, _)| DateTime::parse_from_rfc3339(time).is_ok())
            })
            .nth(n - 1)
            .map_or(0, |(index, _)| index + 1);
        Ok(text[start..].trim_start_matches('\n').to_owned())
    }

    /// The board file as written.
    pub fn read_board(&self) -> Result<String> {
        Ok(fs::read_to_string(self.path.join("board.md"))?)
    }

    /// Replaces the board file atomically.
    pub fn write_board(&self, text: &str) -> Result<()> {
        atomic_write(&self.path.join("board.md"), text.as_bytes())
    }

    /// Appends a cost entry to `costs.log` under a file lock.
    pub fn log_cost(&self, entry: CostEntry) -> Result<()> {
        use std::io::{Seek, SeekFrom};

        let line = serde_json::to_string(&entry)?;
        let path = self.path.join("costs.log");
        let mut file = self.open_for_append("costs.log", true)?;
        file.lock_file()?;
        let mut record = String::new();
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                record.push('\n');
            }
        }
        record.push_str(&line);
        record.push('\n');
        writes::append(&path, record.as_bytes(), || {
            Ok(file.write_all(record.as_bytes())?)
        })
    }

    pub(crate) fn costs(&self) -> Result<Vec<CostEntry>> {
        let path = self.path.join("costs.log");
        let file = File::open(&path)?;
        file.lock_file_shared()?;
        let mut costs = Vec::new();
        for (index, line) in BufReader::new(file).split(b'\n').enumerate() {
            let line = line?;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice(&line) {
                Ok(entry) => costs.push(entry),
                Err(_) => warn_corrupt(&path, Some(index + 1), "invalid cost record"),
            }
        }
        Ok(costs)
    }

    /// The cost log with Codex session totals turned back into per-call tokens.
    pub fn cost_history(&self) -> Result<Vec<CostEntry>> {
        let mut history = self.costs()?;
        let mut previous = BTreeMap::new();
        for entry in &mut history {
            if entry.agent != "codex" || entry.job.is_some() {
                continue;
            }
            let total = entry.usage();
            if let Some(baseline) = previous.insert(entry.session.clone(), total) {
                let delta = total.since(baseline);
                entry.input_tokens = delta.input_tokens;
                entry.cached_tokens = delta.cached_tokens;
                entry.output_tokens = delta.output_tokens;
            }
        }
        Ok(history)
    }

    /// The saved session id for `agent`, when the room has one.
    pub fn session(&self, agent: &str) -> Option<String> {
        self.read_session(agent).ok().flatten()
    }

    pub(crate) fn read_session(&self, agent: &str) -> Result<Option<String>> {
        Ok(self.sessions()?.remove(agent))
    }

    /// Saves `id` as the session for `agent`.
    pub fn set_session(&self, agent: &str, id: &str) -> Result<()> {
        let lock = roomia_platform::fs::open_dir_lock(&self.path)?;
        lock.lock_file()?;
        let mut sessions = self.sessions()?;
        sessions.insert(agent.to_owned(), id.to_owned());
        atomic_write(
            &self.path.join("sessions.json"),
            &serde_json::to_vec(&sessions)?,
        )
    }

    /// All saved session ids keyed by agent name.
    pub fn sessions(&self) -> Result<BTreeMap<String, String>> {
        let file = File::open(self.path.join("sessions.json"))?;
        serde_json::from_reader(file).context("could not parse sessions.json")
    }

    pub(crate) fn append(&self, name: &str, text: &str) -> Result<()> {
        let path = self.path.join(name);
        let mut file = self.open_for_append(name, false)?;
        file.lock_file()?;
        writes::append(&path, text.as_bytes(), || {
            Ok(file.write_all(text.as_bytes())?)
        })
    }
}

/// The routing.toml of a new room (and of one whose routing.toml went missing): the commented
/// defaults.
pub(crate) fn default_routing() -> String {
    crate::route::DEFAULT_CONFIG.to_owned()
}

/// The folder that relative `workspace.path` entries are resolved from: the project folder
/// holding `.roomia`, or the room folder itself for rooms not named `.roomia`.
pub fn workspace_base(room: &Path) -> PathBuf {
    if room.file_name().is_some_and(|name| name == ".roomia") {
        room.parent().unwrap_or(room).to_path_buf()
    } else {
        room.to_path_buf()
    }
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn workspace_directory(path: &Path) -> Option<crate::room_identity::DirectoryId> {
    crate::room_identity::DirectoryId::of_path(path).ok()
}

/// Resolves a `workspace.path` value (relative or absolute) for `room`.
/// Absolute paths are kept as written so symlinked workspace names stay intact.
pub fn resolve_workspace(room: &Path, value: &Path) -> PathBuf {
    if value.is_absolute() {
        return value.to_path_buf();
    }
    normalize_path(&workspace_base(room).join(value))
}

/// Expresses `workspace` relative to [`workspace_base`] for `room` (e.g. `"."` for the project
/// folder holding `.roomia`, or `"../project"` for a sibling). Falls back to `workspace` when
/// the paths share no folder (the root alone does not count, so a workspace on another mount
/// stays absolute).
pub fn relative_workspace(room: &Path, workspace: &Path) -> PathBuf {
    relative_path(&workspace_base(room), workspace)
}

pub(crate) fn relative_path(base: &Path, target: &Path) -> PathBuf {
    let from: Vec<_> = base.components().collect();
    let to: Vec<_> = target.components().collect();
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    if !from[..common]
        .iter()
        .any(|component| matches!(component, Component::Normal(_)))
    {
        return target.to_path_buf();
    }
    // Joined with `/` on every platform, so a room's settings read the same when it moves
    // between systems; Windows accepts `/` in a path too.
    let mut result = std::ffi::OsString::new();
    let parts = std::iter::repeat_n(std::ffi::OsStr::new(".."), from.len() - common)
        .chain(to[common..].iter().map(|component| component.as_os_str()));
    for (index, part) in parts.enumerate() {
        if index > 0 {
            result.push("/");
        }
        result.push(part);
    }
    if result.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(result)
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => {
                    out.push(component.as_os_str());
                }
            },
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn parse_workspace(text: &str) -> Result<Option<PathBuf>> {
    use crate::call_policy::field;

    let mut root: toml::Table = toml::from_str(text)?;
    let path = if let Some(toml::Value::Table(table)) = root.get_mut("workspace") {
        field(table, "path").context("[workspace]")?
    } else {
        field::<PathBuf>(&mut root, "workspace")?
    };
    if let Some(path) = &path {
        anyhow::ensure!(
            !path.as_os_str().is_empty(),
            "workspace path must not be empty"
        );
    }
    Ok(path)
}

pub(crate) fn rebase_workspace_config(
    text: &str,
    location: &crate::room_locator::RoomLocation,
    before_move: bool,
) -> Result<Option<String>> {
    let Some(setting) = parse_workspace(text)? else {
        anyhow::ensure!(
            location.workspace == location.room
                && location.recorded_workspace == location.recorded_room,
            "workspace setting is missing for the recorded workspace"
        );
        return Ok(None);
    };
    let recorded = resolve_workspace(&location.recorded_room, &setting);
    let target = location.remap_path(&recorded);
    let current = resolve_workspace(&location.room, &setting);
    if location
        .resolve_proposed(&current, before_move)
        .is_ok_and(|path| path == location.workspace)
    {
        return Ok(None);
    }
    anyhow::ensure!(
        location
            .resolve_proposed(&target, before_move)
            .is_ok_and(|path| path == location.workspace),
        "workspace setting no longer points to the verified workspace"
    );
    let setting = if setting.is_absolute() {
        target
    } else {
        relative_workspace(&location.room, &target)
    };
    let mut document = text.parse::<toml_edit::DocumentMut>()?;
    let item = document
        .get_mut("workspace")
        .context("missing workspace setting")?;
    let item = if let Some(table) = item.as_table_like_mut() {
        table
            .get_mut("path")
            .context("missing workspace.path setting")?
    } else {
        item
    };
    replace_path_setting(item, &setting)?;
    crate::roles::canonicalize_room(&mut document);
    Ok(Some(document.to_string()))
}

pub(crate) fn replace_path_setting(item: &mut toml_edit::Item, setting: &Path) -> Result<()> {
    let value = item.as_value_mut().context("expected a TOML path value")?;
    let mut replacement = toml_edit::Value::from(setting.to_str().context("path is not UTF-8")?);
    *replacement.decor_mut() = value.decor().clone();
    *value = replacement;
    Ok(())
}

pub(crate) fn warn_corrupt(path: &Path, line: Option<usize>, reason: &str) {
    type RecordLocation = (PathBuf, Option<usize>);
    static REPORTED: OnceLock<Mutex<HashSet<RecordLocation>>> = OnceLock::new();
    if REPORTED
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert((path.to_owned(), line))
    {
        let line = line.map_or_else(String::new, |line| format!(" line {line}"));
        eprintln!("warning: skipping {}{line}: {reason}", path.display());
    }
}

/// Replace a file atomically using a temporary file in the same directory.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    atomic_write_with(path, data, false)
}

/// Like [`atomic_write`], creating the temporary file private to the user (mode 0o600 on Unix)
/// so the file is never visible with wider permissions.
pub(crate) fn atomic_write_private(path: &Path, data: &[u8]) -> Result<()> {
    atomic_write_with(path, data, true)
}

fn atomic_write_with(path: &Path, data: &[u8], private: bool) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().context("file has no parent directory")?;
    let (temporary, mut file) = loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".roomia-{}-{serial}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        if private {
            roomia_platform::fs::create_private(&mut options);
        }
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        writes::replace(path, data, &file, || Ok(fs::rename(&temporary, path)?))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn locate_accepts_project_dir_and_walks_up() -> Result<()> {
        let temp = tempfile::tempdir()?;
        // Rooms are canonical; the temp folder is a symlink on macOS (`/var` to `/private/var`).
        let dir = roomia_platform::fs::canonicalize(temp.path())?;
        let dir = dir.as_path();
        let project = dir.join("proj");
        let room = Room::init(project.join(".roomia"))?;
        let deep = project.join("a/b");
        fs::create_dir_all(&deep)?;
        assert_eq!(Room::locate(Some(&project), dir), project.join(".roomia"));
        assert_eq!(
            Room::locate(Some(&project.join(".roomia")), dir),
            project.join(".roomia")
        );
        assert_eq!(Room::locate(None, &deep), project.join(".roomia"));
        let legacy = Room::init(dir.join("room"))?;
        assert_eq!(Room::locate(None, dir), legacy.path());
        assert!(Room::open(Room::locate(None, &deep)).is_ok());
        drop(room);
        Ok(())
    }

    use super::*;

    /// W4: a routing.toml recreated by ensure_routing_config matches the initial template.
    #[test]
    fn recreated_routing_matches_the_default_template() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let made = fs::read_to_string(dir.path().join("routing.toml"))?;
        fs::remove_file(dir.path().join("routing.toml"))?;
        let path = room.ensure_routing_config()?;
        assert_eq!(fs::read_to_string(path)?, made);
        Ok(())
    }

    /// W10: only the root in common keeps the workspace absolute.
    #[test]
    fn relative_workspace_keeps_another_mount_absolute() {
        let room = Path::new("/home/u/p/.roomia");
        assert_eq!(
            relative_workspace(room, Path::new("/mnt/x")),
            PathBuf::from("/mnt/x")
        );
        assert_eq!(
            relative_workspace(room, Path::new("/home/u/q")),
            PathBuf::from("../q")
        );
        assert_eq!(
            relative_workspace(room, Path::new("/home/u/p")),
            PathBuf::from(".")
        );
    }

    #[test]
    fn reads_room_workspace_or_defaults_to_room() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        assert_eq!(room.workspace(), room.path());

        let config = room.path().join("room.toml");
        fs::write(&config, "# No workspace set\n")?;
        assert_eq!(Room::open(room.path())?.workspace(), room.path());

        let workspace = room.path().join("a # workspace");
        fs::create_dir(&workspace)?;
        fs::write(
            &config,
            format!(
                "# Room config\nworkspace = {} # project\n",
                serde_json::to_string(&workspace)?
            ),
        )?;
        assert_eq!(Room::open(room.path())?.workspace(), workspace);
        let mut existing = fs::read_to_string(&config)?;
        existing.push_str("[calls]\ntimeout = '30m'\n");
        fs::write(&config, existing)?;
        let room = Room::init_with_workspace(room.path(), Some(dir.path()))?;
        assert_eq!(
            room.workspace(),
            roomia_platform::fs::canonicalize(dir.path())?
        );
        assert_eq!(
            crate::call_policy::RoomPolicy::load(room.path())?.timeout,
            std::time::Duration::from_secs(1800)
        );
        Ok(())
    }

    #[test]
    fn workspace_table_uses_the_same_path_as_init() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("project");
        let room_dir = dir.path().join("room");
        fs::create_dir(&project)?;
        let room = Room::init(&room_dir)?;
        let path = room.path().join("room.toml");
        fs::write(
            &path,
            "# keep this\n[workspace]\ndefault_junior = 'shared'\n",
        )?;
        let room = Room::init_with_workspace(&room_dir, Some(&project))?;
        assert_eq!(
            room.workspace(),
            roomia_platform::fs::canonicalize(&project)?
        );
        let text = fs::read_to_string(&path)?;
        assert!(text.starts_with("# keep this\n"));
        assert!(text.contains("path = \"../project\""), "{text}");
        assert_eq!(
            crate::call_policy::RoomPolicy::load(room.path())?.default_junior,
            crate::workspace::Access::Shared
        );
        Ok(())
    }

    #[test]
    fn dot_roomia_stores_relative_workspace_and_reads_legacy_absolute() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("project");
        let sub = project.join("sub");
        fs::create_dir_all(&sub)?;

        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        let text = fs::read_to_string(room.path().join("room.toml"))?;
        assert!(text.contains("[workspace]\npath = \".\""), "{text}");
        assert_eq!(
            room.workspace(),
            roomia_platform::fs::canonicalize(&project)?
        );

        // Relative sub-folder under the project resolves against the folder holding .roomia.
        fs::write(
            room.path().join("room.toml"),
            "[workspace]\npath = \"sub\"\n",
        )?;
        assert_eq!(
            Room::open(room.path())?.workspace(),
            roomia_platform::fs::canonicalize(&sub)?
        );

        // Existing room.toml with an absolute path still works.
        fs::write(
            room.path().join("room.toml"),
            format!(
                "workspace = {:?}\n",
                roomia_platform::fs::canonicalize(&project)?
            ),
        )?;
        assert_eq!(
            Room::open(room.path())?.workspace(),
            roomia_platform::fs::canonicalize(&project)?
        );

        // Empty workspace path is rejected.
        fs::write(room.path().join("room.toml"), "[workspace]\npath = \"\"\n")?;
        assert!(Room::open(room.path()).is_err());
        Ok(())
    }

    #[test]
    fn costs_skip_torn_records_and_keep_later_appends() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let entry = || CostEntry {
            role: None,
            time: Utc::now(),
            agent: "codex".into(),
            account: None,
            model: None,
            effort: None,
            note: None,
            input_tokens: 42,
            cached_tokens: 0,
            output_tokens: 3,
            seconds: 0.25,
            session: "session".into(),
            job: Some("job".into()),
            metrics: Default::default(),
            session_totals: None,
        };
        room.log_cost(entry())?;
        let mut log = OpenOptions::new()
            .append(true)
            .open(room.path().join("costs.log"))?;
        log.write_all(b"{\"input_tokens\":")?;
        assert_eq!(room.costs()?.len(), 1);
        room.log_cost(entry())?;
        assert_eq!(room.cost_history()?.len(), 2);
        Ok(())
    }

    #[test]
    fn init_preserves_state_and_sessions_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("room");
        let room = Room::init(&path)?;
        assert!(!path.join("memory").exists());
        assert!(path.join("deliverables").is_dir());
        room.write_board("Fixture board")?;
        room.append_minutes("tester", "Fixture entry")?;
        room.set_session("codex", "thread-1")?;
        room.set_session("claude", "thread-2")?;
        Room::init(&path)?;
        let room = Room::open(&path)?;
        assert_eq!(room.read_board()?, "Fixture board");
        assert!(fs::read_to_string(path.join("minutes.md"))?.contains("Fixture entry"));
        assert_eq!(room.session("codex").as_deref(), Some("thread-1"));
        assert_eq!(room.session("claude").as_deref(), Some("thread-2"));
        assert_eq!(room.session("agy"), None);
        Ok(())
    }
}
