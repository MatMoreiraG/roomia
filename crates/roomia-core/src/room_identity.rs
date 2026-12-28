//! A room-local marker and an external binding. Enrollment leaves the activity registry and
//! every path-keyed store in place, so older writers can keep using them until relocation lands.

use roomia_platform::fs::FileLock as _;
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    room::{Room, atomic_write},
    room_locator::{Candidates, locate_in},
    state::{self, UnlockOnDrop},
    workspace::git_command,
};

pub(crate) const MARKER: &str = "room-id";
const VERSION: u32 = 1;

/// The UUID carried by an enrolled room directory.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct RoomId(String);

impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RoomId {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom("invalid room UUID"))
    }
}

impl RoomId {
    fn new() -> Result<Self> {
        let mut bytes = [0_u8; 16];
        roomia_platform::random::fill(&mut bytes)?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex = format!("{:032x}", u128::from_be_bytes(bytes));
        Ok(Self(format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..],
        )))
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        (bytes.len() == 36
            && bytes[14] == b'4'
            && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
            && bytes.iter().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    *byte == b'-'
                } else {
                    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
                }
            }))
        .then(|| Self(text.to_owned()))
    }

    fn binding_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{self}.json"))
    }
}

/// A directory as a device and inode. See `PartialEq` for how a saved one is compared.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DirectoryId {
    device: u64,
    inode: u64,
}

impl PartialEq for DirectoryId {
    fn eq(&self, other: &Self) -> bool {
        self.inode == other.inode
            && (self.device == other.device
                || (anonymous_device(self.device) && anonymous_device(other.device)))
    }
}

impl Eq for DirectoryId {}

/// Linux major 0: btrfs subvolumes and other filesystems without a block device of their own.
/// The kernel hands these numbers out at mount time, so a saved one can differ after a reboot.
/// The room marker and the inode still have to match.
fn anonymous_device(device: u64) -> bool {
    cfg!(target_os = "linux") && device & 0xffff_f000_000f_ff00 == 0
}

/// Anonymous minor numbers searched for a key saved before digests ignored them.
const ANONYMOUS_MINORS: u64 = 4096;

/// The Linux device number with major 0 and this minor.
fn anonymous_number(minor: u64) -> u64 {
    (minor & 0xff) | ((minor & !0xff) << 12)
}

impl DirectoryId {
    /// The key `hash` makes of this directory. An anonymous device number is hashed as 0, since it
    /// can change at every mount. Earlier versions hashed the number itself, so while nothing is
    /// stored under the stable key, a key with such a number that `stored` finds stays in use.
    pub(crate) fn saved_digest(
        &self,
        hash: impl Fn(&Self) -> Result<String>,
        stored: impl Fn(&str) -> Result<bool>,
    ) -> Result<String> {
        if !anonymous_device(self.device) {
            return hash(self);
        }
        let on = |device| {
            hash(&Self {
                device,
                inode: self.inode,
            })
        };
        let stable = on(0)?;
        if stored(&stable)? {
            return Ok(stable);
        }
        // The current number first: it is the one saved since the last mount.
        for device in
            std::iter::once(self.device).chain((1..ANONYMOUS_MINORS).map(anonymous_number))
        {
            let key = on(device)?;
            if stored(&key)? {
                return Ok(key);
            }
        }
        Ok(stable)
    }

    fn from_key(metadata: &fs::Metadata, key: roomia_platform::fs::FileKey) -> Result<Self> {
        ensure!(metadata.is_dir(), "expected a room or workspace directory");
        Ok(Self {
            device: key.device(),
            inode: key.inode(),
        })
    }

    /// The directory open as `file`.
    pub(crate) fn of_file(file: &fs::File) -> Result<Self> {
        Self::from_key(&file.metadata()?, roomia_platform::fs::handle_key(file)?)
    }

    /// The directory at `path`, following a final symlink.
    pub(crate) fn of_path(path: &Path) -> Result<Self> {
        Self::at(path, true)
    }

