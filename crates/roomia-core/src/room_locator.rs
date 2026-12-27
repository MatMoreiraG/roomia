//! Read-only discovery for enrolled rooms. A changed path is evidence for a repair transaction.

mod path_config;
pub use path_config::{ConfigEdit, ConfigRebase, prepare_config_rebase};

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) mod journal;
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
#[doc(hidden)]
pub use journal::{
    RenameOutcome, RenameParticipant, recover_rename, recover_rename_with, rename, rename_with,
};

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

use crate::{
    registry,
    room::Room,
    room_identity::{Binding, DirectoryId, RoomId, read_marker},
};

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
use crate::state;

/// Resolve the lease namespace independently of the room using it. Current and legacy
/// rooms must agree on the key, including when the original path has been reused.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn workspace_key(base: &Path, root: &Path, directory: &DirectoryId) -> Result<String> {
    journal::check_workspace_pending(base, root)?;
    let key = workspace_key_unfenced(base, root, directory)?;
    journal::check_workspace_key_pending(base, &key)?;
    journal::check_workspace_pending(base, root)?;
    Ok(key)
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn workspace_key_unfenced(base: &Path, root: &Path, directory: &DirectoryId) -> Result<String> {
    let slots: WorkspaceSlots = state::read_json(&workspace_slots_path(base))?;
    let legacy = state::path_digest(root);
    let Some(slot) = slots.get(root) else {
        return Ok(legacy);
    };
    if let Some(owner) = &slot.active
        && &owner.directory == directory
    {
        anyhow::ensure!(
            owner.key.len() == 64 && owner.key.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid workspace storage key for {}",
            root.display()
        );
        return Ok(owner.key.clone());
    }
    if slot.retired {
        return directory.saved_digest(
            |directory| {
                Ok(state::digest(&serde_json::to_vec(&(
                    "replacement workspace",
                    &legacy,
                    directory,
                ))?))
            },
            |key| workspace_key_stored(base, key),
        );
    }
    Ok(legacy)
}

