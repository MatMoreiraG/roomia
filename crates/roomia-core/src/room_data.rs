//! Removing a room's data: the path checks and removal steps that the app's Delete dialog and
//! `roomia rooms delete` share.
//!
//! Nothing here removes the project folder or any file of the project. Every folder step stays
//! strictly inside the room folder, and only when that folder lies apart from the project (the
//! usual `.roomia` inside it); a room folder that holds the project is refused. A link is removed,
//! never what it points to. Callers refuse a busy room before they call any of these.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

use crate::{room::Room, trust, workspace};

mod words {
    use roomia_i18n::t;

    pub fn jobs_partial(count: usize, error: &str) -> String {
        t(
            "room_actions.jobs_partial",
            "Job records and {count} kept checkout(s) removed. {error}",
        )
        .replace("{count}", &count.to_string())
        .replace("{error}", error)
    }
    pub fn could_not_resolve_project(path: &str, error: &str) -> String {
        t(
            "room_actions.could_not_resolve_project",
            "Could not resolve project folder {path}: {error}",
        )
        .replace("{path}", path)
        .replace("{error}", error)
    }
    pub fn room_or_project_moved() -> &'static str {
        t(
            "room_actions.room_or_project_moved",
            "The room or project moved. Relink the room before deleting its data.",
        )
    }
    pub fn room_holds_project(path: &str) -> String {
        t(
            "room_actions.room_holds_project",
            "The room folder {path} holds the project, so Roomia deletes nothing in it.",
        )
        .replace("{path}", path)
    }
    pub fn room_inside_project(path: &str) -> String {
        t(
            "room_actions.room_inside_project",
            "The room folder {path} is inside the project outside .roomia.",
        )
        .replace("{path}", path)
    }
    pub fn not_inside_room(path: &str) -> String {
        t(
            "room_actions.not_inside_room",
            "Refused to remove {path}: it is not inside the room folder.",
        )
        .replace("{path}", path)
    }
    pub fn could_not_resolve_path(path: &str, error: &str) -> String {
        t(
            "room_actions.could_not_resolve_path",
            "Could not resolve {path}: {error}",
        )
        .replace("{path}", path)
        .replace("{error}", error)
    }
    pub fn inside_project_or_room(path: &str) -> String {
        t(
            "room_actions.inside_project_or_room",
            "Refused to remove {path}: it is inside the project or the room.",
        )
        .replace("{path}", path)
    }
    pub fn room_folder_changed(path: &str) -> String {
        t(
            "room_actions.room_folder_changed",
            "Room folder changed at {path}.",
        )
        .replace("{path}", path)
    }
    pub fn removed_partial(names: &str, error: &str) -> String {
        t("room_actions.removed_partial", "Removed {names}. {error}")
            .replace("{names}", names)
            .replace("{error}", error)
    }
    pub fn could_not_remove(path: &str, error: &str) -> String {
        t(
            "room_actions.could_not_remove",
            "Could not remove {path}: {error}",
        )
        .replace("{path}", path)
        .replace("{error}", error)
    }
    pub fn could_not_read(path: &str, error: &str) -> String {
        t(
            "room_actions.could_not_read",
            "Could not read {path}: {error}",
        )
        .replace("{path}", path)
        .replace("{error}", error)
    }
    pub fn could_not_parse_room_toml(error: &str) -> String {
        t(
            "room_actions.could_not_parse_room_toml",
            "Could not parse room.toml: {error}",
        )
        .replace("{error}", error)
    }
}

/// The room folder entries that hold vault data.
const VAULT_ENTRIES: [&str; 3] = ["vault", "minutes.md", "deliverables"];

/// The settings files removed besides rewriting room.toml.
const SETTINGS_FILES: [&str; 4] = [
    "routing.toml",
    "profile-custom.toml",
    "profile-changes.jsonl",
    "costs.log",
];

fn text_of(error: anyhow::Error) -> String {
    format!("{error:#}")
}