    /// The directory at `path` itself; a symlink there is not a directory.
    pub(crate) fn of_link_path(path: &Path) -> Result<Self> {
        Self::at(path, false)
    }

    fn at(path: &Path, follow: bool) -> Result<Self> {
        let metadata = if follow {
            fs::metadata(path)?
        } else {
            fs::symlink_metadata(path)?
        };
        // Unix reads the key from the same metadata; Windows has to open the directory for it.
        let key = match roomia_platform::fs::file_key(&metadata) {
            Some(key) => key,
            None if metadata.is_dir() => roomia_platform::fs::path_key(path, follow)?,
            None => anyhow::bail!("expected a room or workspace directory"),
        };
        Self::from_key(&metadata, key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub(crate) version: u32,
    pub(crate) id: RoomId,
    pub(crate) room: PathBuf,
    pub(crate) workspace: PathBuf,
    pub(crate) room_directory: DirectoryId,
    pub(crate) workspace_directory: DirectoryId,
    pub(crate) room_key: String,
    pub(crate) workspace_key: String,
}

impl Binding {
    pub(crate) fn read(dir: &Path, id: &RoomId) -> Result<Option<Self>> {
        let path = id.binding_path(dir);
        let Some(bytes) = read_regular(&path, 64 * 1024)? else {
            return Ok(None);
        };
        let binding: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid room identity binding {}", path.display()))?;
        ensure!(
            binding.version == VERSION
                && binding.id == *id
                && binding.room.is_absolute()
                && binding.workspace.is_absolute()
                && [&binding.room_key, &binding.workspace_key]
                    .into_iter()
                    .all(|key| {
                        key.len() == 64
                            && key
                                .bytes()
                                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    }),
            "invalid room identity binding {}",
            path.display()
        );
        Ok(Some(binding))
    }

    fn verify_owner(&self, room: &Path, directory: &DirectoryId) -> Result<()> {
        if self.room != room || self.room_directory != *directory {
            return Err(anyhow::Error::new(Conflict(format!(
                "room identity {} belongs to {}; cannot enroll {}",
                self.id,
                self.room.display(),
                room.display(),
            ))));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Conflict(String);

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Conflict {}

fn read_regular(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(
            metadata.is_file(),
            "{} must be a regular file",
            path.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{} is too large",
        path.display()
    );
    Ok(Some(bytes))
}

pub(crate) fn read_marker(room: &Path) -> Result<Option<RoomId>> {
    let path = room.join(MARKER);
    let Some(bytes) = read_regular(&path, 64)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes)?.trim_end();
    let id = text
        .strip_prefix("1 ")
        .and_then(RoomId::parse)
        .with_context(|| format!("invalid room identity marker {}", path.display()))?;
    Ok(Some(id))
}

pub(crate) fn enroll(room: &Path) -> Result<RoomId> {
    let (id, adopted) = enroll_locked(room, &crate::registry::identity_directory()?)?;
    if adopted {
        // Both locks are released here: the repair opens the room, reads the registry and
        // takes the history locks. It never fails the adopt (it does nothing while a leader
        // of the room still runs), so its error is only reported.
        if let Err(error) = repair_adopted_history(room) {
            eprintln!(
                "roomia: could not move the saved leader sessions of a moved room: {error:#}"
            );
        }
    }
    Ok(id)
}

fn repair_adopted_history(room: &Path) -> Result<()> {
    let room = crate::room::Room::open(room)?;
    crate::leaders::repair_history_located(
        &crate::leaders::directory()?,
        &room,
        &crate::registry::RoomPaths::read(),
    )?;
    Ok(())
}

/// Legacy rooms and read-only state remain usable. An ownership conflict must not overwrite the
/// activity record of the registered room.
pub(crate) fn enroll_if_possible(room: &Path) -> Result<()> {
    if room.join("sessions.json").is_file()
        && let Err(error) = enroll(room)
        && error.is::<Conflict>()
    {
        return Err(error);
    }
    Ok(())
}

/// The directory under `lock`. Unix locks the room directory itself and reads it from that
/// descriptor; Windows locks a stream of it, so it reads the path while holding the lock.
fn locked_directory(room: &Path, lock: &UnlockOnDrop) -> Result<DirectoryId> {
    if cfg!(unix) {
        DirectoryId::of_file(&lock.0)
    } else {
        DirectoryId::of_path(room)
    }
}

#[cfg(test)]
fn enroll_in(room: &Path, dir: &Path) -> Result<RoomId> {
    enroll_locked(room, dir).map(|(id, _)| id)
}

/// Enrolls `room`; the flag tells whether it adopted a room moved outside Roomia. The locks
/// are released when this returns.
fn enroll_locked(room: &Path, dir: &Path) -> Result<(RoomId, bool)> {
    let room = roomia_platform::fs::canonicalize(room)?;
    let directory = DirectoryId::of_path(&room)?;
    if let Some(id) = read_marker(&room)?
        && let Some(binding) = Binding::read(dir, &id)?
        && binding.verify_owner(&room, &directory).is_ok()
    {
        return Ok((id, false));
    }

    // Lock order: room directory, then identity registry. Re-read after locking to pick up an
    // enrollment made by another process. Ordinary activity updates do not take these locks.
    let room_lock = roomia_platform::fs::open_dir_lock(&room)?;
    room_lock.lock_file()?;
    let room_lock = UnlockOnDrop(room_lock);
    ensure!(
        directory == locked_directory(&room, &room_lock)?,
        "room directory changed"
    );
    let marker = read_marker(&room)?;
    fs::create_dir_all(dir)?;
    let registry_lock = roomia_platform::fs::open_dir_lock(dir)?;
    registry_lock.lock_file()?;
    let registry_lock = UnlockOnDrop(registry_lock);
    if let Some(id) = &marker
        && let Some(binding) = Binding::read(dir, id)?
    {
        if binding.verify_owner(&room, &directory).is_ok() {
            return Ok((id.clone(), false));
        }
        // The recorded folder is gone and this directory is the recorded one: a move made
        // outside Roomia. Adopt it unless the activity entry still lists a live job.
        if adopt_moved(dir, &binding, &room)? {
            return Ok((id.clone(), true));
        }
        binding.verify_owner(&room, &directory)?;
        return Ok((id.clone(), false));
    }

    let configured = Room::open(&room)?;
    let room_key = state::path_digest(&room);
    let registry = dir.parent().context("identity store has no registry")?;
    let reserved = existing_reservation(dir, &room_key, &room)?;
    if let Some(binding) = &reserved {
        binding.verify_owner(&room, &directory)?;
        if let Some(id) = &marker
            && *id != binding.id
        {
            return Err(anyhow::Error::new(Conflict(format!(
                "room directory {} is registered as {}, but its marker says {id}",
                room.display(),
                binding.id
            ))));
        }
    }
    keep_out_of_git(&room)?;
    if let Err(error) = keep_work_files_out_of_git(&room) {
        eprintln!("roomia: could not update Git exclude for work files: {error:#}");
    }

    let id = if let Some(binding) = reserved {
        binding.id
    } else {
        let id = match marker.clone() {
            Some(id) => id,
            None => loop {
                let id = RoomId::new()?;
                if Binding::read(dir, &id)?.is_none() {
                    break id;
                }
            },
        };
        let workspace = roomia_platform::fs::canonicalize(configured.workspace())?;
        let workspace_directory = DirectoryId::of_path(&workspace)?;
        #[cfg(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))]
        let workspace_key = crate::room_locator::workspace_key(
            dir.parent()
                .and_then(Path::parent)
                .context("identity store has no state directory")?,
            &workspace,
            &workspace_directory,
        )?;
        #[cfg(not(any(
            windows,
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        )))]
        let workspace_key = state::path_digest(&workspace);
        let room_key = if crate::registry::key_owner(registry, &room_key)?
            .is_some_and(|owner| owner != id.to_string())
        {
            let replacement = crate::registry::unbound_room_key(registry, &room_key, &directory)?;
            crate::registry::binding_key(registry, &replacement, &id)?
        } else {
            room_key
        };
        let binding = Binding {
            version: VERSION,
            id: id.clone(),
            room: room.clone(),
            workspace_directory,
            workspace_key,
            workspace,
            room_directory: locked_directory(&room, &room_lock)?,
            room_key,
        };
        atomic_write(&id.binding_path(dir), &serde_json::to_vec_pretty(&binding)?)?;
        registry_lock.0.sync_all()?;
        id
    };
    // Publish the reservation first. On retry the same directory can finish installing the
    // marker without generating a second UUID or changing its frozen keys.
    if marker.is_none() {
        ensure!(
            directory == DirectoryId::of_path(&room)?,
            "room directory changed"
        );
        atomic_write(&room.join(MARKER), format!("{VERSION} {id}\n").as_bytes())?;
        room_lock.0.sync_all()?;
    }
    Ok((id, false))
}

