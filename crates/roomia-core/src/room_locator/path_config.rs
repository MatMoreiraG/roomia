//! Prepare config edits from an observed move. The rename journal will apply them after fencing.

use std::{fs, io, path::Path};

use anyhow::{Context, Result, ensure};

use super::{Candidates, RoomLocation, locate};
use crate::{room, room_identity::RoomId, route};

/// The full file contents before and after a planned edit. The journal must compare the current
/// contents before replacing the file or accepting it as already applied.
pub struct ConfigEdit {
    pub before: String,
    pub after: String,
}

/// Config edits for a verified move. A missing edit means the file needs no replacement.
pub struct ConfigRebase {
    pub location: RoomLocation,
    pub room_toml: Option<ConfigEdit>,
    pub routing_toml: Option<ConfigEdit>,
}

/// Locate an enrolled room and prepare its config edits. Returns `None` when neither directory
/// moved. This is read-only. Reverify the location and preimages under the journal's guards
/// before applying edits.
pub fn prepare_config_rebase(
    id: &RoomId,
    candidates: Candidates<'_>,
) -> Result<Option<ConfigRebase>> {
    let location = locate(id, candidates)?;
    if !location.moved() {
        return Ok(None);
    }
    let room_toml = prepare_edit(&location.room, "room.toml", |text| {
        room::rebase_workspace_config(text, &location, false)
    })?;
    let routing_toml = prepare_edit(&location.room, "routing.toml", |text| {
        route::rebase_config_dirs(text, &location, false)
    })?;
    let verified = locate(
        id,
        Candidates {
            room: Some(&location.room),
            workspace: Some(&location.workspace),
        },
    )?;
    ensure!(
        verified == location,
        "room location changed while preparing config edits"
    );
    Ok(Some(ConfigRebase {
        location,
        room_toml,
        routing_toml,
    }))
}

pub(super) fn prepare_edit(
    room: &Path,
    name: &str,
    rebase: impl FnOnce(&str) -> Result<Option<String>>,
) -> Result<Option<ConfigEdit>> {
    let path = room.join(name);
    let before = match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "{} must be a regular file",
                path.display()
            );
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let after = rebase(&before).with_context(|| format!("rebasing {}", path.display()))?;
    Ok(after.map(|after| ConfigEdit { before, after }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{room::Room, route::Settings};

    #[test]
    fn prepares_only_changed_path_fields_for_a_moved_project() -> Result<()> {
        let root = crate::canonical_tempdir()?;
        let old = root.path().join("old");
        let new = root.path().join("new");
        fs::create_dir_all(old.join("account"))?;
        fs::create_dir_all(old.join(".roomia/local-account"))?;
        let room = Room::init_with_workspace(old.join(".roomia"), Some(&old))?;
        let id = room.enroll()?;
        let room_text = format!(
            "workspace = '{}' # project\n[room]\nchairs = 2\n",
            old.display()
        );
        let routing = format!(
            "[build]\nadapter = 'opencode'\nconfig_dir = '{}/account' # account\nlabel = 'build'\n[local-build]\nadapter = 'opencode'\nconfig_dir = 'local-account'\n",
            old.display(),
        );
        fs::write(room.path().join("room.toml"), &room_text)?;
        fs::write(room.path().join("routing.toml"), &routing)?;
        assert!(prepare_config_rebase(&id, Candidates::default())?.is_none());
        fs::rename(old, &new)?;

        let plan = prepare_config_rebase(&id, Candidates::default())?.unwrap();
        let room_edit = plan.room_toml.unwrap();
        let route_edit = plan.routing_toml.unwrap();
        assert_eq!(room_edit.before, room_text);
        assert_eq!(route_edit.before, routing);
        assert!(room_edit.after.contains("# project\n[room]\nchairs = 2"));
        assert!(route_edit.after.contains("# account\nlabel = 'build'"));
        assert!(route_edit.after.contains("config_dir = 'local-account'"));
        assert_eq!(
            fs::read_to_string(plan.location.room.join("room.toml"))?,
            room_text
        );
        assert_eq!(
            fs::read_to_string(plan.location.room.join("routing.toml"))?,
            routing
        );
        fs::write(plan.location.room.join("room.toml"), &room_edit.after)?;
        fs::write(plan.location.room.join("routing.toml"), &route_edit.after)?;
        let opened = Room::open(&plan.location.room)?;
        assert_eq!(opened.workspace(), new);
        let settings = Settings::load(opened.path())?;
        assert_eq!(
            settings.config_dir("build"),
            Some(new.join("account").as_path())
        );
        assert_eq!(
            settings.config_dir("local-build"),
            Some(opened.path().join("local-account").as_path())
        );
        Ok(())
    }

    #[test]
    fn keeps_relative_external_targets_when_the_room_moves_alone() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = root.path().join("workspace");
        let account = root.path().join("account");
        let parent = root.path().join("elsewhere");
        for path in [&workspace, &account, &parent] {
            fs::create_dir(path)?;
        }
        let room = Room::init_with_workspace(root.path().join("room"), Some(&workspace))?;
        let id = room.enroll()?;
        fs::write(
            room.path().join("room.toml"),
            "workspace = { path = '../workspace' } # config\n",
        )?;
        fs::write(
            room.path().join("routing.toml"),
            "build = { adapter = 'opencode', config_dir = '../account' } # login\n",
        )?;
        let new_room = parent.join("room");
        fs::rename(room.path(), &new_room)?;
        let candidates = Candidates {
            room: Some(&new_room),
            workspace: None,
        };
        let plan = prepare_config_rebase(&id, candidates)?.unwrap();
        let room_edit = plan.room_toml.unwrap();
        let route_edit = plan.routing_toml.unwrap();
        assert!(room_edit.after.contains("../../workspace"));
        assert!(room_edit.after.contains("# config"));
        assert!(route_edit.after.contains("../../account"));
        assert!(route_edit.after.contains("# login"));

        fs::write(new_room.join("room.toml"), "workspace = '.'\n")?;
        let error = prepare_config_rebase(&id, candidates)
            .err()
            .context("expected workspace conflict")?;
        assert!(format!("{error:#}").contains("no longer points to the verified workspace"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_that_could_retarget_a_moved_account() -> Result<()> {
        let root = tempfile::tempdir()?;
        let room = Room::init(root.path().join("old"))?;
        let id = room.enroll()?;
        let account = root.path().join("account");
        fs::create_dir(&account)?;
        std::os::unix::fs::symlink(&account, room.path().join("link"))?;
        fs::write(
            room.path().join("routing.toml"),
            "[build]\nadapter = 'opencode'\nconfig_dir = 'link'\n",
        )?;
        fs::rename(room.path(), root.path().join("new"))?;
        let error = prepare_config_rebase(&id, Candidates::default())
            .err()
            .context("expected symlink refusal")?;
        assert!(format!("{error:#}").contains("traverses a symlink in the moved path"));
        Ok(())
    }
}