/// The room's real project folder. Refused when it cannot be resolved, or when the room or the
/// project moved since it was recorded.
pub fn project_of(room: &Room) -> Result<PathBuf, String> {
    let workspace = room.workspace();
    let workspace = roomia_platform::fs::canonicalize(&workspace).map_err(|error| {
        words::could_not_resolve_project(&workspace.display().to_string(), &error.to_string())
    })?;
    if let Some(id) = room.id().map_err(text_of)? {
        let location = crate::room_locator::locate(
            &id,
            crate::room_locator::Candidates {
                room: Some(room.path()),
                workspace: Some(&workspace),
            },
        )
        .map_err(text_of)?;
        if location.moved() {
            return Err(words::room_or_project_moved().into());
        }
    }
    Ok(workspace)
}

/// Refuses `target` unless it is strictly inside the room folder, written without `..`, and the
/// room folder is outside the project or under its `.roomia`. Refuse a room that contains
/// the project, including when the room and project paths coincide.
fn check_in_room(room: &Path, project: &Path, target: &Path) -> Result<(), String> {
    if project.starts_with(room) {
        return Err(words::room_holds_project(&room.display().to_string()));
    }
    if room.starts_with(project) && !room.starts_with(project.join(".roomia")) {
        return Err(words::room_inside_project(&room.display().to_string()));
    }
    if target == room
        || !target.starts_with(room)
        || target
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(words::not_inside_room(&target.display().to_string()));
    }
    Ok(())
}

/// Refuses a state-folder path that is in, or holds, the project or the room.
fn check_outside_project(room: &Room, project: &Path, target: &Path) -> Result<(), String> {
    let actual = roomia_platform::fs::canonicalize(target).map_err(|error| {
        words::could_not_resolve_path(&target.display().to_string(), &error.to_string())
    })?;
    if actual != target
        || actual.starts_with(project)
        || actual.starts_with(room.path())
        || project.starts_with(&actual)
        || room.path().starts_with(&actual)
    {
        return Err(words::inside_project_or_room(&target.display().to_string()));
    }
    Ok(())
}

/// Whether `path` is still its own real path (no link swapped in on the way).
fn unchanged(path: &Path) -> bool {
    roomia_platform::fs::canonicalize(path).ok().as_deref() == Some(path)
}

/// Removes the named entries of the room folder that exist.
fn remove_in_room(room: &Room, project: &Path, names: &[&str]) -> Result<(), String> {
    if !unchanged(room.path()) {
        return Err(words::room_folder_changed(
            &room.path().display().to_string(),
        ));
    }
    let mut removed = Vec::new();
    for name in names {
        let target = room.path().join(name);
        match check_in_room(room.path(), project, &target).and_then(|()| remove_path(&target)) {
            Ok(true) => removed.push(*name),
            Ok(false) => {}
            Err(error) if removed.is_empty() => return Err(error),
            Err(error) => return Err(words::removed_partial(&removed.join(", "), &error)),
        }
    }
    Ok(())
}

/// Removes a file, a folder with its content, or a link (never what it points to). `false` when
/// there was nothing.
fn remove_path(target: &Path) -> Result<bool, String> {
    let failed = |error: io::Error| {
        words::could_not_remove(&target.display().to_string(), &error.to_string())
    };
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failed(error)),
    };
    if metadata.is_dir() {
        fs::remove_dir_all(target).map_err(failed)?;
    } else {
        fs::remove_file(target).map_err(failed)?;
    }
    Ok(true)
}

/// Removes `jobs/` and the kept job checkouts in the state folder. Returns how many checkouts
/// were removed.
pub fn remove_jobs(room: &Room, project: &Path) -> Result<usize, String> {
    let checkouts = workspace::job_checkout_dirs(room).map_err(text_of)?;
    remove_in_room(room, project, &["jobs"])?;
    for (removed, checkout) in checkouts.iter().enumerate() {
        check_outside_project(room, project, checkout)
            .and_then(|()| remove_path(checkout).map(|_| ()))
            .map_err(|error| words::jobs_partial(removed, &error))?;
    }
    Ok(checkouts.len())
}