/// Adopts a room whose folder was moved outside Roomia. The recorded folder must be gone (an
/// existing one is a copy or a reused path), discovery must verify `room` as the recorded
/// directory, and the activity entry must list no live job. Updates the identity binding to the
/// discovered location and moves the activity entry to its new key. Returns whether it adopted.
fn adopt_moved(dir: &Path, binding: &Binding, room: &Path) -> Result<bool> {
    if binding.room == room {
        return Ok(false);
    }
    match fs::symlink_metadata(&binding.room) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Ok(false),
    }
    // Discovery verifies the directory identity of both folders; a copy or a lost workspace
    // cannot be adopted.
    let candidates = Candidates {
        room: Some(room),
        workspace: None,
    };
    let Ok(location) = locate_in(dir, &binding.id, candidates) else {
        return Ok(false);
    };
    if location.room != room {
        return Ok(false);
    }
    let Some(registry) = dir.parent() else {
        return Ok(false);
    };
    if !crate::registry::activity_entry_movable(registry, binding, room)? {
        return Ok(false);
    }
    let adopted = Binding {
        room: location.room.clone(),
        workspace: location.workspace.clone(),
        room_key: location.room_key.clone(),
        workspace_key: location.workspace_key.clone(),
        room_directory: DirectoryId::of_path(&location.room)?,
        workspace_directory: DirectoryId::of_path(&location.workspace)?,
        ..binding.clone()
    };
    // Move the activity entry first, so a failure of the binding write leaves a state the next
    // enrollment can adopt again.
    crate::registry::move_activity_entry(registry, binding, &location.room)?;
    atomic_write(
        &binding.id.binding_path(dir),
        &serde_json::to_vec_pretty(&adopted)?,
    )?;
    Ok(true)
}