/// Whether any lease, ledger, queue, rename marker or integration checkout uses `key`.
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn workspace_key_stored(base: &Path, key: &str) -> Result<bool> {
    for name in [
        format!("workspaces/{key}.lock"),
        format!("workspaces/{key}.json"),
        format!("workspaces/{key}.queue"),
        format!("renames/by-workspace/{key}"),
        format!("worktrees/{key}.integration"),
    ] {
        if base.join(name).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
type WorkspaceSlots = std::collections::BTreeMap<PathBuf, WorkspaceSlot>;

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceSlot {
    retired: bool,
    active: Option<WorkspaceOwner>,
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceOwner {
    directory: DirectoryId,
    key: String,
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
fn workspace_slots_path(base: &Path) -> PathBuf {
    base.join("workspaces/bindings.json")
}

/// Maximum number of immediate children inspected per search parent, including non-directories.
pub const MAX_SIBLINGS: usize = 256;

/// Optional paths supplied by a caller that knows where one or both directories went.
#[derive(Clone, Copy, Debug, Default)]
pub struct Candidates<'a> {
    pub room: Option<&'a Path>,
    pub workspace: Option<&'a Path>,
}

/// The recorded and observed canonical paths, with the original storage keys. Reverify both
/// directories when preparing a repair. The filesystem can change after discovery returns.
#[derive(Debug, PartialEq, Eq)]
pub struct RoomLocation {
    pub id: RoomId,
    pub recorded_room: PathBuf,
    pub recorded_workspace: PathBuf,
    pub room: PathBuf,
    pub workspace: PathBuf,
    pub room_key: String,
    pub workspace_key: String,
}

impl RoomLocation {
    pub fn moved(&self) -> bool {
        self.room != self.recorded_room || self.workspace != self.recorded_workspace
    }

    pub(crate) fn remap_path(&self, path: &Path) -> PathBuf {
        let mut roots = [
            (&self.recorded_room, &self.room),
            (&self.recorded_workspace, &self.workspace),
        ];
        // The nested locator takes precedence, including when only its enclosing directory moved.
        if self.recorded_workspace.starts_with(&self.recorded_room) {
            roots.swap(0, 1);
        }
        for (old, new) in roots {
            if let Ok(relative) = path.strip_prefix(old) {
                return new.join(relative);
            }
        }
        path.to_owned()
    }

    /// Resolve a path in the proposed layout, using the source tree during a managed preflight.
    pub(crate) fn resolve_proposed(&self, path: &Path, before_move: bool) -> io::Result<PathBuf> {
        if before_move {
            if let Ok(relative) = path.strip_prefix(&self.workspace) {
                return roomia_platform::fs::canonicalize(self.recorded_workspace.join(relative))
                    .map(|canonical| self.remap_path(&canonical));
            }
            if path.starts_with(&self.recorded_workspace) {
                return Err(io::ErrorKind::NotFound.into());
            }
        }
        roomia_platform::fs::canonicalize(path)
    }

    pub(crate) fn proposed_entry(&self, path: &Path, before_move: bool) -> PathBuf {
        if before_move && let Ok(relative) = path.strip_prefix(&self.workspace) {
            return self.recorded_workspace.join(relative);
        }
        path.to_owned()
    }
}

/// Locate an enrolled room and workspace by the directory identities recorded at enrollment.
/// The room must also carry its UUID marker. A supplied path is verified even when the recorded
/// path still exists. Automatic discovery checks the recorded paths first and then searches
/// immediate siblings, including the recorded room subpath inside a moved workspace.
pub fn locate(id: &RoomId, candidates: Candidates<'_>) -> Result<RoomLocation> {
    locate_in(&registry::identity_directory()?, id, candidates)
}

/// Resolve the published project backing a job checkout. Legacy rooms still use their configured
/// workspace. An enrolled checkout must use the verified binding and respect its journal fence.
pub(crate) fn checkout_project(room: &Room) -> Result<PathBuf> {
    let workspace = roomia_platform::fs::canonicalize(room.workspace())?;
    let Some(id) = room.id()? else {
        return Ok(workspace);
    };
    let location = locate(
        &id,
        Candidates {
            room: Some(room.path()),
            workspace: Some(&workspace),
        },
    )?;
    anyhow::ensure!(!location.moved(), "room {id} requires rename repair");
    Ok(location.workspace)
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
pub(crate) fn check_pending(id: &RoomId) -> Result<()> {
    if let Ok(directory) = registry::identity_directory() {
        journal::check_pending(&directory, id)?;
    }
    Ok(())
}

pub(crate) fn locate_in(
    dir: &Path,
    id: &RoomId,
    candidates: Candidates<'_>,
) -> Result<RoomLocation> {
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    journal::check_pending(dir, id)?;
    let binding =
        Binding::read(dir, id)?.with_context(|| format!("room {id} is not registered"))?;
    let workspace = match candidates.workspace {
        Some(path) => Some(workspace_at(path, &binding, true)?.with_context(|| {
            format!(
                "{} is not the registered workspace for {id}",
                path.display()
            )
        })?),
        None => workspace_at(&binding.workspace, &binding, true)?,
    };
    let room = match candidates.room {
        Some(path) => room_at(path, &binding, RoomProbe::Supplied)?
            .with_context(|| format!("{} is not the registered room {id}", path.display()))?,
        None => discover_room(&binding, workspace.as_deref())?,
    };
    let workspace = match workspace {
        Some(path) => path,
        None => discover_workspace(&binding, &room)?,
    };
    #[cfg(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ))]
    {
        journal::check_pending(dir, id)?;
        anyhow::ensure!(
            Binding::read(dir, id)?.as_ref() == Some(&binding),
            "room {id} binding changed during discovery"
        );
    }
    Ok(RoomLocation {
        id: binding.id,
        recorded_room: binding.room,
        recorded_workspace: binding.workspace,
        room,
        workspace,
        room_key: binding.room_key,
        workspace_key: binding.workspace_key,
    })
}

fn discover_room(binding: &Binding, workspace: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = room_at(&binding.room, binding, RoomProbe::Recorded)? {
        return Ok(path);
    }
    let probe = |path: &Path| room_at(path, binding, RoomProbe::Scanned);
    if let Ok(relative) = binding.room.strip_prefix(&binding.workspace)
        && !relative.as_os_str().is_empty()
    {
        if let Some(workspace) = workspace {
            if workspace != binding.workspace
                && let Some(path) = probe(&workspace.join(relative))?
            {
                return Ok(path);
            }
        } else if let Some(path) = scan_siblings(&binding.workspace, relative, probe)? {
            return Ok(path);
        }
    }
    scan_siblings(&binding.room, Path::new(""), probe)?.with_context(|| {
        format!(
            "room {} was not found near {}; supply its new directory",
            binding.id,
            binding.room.display()
        )
    })
}

fn discover_workspace(binding: &Binding, room: &Path) -> Result<PathBuf> {
    // When one directory was nested inside the other, try their recorded relationship first.
    // This also covers a standalone room that is its own workspace.
    let related = if let Ok(relative) = binding.workspace.strip_prefix(&binding.room) {
        Some(room.join(relative))
    } else if let Ok(relative) = binding.room.strip_prefix(&binding.workspace) {
        room.ends_with(relative)
            .then(|| room.ancestors().nth(relative.components().count()))
            .flatten()
            .map(Path::to_path_buf)
    } else {
        None
    };
    let probe = |path: &Path| workspace_at(path, binding, false);
    if let Some(related) = related
        && let Some(path) = probe(&related)?
    {
        return Ok(path);
    }
    scan_siblings(&binding.workspace, Path::new(""), probe)?.with_context(|| {
        format!(
            "workspace for room {} was not found near {}; supply its new directory",
            binding.id,
            binding.workspace.display()
        )
    })
}

fn scan_siblings(
    recorded: &Path,
    relative: &Path,
    probe: impl Fn(&Path) -> Result<Option<PathBuf>>,
) -> Result<Option<PathBuf>> {
    let Some(parent) = recorded.parent() else {
        return Ok(None);
    };
    if canonical_path(parent)?.is_none_or(|canonical| canonical != parent) {
        return Ok(None);
    }
    let mut found = None;
    for (index, entry) in fs::read_dir(parent)?.enumerate() {
        if index == MAX_SIBLINGS {
            bail!(
                "room discovery exceeded {MAX_SIBLINGS} entries in {}; supply the new directory",
                parent.display()
            );
        }
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(path) = probe(&entry.path().join(relative))?
        {
            if found.is_some() {
                bail!("multiple matching directories in {}", parent.display());
            }
            found = Some(path);
        }
    }
    Ok(found)
}

#[derive(Clone, Copy)]
enum RoomProbe {
    Recorded,
    Supplied,
    Scanned,
}

fn room_at(path: &Path, binding: &Binding, probe: RoomProbe) -> Result<Option<PathBuf>> {
    let Some((path, directory)) = directory_at(path, !matches!(probe, RoomProbe::Scanned))? else {
        return Ok(None);
    };
    if directory != binding.room_directory {
        if !matches!(probe, RoomProbe::Recorded)
            && read_marker(&path).ok().flatten().as_ref() == Some(&binding.id)
        {
            bail!(
                "{} carries a copy of room marker {}",
                path.display(),
                binding.id
            );
        }
        return Ok(None);
    }
    Ok(
        (read_marker(&path)?.as_ref() == Some(&binding.id) && Room::is_initialized(&path))
            .then_some(path),
    )
}

fn workspace_at(path: &Path, binding: &Binding, follow_alias: bool) -> Result<Option<PathBuf>> {
    Ok(directory_at(path, follow_alias)?
        .and_then(|(path, directory)| (directory == binding.workspace_directory).then_some(path)))
}

pub(crate) fn directory_at(
    path: &Path,
    follow_alias: bool,
) -> Result<Option<(PathBuf, DirectoryId)>> {
    let Some(canonical) = canonical_path(path)? else {
        return Ok(None);
    };
    if !follow_alias && canonical != path {
        return Ok(None);
    }
    match fs::symlink_metadata(&canonical) {
        Ok(metadata) if metadata.is_dir() => Ok(Some((
            canonical.clone(),
            DirectoryId::of_link_path(&canonical)?,
        ))),
        Ok(_) => Ok(None),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

fn canonical_path(path: &Path) -> Result<Option<PathBuf>> {
    match roomia_platform::fs::canonicalize(path) {
        Ok(path) => Ok(Some(path)),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("resolve {}", path.display())),
    }
}

fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn a_replacement_workspace_key_survives_a_new_anonymous_device_number() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = Path::new("/project");
        fs::create_dir(base.path().join("workspaces"))?;
        fs::write(
            workspace_slots_path(base.path()),
            r#"{"/project":{"retired":true,"active":null}}"#,
        )?;
        let on = |device: u64| -> Result<DirectoryId> {
            Ok(serde_json::from_value(
                serde_json::json!({ "device": device, "inode": 7 }),
            )?)
        };
        let key = |device| workspace_key_unfenced(base.path(), root, &on(device)?);
        assert_eq!(key(49)?, key(50)?);

        // A key saved with the device number in it, by an earlier version.
        let saved = crate::state::digest(&serde_json::to_vec(&(
            "replacement workspace",
            crate::state::path_digest(root),
            on(49)?,
        ))?);
        fs::write(base.path().join(format!("workspaces/{saved}.lock")), "")?;
        assert_eq!(key(49)?, saved);
        assert_eq!(key(50)?, saved);
        Ok(())
    }

    #[test]
    fn discovers_nested_and_standalone_moves_without_changing_bindings() -> Result<()> {
        for (subpath, separate_workspace) in [(".roomia", true), ("room", true), ("", false)] {
            let root = crate::canonical_tempdir()?;
            let project = root.path().join("project");
            fs::create_dir(&project)?;
            let old_room = project.join(subpath);
            let room = Room::init_with_workspace(
                &old_room,
                separate_workspace.then_some(project.as_path()),
            )?;
            let id = room.enroll()?;
            let dir = registry::identity_directory()?;
            let binding = dir.join(format!("{id}.json"));
            let before = fs::read(&binding)?;
            let original = locate(&id, Candidates::default())?;
            assert!(!original.moved());

            let moved = root.path().join("renamed");
            fs::rename(&project, &moved)?;
            let found = locate(&id, Candidates::default())?;
            assert!(found.moved());
            assert_eq!(found.room, moved.join(subpath));
            assert_eq!(found.workspace, moved);
            assert_eq!(found.recorded_room, old_room);
            assert_eq!(found.recorded_workspace, project);
            assert_eq!(found.room_key, original.room_key);
            assert_eq!(found.workspace_key, original.workspace_key);
            assert_eq!(fs::read(binding)?, before);
        }
        Ok(())
    }

    #[test]
    fn detached_workspace_and_room_can_move_independently() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let project = root.path().join("project");
        fs::create_dir(&project)?;
        let room = Room::init_with_workspace(root.path().join("room"), Some(&project))?;
        let id = room.enroll()?;
        let moved = root.path().join("moved");
        fs::rename(&project, &moved)?;
        // A replacement still satisfies the old room.toml path, but fails the inode check.
        fs::create_dir(&project)?;
        let found = locate(&id, Candidates::default())?;
        assert_eq!(found.room, room.path());
        assert_eq!(found.workspace, moved);
        let new_room = root.path().join("new-room");
        fs::rename(room.path(), &new_room)?;
        let found = locate(&id, Candidates::default())?;
        assert_eq!(found.room, new_room);
        assert_eq!(found.workspace, moved);
        Ok(())
    }

    #[test]
    fn distinguishes_old_name_reuse_from_a_duplicate_marker() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let project = root.path().join("project");
        fs::create_dir(&project)?;
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project))?;
        let id = room.enroll()?;
        let new_room = project.join("new-room");
        fs::rename(room.path(), &new_room)?;
        fs::create_dir(room.path())?;
        fs::write(room.path().join("sessions.json"), "{}")?;
        let found = locate(&id, Candidates::default())?;
        assert_eq!(found.room, new_room);
        assert_eq!(found.workspace, project);

        fs::copy(new_room.join("room-id"), room.path().join("room-id"))?;
        let error = locate(&id, Candidates::default()).unwrap_err();
        assert!(error.to_string().contains("carries a copy of room marker"));
        let error = locate(
            &id,
            Candidates {
                room: Some(room.path()),
                workspace: None,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("carries a copy of room marker"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn supplied_alias_relinks_a_cross_parent_move() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let project = root.path().join("project");
        fs::create_dir(&project)?;
        let room = Room::init_with_workspace(project.join("nested/.roomia"), Some(&project))?;
        let id = room.enroll()?;
        let alias = root.path().join("alias");
        symlink(room.path(), &alias)?;
        let candidates = Candidates {
            room: Some(&alias),
            workspace: None,
        };
        assert!(!locate(&id, candidates)?.moved());

        let elsewhere = root.path().join("elsewhere");
        fs::create_dir(&elsewhere)?;
        let moved = elsewhere.join("project");
        fs::rename(&project, &moved)?;
        symlink(&moved, root.path().join("project-alias"))?;
        assert!(!alias.exists());
        let error = locate(&id, Candidates::default()).unwrap_err();
        assert!(error.to_string().contains("was not found near"));
        fs::remove_file(&alias)?;
        let new_room = moved.join("nested/.roomia");
        symlink(&new_room, &alias)?;
        for candidates in [
            candidates,
            Candidates {
                room: None,
                workspace: Some(&moved),
            },
        ] {
            let found = locate(&id, candidates)?;
            assert_eq!(found.room, new_room);
            assert_eq!(found.workspace, moved);
        }
        Ok(())
    }

    #[test]
    fn search_above_the_bound_requires_a_candidate_even_if_a_match_exists() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let room = Room::init(root.path().join("room"))?;
        let id = room.enroll()?;
        for n in 0..MAX_SIBLINGS {
            fs::write(root.path().join(format!("other-{n}")), "")?;
        }
        assert!(!locate(&id, Candidates::default())?.moved());
        let moved = root.path().join("renamed");
        fs::rename(room.path(), &moved)?;
        let error = locate(&id, Candidates::default()).unwrap_err();
        assert!(error.to_string().contains("exceeded 256 entries"));
        let found = locate(
            &id,
            Candidates {
                room: Some(&moved),
                workspace: None,
            },
        )?;
        assert_eq!(found.room, moved);
        assert_eq!(found.workspace, moved);
        Ok(())
    }
}