/// Removes `vault/`, `minutes.md` and `deliverables/`.
pub fn remove_vault(room: &Room, project: &Path) -> Result<(), String> {
    remove_in_room(room, project, &VAULT_ENTRIES)
}

/// Settings back to defaults: room.toml keeps only where the project is (so the room stays bound
/// to it), the other settings files and the usage history go, and the project is no longer
/// trusted.
pub fn reset_settings(room: &Room, project: &Path) -> Result<(), String> {
    let config = room.path().join("room.toml");
    check_in_room(room.path(), project, &config)?;
    if !unchanged(room.path()) {
        return Err(words::room_folder_changed(
            &room.path().display().to_string(),
        ));
    }
    let kept = match fs::read_to_string(&config) {
        Ok(text) => workspace_only(&text)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(words::could_not_read(
                &config.display().to_string(),
                &error.to_string(),
            ));
        }
    };
    match kept {
        Some(text) => crate::room::atomic_write(&config, text.as_bytes()).map_err(text_of)?,
        None => {
            remove_path(&config)?;
        }
    }
    remove_in_room(room, project, &SETTINGS_FILES)?;
    if project.is_dir() {
        trust::set(project, false).map_err(text_of)?;
    }
    Ok(())
}

/// The room.toml text that keeps only the project setting (`workspace = "..."` or the `path`
/// of `[workspace]`), `None` when it has none.
fn workspace_only(text: &str) -> Result<Option<String>, String> {
    let document: toml_edit::DocumentMut =
        text.parse().map_err(|error: toml_edit::TomlError| {
            words::could_not_parse_room_toml(&error.to_string())
        })?;
    let mut kept = toml_edit::DocumentMut::new();
    match document.get("workspace") {
        Some(item) if item.is_table_like() => {
            if let Some(path) = item.as_table_like().and_then(|table| table.get("path")) {
                let mut table = toml_edit::Table::new();
                table.insert("path", path.clone());
                kept.insert("workspace", toml_edit::Item::Table(table));
            }
        }
        Some(item) => {
            kept.insert("workspace", item.clone());
        }
        None => {}
    }
    Ok((!kept.is_empty()).then(|| kept.to_string()))
}

/// The entries [`remove_jobs`] would remove, after the same refusals. Changes nothing in the
/// room or the project.
pub fn jobs_targets(room: &Room, project: &Path) -> Result<Vec<PathBuf>, String> {
    let checkouts = workspace::job_checkout_dirs(room).map_err(text_of)?;
    let mut targets = in_room_targets(room, project, &["jobs"])?;
    for checkout in checkouts {
        check_outside_project(room, project, &checkout)?;
        targets.push(checkout);
    }
    Ok(targets)
}

/// The entries [`remove_vault`] would remove, after the same refusals. Changes nothing.
pub fn vault_targets(room: &Room, project: &Path) -> Result<Vec<PathBuf>, String> {
    in_room_targets(room, project, &VAULT_ENTRIES)
}

/// The files [`reset_settings`] would rewrite (room.toml) or remove, after the same refusals.
/// Changes nothing. The trust record is not a file of the room and is not listed.
pub fn settings_targets(room: &Room, project: &Path) -> Result<Vec<PathBuf>, String> {
    let mut names = vec!["room.toml"];
    names.extend(SETTINGS_FILES);
    in_room_targets(room, project, &names)
}