fn existing_reservation(dir: &Path, key: &str, room: &Path) -> Result<Option<Binding>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(RoomId::parse)
        else {
            continue;
        };
        if let Some(binding) = Binding::read(dir, &id)?
            && (binding.room == room
                || (binding.room_key == key
                    && crate::registry::key_owner(
                        dir.parent().context("identity store has no registry")?,
                        key,
                    )?
                    .is_none()))
        {
            return Ok(Some(binding));
        }
    }
    Ok(None)
}

fn keep_out_of_git(room: &Path) -> Result<()> {
    if !room.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(());
    }
    let checkout = git_command(room)
        .args(["rev-parse", "--is-inside-work-tree"])
        .env("LC_ALL", "C")
        .output()?;
    if !checkout.status.success() {
        // An empty .git directory, such as the sandbox's placeholder, is not a repository.
        ensure!(
            checkout.stderr.starts_with(b"fatal: not a git repository"),
            "could not identify the Git worktree for {MARKER}"
        );
        return Ok(());
    }
    if checkout.stdout != b"true\n" {
        return Ok(());
    }
    let tracked = git_command(room)
        .args(["ls-files", "-z", "--", MARKER])
        .output()?;
    ensure!(
        tracked.status.success(),
        "could not inspect Git tracking for {MARKER}"
    );
    ensure!(tracked.stdout.is_empty(), "Git already tracks {MARKER}");
    let ignored = || {
        git_command(room)
            .args(["check-ignore", "-q", "--", MARKER])
            .output()
            .map(|output| output.status)
    };
    if ignored()?.success() {
        return Ok(());
    }

    let output = git_command(room)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
            "--show-prefix",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "could not locate the Git exclude file"
    );
    let mut lines = output.stdout.split(|byte| *byte == b'\n');
    let exclude: &Path = &roomia_platform::fs::path_from_bytes(lines.next().unwrap_or_default());
    let prefix = lines.next().context("Git did not report the room prefix")?;
    ensure!(
        exclude.is_absolute() && lines.all(<[u8]>::is_empty) && !prefix.contains(&b'\r'),
        "could not write an exact Git exclude rule for {MARKER}"
    );
    let mut rule = vec![b'/'];
    for &byte in prefix {
        if matches!(byte, b'\\' | b'*' | b'?' | b'[' | b']' | b' ') {
            rule.push(b'\\');
        }
        rule.push(byte);
    }
    rule.extend_from_slice(MARKER.as_bytes());

    fs::create_dir_all(exclude.parent().context("Git exclude file has no parent")?)?;
    match fs::symlink_metadata(exclude) {
        Ok(metadata) => ensure!(metadata.is_file(), "Git exclude must be a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(exclude)?;
    file.lock_file()?;
    let mut file = UnlockOnDrop(file);
    let mut existing = Vec::new();
    file.0.read_to_end(&mut existing)?;
    if !existing
        .split(|byte| *byte == b'\n')
        .any(|line| line == rule)
    {
        if !existing.is_empty() && !existing.ends_with(b"\n") {
            file.0.write_all(b"\n")?;
        }
        rule.push(b'\n');
        file.0.write_all(&rule)?;
        file.0.sync_all()?;
    }
    ensure!(ignored()?.success(), "Git would track {MARKER}");
    Ok(())
}

const WORK_FILE_RULES: [&str; 2] = ["deliverables/", ".roomia/"];

/// Adds roomia's own work folders to the repository's `info/exclude` (never `.gitignore`).
fn keep_work_files_out_of_git(room: &Path) -> Result<()> {
    if !room.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(());
    }
    let output = git_command(room)
        .args([
            "rev-parse",
            "--is-inside-work-tree",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ])
        .env("LC_ALL", "C")
        .output()?;
    if !output.status.success() {
        return Ok(());
    }
    let mut lines = output.stdout.split(|byte| *byte == b'\n');
    if lines.next() != Some(b"true") {
        return Ok(());
    }
    let exclude = roomia_platform::fs::path_from_bytes(lines.next().unwrap_or_default());
    ensure!(exclude.is_absolute(), "Git reported no exclude file");
    add_exclude_lines(&exclude, &WORK_FILE_RULES)
}

fn add_exclude_lines(exclude: &Path, rules: &[&str]) -> Result<()> {
    fs::create_dir_all(exclude.parent().context("Git exclude file has no parent")?)?;
    match fs::symlink_metadata(exclude) {
        Ok(metadata) => ensure!(metadata.is_file(), "Git exclude must be a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(exclude)?;
    file.lock_file()?;
    let mut file = UnlockOnDrop(file);
    let mut existing = Vec::new();
    file.0.read_to_end(&mut existing)?;
    let mut addition = Vec::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        addition.push(b'\n');
    }
    let mut changed = false;
    for rule in rules {
        if !existing
            .split(|byte| *byte == b'\n')
            .any(|line| line == rule.as_bytes())
        {
            addition.extend_from_slice(rule.as_bytes());
            addition.push(b'\n');
            changed = true;
        }
    }
    if changed {
        file.0.write_all(&addition)?;
        file.0.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    #[cfg(target_os = "linux")]
    fn a_new_anonymous_device_number_is_the_same_directory() {
        let id = |device, inode| super::DirectoryId { device, inode };
        assert_eq!(id(50, 7), id(49, 7));
        assert_ne!(id(50, 7), id(49, 8));
        // Device 8:1 is a disk partition.
        assert_ne!(id(0x801, 7), id(0x802, 7));
        assert_ne!(id(0x801, 7), id(49, 7));
    }
    use super::*;

    fn exclude_lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn work_file_rules_are_added_to_a_missing_exclude() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exclude = dir.path().join("info/exclude");
        add_exclude_lines(&exclude, &WORK_FILE_RULES)?;
        assert_eq!(exclude_lines(&exclude), ["deliverables/", ".roomia/"]);
        Ok(())
    }

    #[test]
    fn work_file_rules_are_not_duplicated() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exclude = dir.path().join("info/exclude");
        add_exclude_lines(&exclude, &WORK_FILE_RULES)?;
        add_exclude_lines(&exclude, &WORK_FILE_RULES)?;
        assert_eq!(exclude_lines(&exclude), ["deliverables/", ".roomia/"]);
        Ok(())
    }

    #[test]
    fn work_file_rules_keep_existing_lines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exclude = dir.path().join("exclude");
        fs::write(&exclude, "# mine\n*.log\n.roomia/")?;
        add_exclude_lines(&exclude, &WORK_FILE_RULES)?;
        assert_eq!(
            exclude_lines(&exclude),
            ["# mine", "*.log", ".roomia/", "deliverables/"]
        );
        Ok(())
    }

    #[test]
    fn json_room_ids_must_be_valid_uuids() {
        assert!(serde_json::from_str::<RoomId>(r#""../other""#).is_err());
    }

    fn legacy_room(path: &Path) -> Result<()> {
        fs::create_dir_all(path)?;
        fs::write(path.join("sessions.json"), "{}\n")?;
        Ok(())
    }

    fn git(path: &Path, args: &[&str]) -> Result<std::process::Output> {
        let output = git_command(path).args(args).output()?;
        ensure!(output.status.success(), "Git {args:?}: {:?}", output.stderr);
        Ok(output)
    }

    #[test]
    fn enrolling_a_legacy_room_freezes_both_keys_and_open_is_read_only() -> Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        let room = project.join(".roomia");
        let dir = root.path().join("by-id");
        legacy_room(&room)?;
        fs::write(room.join("room.toml"), "[workspace]\npath = '.'\n")?;
        assert!(Room::open(&room)?.id()?.is_none());
        assert!(!dir.exists());

        let id = enroll_in(&room, &dir)?;
        let binding = Binding::read(&dir, &id)?.unwrap();
        assert_eq!(binding.room, roomia_platform::fs::canonicalize(&room)?);
        assert_eq!(
            binding.workspace,
            roomia_platform::fs::canonicalize(&project)?
        );
        assert_eq!(binding.room_key, state::path_digest(&binding.room));
        assert_eq!(
            binding.workspace_key,
            state::path_digest(&binding.workspace)
        );
        assert_eq!(Room::open(&room)?.id()?, Some(id.clone()));

        fs::write(room.join("room.toml"), "[workspace]\npath = '.roomia'\n")?;
        assert_eq!(enroll_in(&room, &dir)?, id);
        assert_eq!(
            Binding::read(&dir, &id)?.unwrap().workspace_key,
            binding.workspace_key
        );
        let other = project.join("room");
        legacy_room(&other)?;
        fs::write(other.join("room.toml"), "workspace = '..'\n")?;
        let other_id = enroll_in(&other, &dir)?;
        assert_ne!(other_id, id);
        assert_eq!(
            Binding::read(&dir, &other_id)?.unwrap().workspace_key,
            binding.workspace_key
        );
        Ok(())
    }

    #[test]
    fn concurrent_enrollment_and_a_missing_marker_use_the_same_reservation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let room = root.path().join("room");
        let dir = root.path().join("by-id");
        legacy_room(&room)?;
        let id = std::thread::scope(|scope| -> Result<_> {
            let first = scope.spawn(|| enroll_in(&room, &dir));
            let second = scope.spawn(|| enroll_in(&room, &dir));
            let id = first.join().unwrap()?;
            assert_eq!(second.join().unwrap()?, id);
            Ok(id)
        })?;
        let path = id.binding_path(&dir);
        let original = fs::read(&path)?;
        fs::remove_file(room.join(MARKER))?;
        assert_eq!(enroll_in(&room, &dir)?, id);
        assert_eq!(fs::read(path)?, original);
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn aliases_enroll_but_copies_and_path_reuse_cannot_claim_the_keys() -> Result<()> {
        let root = tempfile::tempdir()?;
        let original = root.path().join("original");
        let alias = root.path().join("alias");
        let copy = root.path().join("copy");
        let moved = root.path().join("moved");
        let dir = root.path().join("by-id");
        legacy_room(&original)?;
        legacy_room(&copy)?;
        std::os::unix::fs::symlink(&original, &alias)?;
        let id = enroll_in(&original, &dir)?;
        assert_eq!(enroll_in(&alias, &dir)?, id);
        fs::copy(original.join(MARKER), copy.join(MARKER))?;
        assert!(enroll_in(&copy, &dir).unwrap_err().is::<Conflict>());
        fs::rename(&original, &moved)?;
        assert!(enroll_in(&copy, &dir).unwrap_err().is::<Conflict>());
        legacy_room(&original)?;
        assert!(enroll_in(&original, &dir).unwrap_err().is::<Conflict>());
        assert!(!original.join(MARKER).exists());
        fs::copy(moved.join(MARKER), original.join(MARKER))?;
        assert!(enroll_in(&original, &dir).unwrap_err().is::<Conflict>());
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_bad_or_symlinked_marker_is_never_overwritten() -> Result<()> {
        let root = tempfile::tempdir()?;
        let room = root.path().join("room");
        let dir = root.path().join("by-id");
        legacy_room(&room)?;
        let marker = room.join(MARKER);
        fs::write(&marker, "99 future data\n")?;
        assert!(enroll_in(&room, &dir).is_err());
        assert_eq!(fs::read_to_string(&marker)?, "99 future data\n");
        assert!(Room::open(&room).is_ok());
        fs::rename(&marker, marker.with_extension("old"))?;
        std::os::unix::fs::symlink(marker.with_extension("old"), &marker)?;
        assert!(enroll_in(&room, &dir).is_err());
        assert!(marker.is_symlink());
        assert!(!dir.exists());
        Ok(())
    }

    #[test]
    fn initialization_keeps_the_marker_out_of_git_with_an_exact_local_rule() -> Result<()> {
        let root = tempfile::tempdir()?;
        git(root.path(), &["init", "-q"])?;
        let room = Room::init(root.path().join("room [one]"))?;
        let id = room.id()?.unwrap();
        assert_eq!(room.enroll()?, id);
        assert_eq!(room.in_worktree(root.path()).id()?, Some(id));
        assert!(!root.path().join(".gitignore").exists());
        git(root.path(), &["check-ignore", "-q", "room [one]/room-id"])?;
        fs::write(root.path().join(MARKER), "ordinary project file")?;
        git(root.path(), &["add", "-A"])?;
        assert_eq!(
            git(root.path(), &["ls-files", "--", MARKER])?.stdout,
            b"room-id\n"
        );
        assert!(
            git(root.path(), &["ls-files", "--", "room [one]/room-id"])?
                .stdout
                .is_empty()
        );
        Ok(())
    }
}