/// The named entries of the room folder that exist, refused as [`remove_in_room`] refuses them.
fn in_room_targets(room: &Room, project: &Path, names: &[&str]) -> Result<Vec<PathBuf>, String> {
    if !unchanged(room.path()) {
        return Err(words::room_folder_changed(
            &room.path().display().to_string(),
        ));
    }
    let mut found = Vec::new();
    for name in names {
        let target = room.path().join(name);
        check_in_room(room.path(), project, &target)?;
        match fs::symlink_metadata(&target) {
            Ok(_) => found.push(target),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(words::could_not_read(
                    &target.display().to_string(),
                    &error.to_string(),
                ));
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_never_leave_the_room_folder_or_enter_a_room_that_holds_the_project() {
        let room = Path::new("/w/app/.roomia");
        let project = Path::new("/w/app");
        assert!(check_in_room(room, project, &room.join("jobs")).is_ok());
        assert!(check_in_room(room, project, room).is_err());
        assert!(check_in_room(room, project, &project.join("src")).is_err());
        assert!(check_in_room(room, project, &room.join("../src")).is_err());
        assert!(check_in_room(room, project, project).is_err());
        // A room that is its own project (or holds it) is refused whole.
        assert!(check_in_room(project, project, &project.join("jobs")).is_err());
        let legacy = project.join("room");
        assert!(check_in_room(&legacy, project, &legacy.join("jobs")).is_err());
        assert!(check_in_room(Path::new("/w"), project, Path::new("/w/jobs")).is_err());
        // A room kept outside its project is fine.
        let apart = Path::new("/rooms/app");
        assert!(check_in_room(apart, project, &apart.join("vault")).is_ok());
    }

    #[test]
    fn room_toml_keeps_only_the_project_setting() {
        let kept = workspace_only("workspace = \"..\"\n[room]\nchairs = 3\n").unwrap();
        assert_eq!(kept.as_deref().map(str::trim), Some("workspace = \"..\""));
        let kept = workspace_only("[workspace]\npath = \"..\"\nworktrees = false\n").unwrap();
        let kept = kept.unwrap();
        assert!(kept.contains("path = \"..\""), "{kept}");
        assert!(!kept.contains("worktrees"), "{kept}");
        assert_eq!(workspace_only("[room]\nchairs = 3\n").unwrap(), None);
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_checkout_path_in_or_holding_the_project_or_the_room_is_refused() {
        let temp = crate::canonical_tempdir().unwrap();
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let project = temp.path().join("project");
        write(&project.join("src/main.rs"), "code");
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project)).unwrap();
        for target in [
            project.clone(),
            project.join("src"),
            room.path().to_owned(),
            temp.path().to_owned(),
        ] {
            assert!(
                check_outside_project(&room, &project, &target).is_err(),
                "{}",
                target.display()
            );
        }
        let apart = temp.path().join("apart");
        fs::create_dir(&apart).unwrap();
        assert!(check_outside_project(&room, &project, &apart).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_room_is_never_followed() {
        use std::os::unix::fs::symlink;

        let temp = crate::canonical_tempdir().unwrap();
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let project = temp.path().join("project");
        write(&project.join("src/main.rs"), "code");
        let outside = temp.path().join("outside");
        write(&outside.join("keep.md"), "keep");
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project)).unwrap();

        // A checkout path that is a link is refused.
        let link = temp.path().join("link");
        symlink(&outside, &link).unwrap();
        assert!(check_outside_project(&room, &project, &link).is_err());

        // A link in the room goes; what it points to stays.
        let vault = room.path().join("vault");
        if vault.exists() {
            fs::remove_dir_all(&vault).unwrap();
        }
        symlink(&outside, &vault).unwrap();
        write(&room.path().join("deliverables/report.md"), "report");
        symlink(&project, room.path().join("deliverables/project")).unwrap();
        remove_vault(&room, &project).unwrap();
        assert!(fs::symlink_metadata(&vault).is_err());
        assert!(!room.path().join("deliverables").exists());
        assert!(outside.join("keep.md").is_file());
        assert!(project.join("src/main.rs").is_file());

        // A room folder swapped for a link after the room was opened is refused.
        fs::rename(room.path(), temp.path().join("moved")).unwrap();
        write(&outside.join("minutes.md"), "keep");
        write(&outside.join("routing.toml"), "keep");
        symlink(&outside, room.path()).unwrap();
        assert!(remove_vault(&room, &project).is_err());
        assert!(vault_targets(&room, &project).is_err());
        assert!(reset_settings(&room, &project).is_err());
        assert!(outside.join("minutes.md").is_file());
        assert!(outside.join("routing.toml").is_file());
    }
}
