//! The sidebar's room menu (right click on a room): Rename with the saved leader sessions, and
//! the Delete dialog's choices, presets and removal. The functions that touch the disk block; the
//! views run them on background threads. Hide is `settings::set_room_hidden`.
//!
//! Delete never removes the project folder or any file of the project. Every folder step stays
//! strictly inside the room folder, and only when that folder lies apart from the project (the
//! usual `.roomia` inside it); a room folder that holds the project is refused. The other steps go
//! through core's registry, trust, leader-history and job-checkout stores in the state folder.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Component, Path, PathBuf},
};

use roomia_core::{
    leaders,
    registry::{self, RoomPaths},
    room::Room,
    trust, workspace,
};

/// The dialog's strings, in one place (the app has no text table).
pub mod text {
    pub const MENU_RENAME: &str = "Rename";
    pub const MENU_HIDE: &str = "Hide";
    pub const MENU_DELETE: &str = "Delete";
    pub const RENAME_TITLE: &str = "Rename room";
    pub const RENAME_HINT: &str = "New name for the project folder";
    pub const RENAME_BUTTON: &str = "Rename";
    pub const RENAMING: &str = "Renaming...";
    pub const DELETE_TITLE: &str = "Delete room";
    pub const DELETE_NAME_HINT: &str = "Type the room name to confirm";
    pub const DELETE_RUNNING: &str = "Deleting...";
    pub const DELETE_DONE: &str = "Done.";
    pub const SELECT_ALL: &str = "Select all";
    pub const ACTIVE_LEADER: &str = "A leader is running in this room. End it first.";
    pub const CANCEL: &str = "Cancel";
    pub const CLOSE: &str = "Close";
    pub const HIDDEN_ROOMS: &str = "Hidden rooms";
    pub const HIDDEN_NONE: &str = "No hidden rooms. Right click a room in the sidebar to hide it.";
    pub const SHOW: &str = "Show";
}

/// One part of a room the Delete dialog can remove.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Item {
    /// The room's entry in the sidebar list (the user-wide registry).
    ListEntry,
    /// room.toml (all but where the project is), routing.toml, the profile difference and log,
    /// the trust record and the usage history (`costs.log`).
    Settings,
    /// The saved leader sessions and leader history.
    Sessions,
    /// `jobs/` and the kept job checkouts in the state folder.
    Jobs,
    /// `vault/`, `minutes.md`, and `deliverables/`.
    Vault,
}

impl Item {
    pub const ALL: [Item; 5] = [
        Item::ListEntry,
        Item::Settings,
        Item::Sessions,
        Item::Jobs,
        Item::Vault,
    ];

    pub fn group(self) -> Group {
        match self {
            Item::ListEntry | Item::Settings | Item::Sessions | Item::Jobs => Group::Room,
            Item::Vault => Group::Vault,
        }
    }

    /// One line: what goes, and whether it can come back.
    pub fn text(self) -> &'static str {
        match self {
            Item::ListEntry => {
                "The room's entry in the sidebar list. Opening the folder again brings it back."
            }
            Item::Settings => {
                "Room settings and profile (room.toml, routing.toml), trust record and usage \
                 history. Defaults apply after; cannot come back."
            }
            Item::Sessions => "Saved leader sessions and leader history. Cannot come back.",
            Item::Jobs => "Job records, logs and kept job checkouts. Cannot come back.",
            Item::Vault => "Vault notes, memory graph, minutes and deliverables. Cannot come back.",
        }
    }

    /// Short name used when this step fails.
    pub fn label(self) -> &'static str {
        match self {
            Item::ListEntry => "Remove from the list",
            Item::Settings => "Reset room settings",
            Item::Sessions => "Delete saved leader sessions",
            Item::Jobs => "Delete jobs and kept checkouts",
            Item::Vault => "Delete vault data",
        }
    }

    /// The element id of its checkbox.
    pub fn id(self) -> &'static str {
        match self {
            Item::ListEntry => "delete-item-list",
            Item::Settings => "delete-item-settings",
            Item::Sessions => "delete-item-sessions",
            Item::Jobs => "delete-item-jobs",
            Item::Vault => "delete-item-vault",
        }
    }

    /// What a finished step reports when it has no count to give.
    fn done(self) -> &'static str {
        match self {
            Item::ListEntry => "Removed from the sidebar list.",
            Item::Settings => "Settings reset; trust record and usage history removed.",
            Item::Sessions => "Saved leader sessions removed.",
            Item::Jobs => "Job records and kept checkouts removed.",
            Item::Vault => "Vault notes, memory graph, minutes and deliverables removed.",
        }
    }
}

/// The dialog's two groups, in the order shown: the vault last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Room,
    Vault,
}

impl Group {
    pub const ALL: [Group; 2] = [Group::Room, Group::Vault];

    pub fn title(self) -> &'static str {
        match self {
            Group::Room => "Room",
            Group::Vault => "Vault",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Group::Room => "delete-group-room",
            Group::Vault => "delete-group-vault",
        }
    }

    pub fn items(self) -> impl Iterator<Item = Item> {
        Item::ALL
            .into_iter()
            .filter(move |item| item.group() == self)
    }
}

/// The presets above the groups. Picking one only ticks boxes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    /// The list entry.
    ForgetOnly,
    /// The room and vault data; the room stays in the list.
    Reset,
    /// Everything in both groups.
    RemoveAll,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::ForgetOnly, Preset::Reset, Preset::RemoveAll];

    pub fn label(self) -> &'static str {
        match self {
            Preset::ForgetOnly => "Forget only",
            Preset::Reset => "Reset the room",
            Preset::RemoveAll => "Remove the room and its data",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Preset::ForgetOnly => "delete-preset-forget",
            Preset::Reset => "delete-preset-reset",
            Preset::RemoveAll => "delete-preset-remove",
        }
    }

    fn items(self) -> impl Iterator<Item = Item> {
        Item::ALL.into_iter().filter(move |item| match self {
            Preset::ForgetOnly => *item == Item::ListEntry,
            Preset::Reset => *item != Item::ListEntry,
            Preset::RemoveAll => true,
        })
    }
}

/// The ticked boxes. The default ticks only the list entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    ticked: BTreeSet<Item>,
}

impl Default for Choice {
    fn default() -> Self {
        Self::preset(Preset::ForgetOnly)
    }
}

impl Choice {
    pub fn preset(preset: Preset) -> Self {
        Self {
            ticked: preset.items().collect(),
        }
    }

    pub fn ticked(&self, item: Item) -> bool {
        self.ticked.contains(&item)
    }

    pub fn toggle(&mut self, item: Item) {
        if !self.ticked.remove(&item) {
            self.ticked.insert(item);
        }
    }

    /// The group's select-all box: `Some(true)` all ticked, `Some(false)` none, `None` some.
    pub fn group_state(&self, group: Group) -> Option<bool> {
        let ticked = group.items().filter(|item| self.ticked(*item)).count();
        match ticked {
            0 => Some(false),
            n if n == group.items().count() => Some(true),
            _ => None,
        }
    }

    /// Select all: ticks every box of the group, or clears them when all are ticked.
    pub fn toggle_group(&mut self, group: Group) {
        let all = self.group_state(group) == Some(true);
        for item in group.items() {
            if all {
                self.ticked.remove(&item);
            } else {
                self.ticked.insert(item);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ticked.is_empty()
    }

    /// Any box but the list entry needs the room name typed.
    pub fn needs_name(&self) -> bool {
        self.ticked.iter().any(|item| *item != Item::ListEntry)
    }

    /// Whether the button runs: something is ticked and, when needed, `typed` is the room name.
    pub fn can_run(&self, typed: &str, name: &str) -> bool {
        !self.is_empty() && (!self.needs_name() || typed == name)
    }

    /// The button text, saying what goes.
    pub fn button(&self) -> &'static str {
        let list = self.ticked(Item::ListEntry);
        let room = self
            .ticked
            .iter()
            .any(|item| item.group() == Group::Room && *item != Item::ListEntry);
        let vault = self.ticked.iter().any(|item| item.group() == Group::Vault);
        match (list, room, vault) {
            (false, false, false) => "Delete",
            (true, false, false) => "Remove from the list",
            (false, true, false) => "Delete room data",
            (false, false, true) => "Delete vault data",
            (false, true, true) => "Delete room and vault data",
            (true, true, false) => "Remove and delete room data",
            (true, false, true) => "Remove and delete vault data",
            (true, true, true) => "Remove and delete room and vault data",
        }
    }
}

/// One step's result, in the order the steps ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub item: Item,
    pub outcome: Result<String, String>,
}

/// The order steps run: data first and the list entry last, so a failure leaves the room listed
/// where the dialog can be opened again.
const ORDER: [Item; 5] = [
    Item::Sessions,
    Item::Jobs,
    Item::Vault,
    Item::Settings,
    Item::ListEntry,
];

/// The settings files Delete removes besides rewriting room.toml.
const SETTINGS_FILES: [&str; 4] = [
    "routing.toml",
    "profile-custom.toml",
    "profile-changes.jsonl",
    "costs.log",
];

fn text_of(error: anyhow::Error) -> String {
    format!("{error:#}")
}

/// Why the room cannot be renamed or deleted now: a leader of it runs, or one of its jobs runs,
/// waits or is queued. `registry_live_jobs` is the live count the sidebar's registry read has.
pub fn busy(room: &Room, registry_live_jobs: usize) -> Option<String> {
    let dir = match leaders::directory() {
        Ok(dir) => dir,
        Err(error) => return Some(text_of(error)),
    };
    let id = match room.id() {
        Ok(id) => id.map(|id| id.to_string()),
        Err(error) => return Some(text_of(error)),
    };
    let blocking = leaders::blocking_for(&dir, room.path(), id.as_deref(), &RoomPaths::read());
    if !blocking.is_empty() {
        return Some(leader_refusal(&blocking));
    }
    let mut running = registry_live_jobs;
    if room.path().join("jobs").is_dir() {
        match roomia_core::view::job_history(room, chrono::Utc::now()) {
            Ok(rows) => {
                running = running.max(rows.iter().filter(|job| job.status.pending()).count())
            }
            Err(error) => return Some(format!("Could not read the room's jobs: {error:#}")),
        }
    }
    (running > 0).then(|| {
        format!(
            "{running} job(s) of this room run, wait or are queued. Let them finish or cancel \
             them first."
        )
    })
}

fn leader_refusal(blocking: &[leaders::BlockingLeader]) -> String {
    let list: Vec<String> = blocking
        .iter()
        .map(|leader| format!("PID {} ({})", leader.pid, leader.program))
        .collect();
    format!(
        "A leader of this room runs: {}. End it first.",
        list.join(", ")
    )
}

/// Runs the ticked steps for the room at `room_path`. Refused as a whole while the room is busy;
/// otherwise each step reports its own result, and a failed step stops the rest.
pub fn delete(
    room_path: &Path,
    choice: &Choice,
    registry_live_jobs: usize,
) -> Result<Vec<Step>, String> {
    let room = Room::open(room_path).map_err(text_of)?;
    if let Some(reason) = busy(&room, registry_live_jobs) {
        return Err(reason);
    }
    let project = project_of(&room)?;
    let mut steps = Vec::new();
    for item in ORDER.into_iter().filter(|item| choice.ticked(*item)) {
        let outcome = run_step(&room, &project, item);
        let failed = outcome.is_err();
        steps.push(Step { item, outcome });
        if failed {
            break;
        }
    }
    Ok(steps)
}

fn run_step(room: &Room, project: &Path, item: Item) -> Result<String, String> {
    let done = || item.done().to_owned();
    match item {
        Item::ListEntry => registry::forget_room(room).map_err(text_of).map(|removed| {
            if removed {
                done()
            } else {
                "It was not in the list.".to_owned()
            }
        }),
        Item::Sessions => {
            let dir = leaders::directory().map_err(text_of)?;
            let removed =
                leaders::forget_history_located(&dir, room, &RoomPaths::read()).map_err(text_of)?;
            Ok(format!("{removed} saved leader session(s) removed."))
        }
        Item::Jobs => {
            let checkouts = workspace::job_checkout_dirs(room).map_err(text_of)?;
            remove_in_room(room, project, &["jobs"])?;
            for (removed, checkout) in checkouts.iter().enumerate() {
                check_outside_project(room, project, checkout)
                    .and_then(|()| remove_path(checkout).map(|_| ()))
                    .map_err(|error| {
                        format!("Job records and {removed} kept checkout(s) removed. {error}")
                    })?;
            }
            Ok(format!(
                "Job records removed; {} kept checkout(s) removed.",
                checkouts.len()
            ))
        }
        Item::Vault => {
            remove_in_room(room, project, &["vault", "minutes.md", "deliverables"]).map(|_| done())
        }
        Item::Settings => reset_settings(room, project).map(|()| done()),
    }
}

fn project_of(room: &Room) -> Result<PathBuf, String> {
    let workspace = room.workspace();
    let workspace = roomia_platform::fs::canonicalize(&workspace).map_err(|error| {
        format!(
            "Could not resolve project folder {}: {error}",
            workspace.display()
        )
    })?;
    if let Some(id) = room.id().map_err(text_of)? {
        let location = roomia_core::room_locator::locate(
            &id,
            roomia_core::room_locator::Candidates {
                room: Some(room.path()),
                workspace: Some(&workspace),
            },
        )
        .map_err(text_of)?;
        if location.moved() {
            return Err(
                "The room or project moved. Relink the room before deleting its data.".into(),
            );
        }
    }
    Ok(workspace)
}

/// Refuses `target` unless it is strictly inside the room folder, written without `..`, and the
/// room folder is outside the project or under its `.roomia`. Refuse a room that contains
/// the project, including when the room and project paths coincide.
pub fn check_in_room(room: &Path, project: &Path, target: &Path) -> Result<(), String> {
    if project.starts_with(room) {
        return Err(format!(
            "The room folder {} holds the project, so Roomia deletes nothing in it.",
            room.display()
        ));
    }
    if room.starts_with(project) && !room.starts_with(project.join(".roomia")) {
        return Err(format!(
            "The room folder {} is inside the project outside .roomia.",
            room.display()
        ));
    }
    if target == room
        || !target.starts_with(room)
        || target
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(format!(
            "Refused to remove {}: it is not inside the room folder.",
            target.display()
        ));
    }
    Ok(())
}

/// Refuses a state-folder path that is in, or holds, the project or the room.
fn check_outside_project(room: &Room, project: &Path, target: &Path) -> Result<(), String> {
    let actual = roomia_platform::fs::canonicalize(target)
        .map_err(|error| format!("Could not resolve {}: {error}", target.display()))?;
    if actual != target
        || actual.starts_with(project)
        || actual.starts_with(room.path())
        || project.starts_with(&actual)
        || room.path().starts_with(&actual)
    {
        return Err(format!(
            "Refused to remove {}: it is inside the project or the room.",
            target.display()
        ));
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
        return Err(format!("Room folder changed at {}.", room.path().display()));
    }
    let mut removed = Vec::new();
    for name in names {
        let target = room.path().join(name);
        match check_in_room(room.path(), project, &target).and_then(|()| remove_path(&target)) {
            Ok(true) => removed.push(*name),
            Ok(false) => {}
            Err(error) if removed.is_empty() => return Err(error),
            Err(error) => return Err(format!("Removed {}. {error}", removed.join(", "))),
        }
    }
    Ok(())
}

/// Removes a file, a folder with its content, or a link (never what it points to). `false` when
/// there was nothing.
fn remove_path(target: &Path) -> Result<bool, String> {
    let failed = |error: io::Error| format!("Could not remove {}: {error}", target.display());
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

/// Settings back to defaults: room.toml keeps only where the project is (so the room stays bound
/// to it), the other settings files and the usage history go, and the project is no longer
/// trusted.
fn reset_settings(room: &Room, project: &Path) -> Result<(), String> {
    let config = room.path().join("room.toml");
    check_in_room(room.path(), project, &config)?;
    if !unchanged(room.path()) {
        return Err(format!("Room folder changed at {}.", room.path().display()));
    }
    let kept = match fs::read_to_string(&config) {
        Ok(text) => workspace_only(&text)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("Could not read {}: {error}", config.display())),
    };
    match kept {
        Some(text) => roomia_core::room::atomic_write(&config, text.as_bytes()).map_err(text_of)?,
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
    let document: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("Could not parse room.toml: {error}"))?;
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

/// What a rename did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed {
    /// The room folder now.
    pub room: PathBuf,
    /// The project folder now.
    pub workspace: PathBuf,
    /// Saved leader sessions moved with it.
    pub sessions: usize,
    /// The room moved but its saved sessions did not.
    pub warning: Option<String>,
}

/// Checks a new project folder name: one folder name, not the current one.
pub fn check_name(current: &str, name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Type a name.".into());
    }
    if name == current {
        return Err("The name is unchanged.".into());
    }
    if name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err("Use one folder name, without /.".into());
    }
    Ok(())
}

/// Renames the room's project folder inside its parent through core's rename journal, with the
/// saved leader sessions staged before and moved after, as `roomia rooms rename` does. Refused
/// while a leader of the room runs; the journal refuses while a job of it runs.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn rename(room_path: &Path, name: &str) -> Result<Renamed, String> {
    use roomia_core::room_locator;

    let name = name.trim();
    let room = Room::open(room_path).map_err(text_of)?;
    let id = match room.id().map_err(text_of)? {
        Some(id) => id,
        None => room.enroll().map_err(text_of)?,
    };
    let location = room_locator::locate(
        &id,
        room_locator::Candidates {
            room: Some(room.path()),
            workspace: None,
        },
    )
    .map_err(text_of)?;
    if location.moved() {
        return Err(format!(
            "This room was moved outside Roomia, from {} to {}. Run `roomia rooms relink` in its \
             new folder first.",
            location.recorded_room.display(),
            location.room.display()
        ));
    }
    let current = location
        .workspace
        .file_name()
        .map(|current| current.to_string_lossy().into_owned())
        .unwrap_or_default();
    check_name(&current, name)?;
    let dir = leaders::directory().map_err(text_of)?;
    let room_id = id.to_string();
    let blocking = leaders::blocking_for(&dir, room.path(), Some(&room_id), &RoomPaths::read());
    if !blocking.is_empty() {
        return Err(leader_refusal(&blocking));
    }
    // Records of leaders that already exited would defer the move; `roomia lead` removes them too.
    leaders::sweep(&dir);
    let target = location
        .workspace
        .parent()
        .ok_or_else(|| "The project folder has no parent folder.".to_owned())?
        .join(name);
    let new_room = match location.room.strip_prefix(&location.workspace) {
        Ok(relative) if relative.as_os_str().is_empty() => target.clone(),
        Ok(relative) => target.join(relative),
        Err(_) => location.room.clone(),
    };
    let (history, staged) = leaders::stage_history_move(
        &dir,
        room.path(),
        &new_room,
        Some(&room_id),
        Some(&location.workspace),
        Some(&target),
    )
    .map_err(text_of)?;
    let outcome = room_locator::rename(&room, name).map_err(text_of)?;
    let history_result = (|| {
        leaders::commit_history_move(&dir, &history, &staged)?;
        let room = Room::open(&new_room)?;
        leaders::repair_history_located(&dir, &room, &RoomPaths::read())
    })();
    let (sessions, warning) = match history_result {
        Ok(repaired) => (staged.len() + repaired, None),
        Err(error) => (
            0,
            Some(format!(
                "The project was renamed, but moving saved leader sessions could not finish: {error:#}"
            )),
        ),
    };
    Ok(Renamed {
        room: new_room,
        workspace: outcome.workspace,
        sessions,
        warning,
    })
}

/// Renaming needs core's rename journal, which runs on Linux with GNU libc only.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn rename(_room_path: &Path, name: &str) -> Result<Renamed, String> {
    check_name("", name)?;
    Err("Renaming a room needs Linux with GNU libc.".into())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Utc;

    use super::*;

    #[test]
    fn the_default_ticks_the_list_entry_only_and_presets_only_tick_boxes() {
        let choice = Choice::default();
        assert!(choice.ticked(Item::ListEntry));
        assert_eq!(Item::ALL.iter().filter(|i| choice.ticked(**i)).count(), 1);
        assert!(!choice.needs_name());
        assert!(choice.can_run("", "app"));
        assert_eq!(choice.button(), "Remove from the list");

        let mut reset = Choice::preset(Preset::Reset);
        assert!(!reset.ticked(Item::ListEntry));
        assert_eq!(reset.group_state(Group::Vault), Some(true));
        assert_eq!(reset.group_state(Group::Room), None);
        assert_eq!(reset.button(), "Delete room and vault data");
        assert!(reset.needs_name());
        assert!(!reset.can_run("", "app"));
        assert!(!reset.can_run("ap", "app"));
        assert!(!reset.can_run(" app ", "app"));
        assert!(reset.can_run("app", "app"));
        // The user can change what a preset ticked.
        reset.toggle_group(Group::Vault);
        assert_eq!(reset.group_state(Group::Vault), Some(false));
        assert_eq!(reset.button(), "Delete room data");
        reset.toggle(Item::Settings);
        reset.toggle(Item::Sessions);
        reset.toggle(Item::Jobs);
        assert!(reset.is_empty());
        assert!(!reset.can_run("app", "app"));

        let all = Choice::preset(Preset::RemoveAll);
        assert!(Item::ALL.iter().all(|item| all.ticked(*item)));
        assert_eq!(all.button(), "Remove and delete room and vault data");
        let mut room = Choice::preset(Preset::ForgetOnly);
        room.toggle_group(Group::Room);
        assert_eq!(room.group_state(Group::Room), Some(true));
        room.toggle_group(Group::Room);
        assert_eq!(room.group_state(Group::Room), Some(false));
        // The vault group comes last.
        assert_eq!(Group::ALL.last(), Some(&Group::Vault));
    }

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
    fn rename_names_are_one_new_folder_name() {
        assert!(check_name("app", "app2").is_ok());
        assert!(check_name("app", " app ").is_err());
        assert!(check_name("app", "").is_err());
        assert!(check_name("app", "a/b").is_err());
        assert!(check_name("app", "..").is_err());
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

    /// Reruns one test of this binary with a private home, config, state and cache, so it reads
    /// no user files. `path` is the child's PATH (a folder with Git for rename fixtures).
    fn isolated(test: &str, dir: &Path, path: Option<&Path>) -> bool {
        if std::env::var_os("ROOMIA_APP_ISOLATED").is_some() {
            return false;
        }
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env("ROOMIA_APP_ISOLATED", "1")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("PATH", path.map_or_else(|| dir.join("bin"), Path::to_owned))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    /// Every file and folder under `root` with its size, modification time and bytes, leaving
    /// out `skip` and what it holds.
    fn tree(root: &Path, skip: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)> {
        let mut found = BTreeMap::new();
        let mut stack = vec![root.to_owned()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path == skip {
                    continue;
                }
                let meta = fs::symlink_metadata(&path).unwrap();
                let bytes = if meta.is_file() {
                    fs::read(&path).unwrap()
                } else {
                    if meta.is_dir() {
                        stack.push(path.clone());
                    }
                    Vec::new()
                };
                found.insert(path, (meta.len(), meta.modified().unwrap(), bytes));
            }
        }
        found
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A project with code, Git files and files named like the room's own, and a `.roomia` room
    /// with data in every part the dialog offers.
    fn project_with_room(root: &Path) -> (PathBuf, Room) {
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let room = Room::init_with_workspace(project.join(".roomia"), Some(&project)).unwrap();
        // Written after the room was made, so making it never looked for Git.
        for (path, body) in [
            ("src/main.rs", "fn main() {}\n"),
            ("README.md", "project\n"),
            (".git/HEAD", "ref: refs/heads/main\n"),
            (".git/refs/roomia/worktrees/pin", "0123\n"),
            ("jobs/keep.json", "{}\n"),
            ("vault/note.md", "project note\n"),
            ("deliverables/plan.md", "plan\n"),
            ("minutes.md", "project minutes\n"),
            ("room.toml", "project file\n"),
            ("routing.toml", "project file\n"),
            ("costs.log", "project file\n"),
        ] {
            write(&project.join(path), body);
        }
        let inside = room.path();
        let now = Utc::now();
        write(
            &inside.join("jobs/done1.json"),
            &serde_json::json!({
                "id": "done1", "agent": "codex", "status": "done", "task": "Earlier",
                "started": now, "finished": now, "pid": 0,
            })
            .to_string(),
        );
        write(&inside.join("vault/notes/a.md"), "# a\n");
        write(&inside.join("minutes.md"), "minutes\n");
        write(&inside.join("deliverables/report.md"), "report\n");
        write(&inside.join("costs.log"), "");
        write(&inside.join("profile-changes.jsonl"), "{}\n");
        registry::register_room(inside, now).unwrap();
        trust::set(&project, true).unwrap();
        let dir = leaders::directory().unwrap();
        let record = leaders::Record {
            room: inside.to_owned(),
            account: "codex".into(),
            program: "codex".into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: leaders::new_run_id(),
            session: Some("before".into()),
            transcript: None,
            workspace: project.clone(),
            started: now,
            resumed: None,
            fork: false,
            room_id: room.id().unwrap().map(|id| id.to_string()),
        };
        leaders::remember_start(&dir, &record, None).unwrap();
        (roomia_platform::fs::canonicalize(&project).unwrap(), room)
    }

    /// The owner's rule: no delete option removes or changes a path inside the project outside
    /// `.roomia`, alone or in any preset.
    #[test]
    fn no_delete_option_touches_the_project_outside_the_room() {
        let temp = tempfile::tempdir().unwrap();
        if isolated(
            "state::room_actions::tests::no_delete_option_touches_the_project_outside_the_room",
            temp.path(),
            None,
        ) {
            return;
        }
        let mut choices: Vec<Choice> = Item::ALL
            .into_iter()
            .map(|item| {
                let mut only = Choice::preset(Preset::ForgetOnly);
                only.toggle(Item::ListEntry);
                only.toggle(item);
                only
            })
            .collect();
        choices.extend(Preset::ALL.map(Choice::preset));
        for (index, choice) in choices.iter().enumerate() {
            // Start every option and preset with a full room, including a kept checkout.
            let (project, room) = project_with_room(&temp.path().join(index.to_string()));
            let inside = room.path();
            let before = tree(&project, inside);
            assert!(before.contains_key(&project.join("src/main.rs")));
            assert!(trust::entries().unwrap().contains(&project));
            let checkout = kept_checkout(&room);

            let steps = delete(inside, choice, 0).unwrap();
            assert_eq!(steps.len(), choice.ticked.len());
            for step in &steps {
                assert!(step.outcome.is_ok(), "{choice:?}: {step:?}");
            }
            assert_eq!(tree(&project, inside), before, "{choice:?}");

            for (item, name) in [
                (Item::Jobs, "jobs"),
                (Item::Vault, "vault"),
                (Item::Vault, "minutes.md"),
                (Item::Vault, "deliverables"),
                (Item::Settings, "routing.toml"),
                (Item::Settings, "costs.log"),
            ] {
                assert_eq!(
                    inside.join(name).exists(),
                    !choice.ticked(item),
                    "{choice:?}: {name}"
                );
            }
            assert_eq!(checkout.exists(), !choice.ticked(Item::Jobs));
            let reopened = Room::open(inside).unwrap();
            assert_eq!(
                roomia_platform::fs::canonicalize(reopened.workspace()).unwrap(),
                project
            );
            assert_eq!(
                trust::entries().unwrap().contains(&project),
                !choice.ticked(Item::Settings)
            );
            let dir = leaders::directory().unwrap();
            assert_eq!(
                leaders::sessions_for(&dir, inside).is_empty(),
                choice.ticked(Item::Sessions),
            );
            assert_eq!(
                registry::forget_room(&reopened).unwrap(),
                !choice.ticked(Item::ListEntry)
            );
        }

        // A room in a legacy project directory called "room" may contain project files.
        let project = temp.path().join("legacy");
        fs::create_dir(&project).unwrap();
        let legacy = Room::init_with_workspace(project.join("room"), Some(&project)).unwrap();
        write(&legacy.path().join("vault/note.md"), "keep");
        let before = tree(&project, &project.join(".roomia"));
        let steps = delete(legacy.path(), &Choice::preset(Preset::RemoveAll), 0).unwrap();
        assert!(steps.last().unwrap().outcome.is_err());
        assert_eq!(tree(&project, &project.join(".roomia")), before);
    }

    fn kept_checkout(room: &Room) -> PathBuf {
        let location = RoomPaths::read().current(room.path()).unwrap();
        let state = trust::path().unwrap();
        let checkout = state
            .parent()
            .unwrap()
            .join("worktrees")
            .join(format!("{}-done1", location.room_key));
        write(&checkout.join("src/main.rs"), "checkout");
        assert_eq!(
            workspace::job_checkout_dirs(room).unwrap(),
            [roomia_platform::fs::canonicalize(&checkout).unwrap()]
        );
        checkout
    }

    #[test]
    fn delete_is_refused_while_a_job_runs() {
        let temp = tempfile::tempdir().unwrap();
        if isolated(
            "state::room_actions::tests::delete_is_refused_while_a_job_runs",
            temp.path(),
            None,
        ) {
            return;
        }
        let (project, _room) = project_with_room(temp.path());
        let inside = project.join(".roomia");
        write(
            &inside.join("jobs/run1.json"),
            &serde_json::json!({
                "id": "run1", "status": "running", "chair": 1, "agent": "codex",
                "task": "Still working", "started": Utc::now(),
                "pid": std::process::id(),
            })
            .to_string(),
        );
        let runner = fs::File::create(inside.join("jobs/run1.run")).unwrap();
        roomia_platform::fs::FileLock::lock_file(&runner).unwrap();
        let all = Choice::preset(Preset::RemoveAll);
        let error = delete(&inside, &all, 0).unwrap_err();
        drop(runner);
        assert!(error.contains("job"), "{error}");
        assert!(inside.join("jobs/run1.json").is_file());
        assert!(inside.join("vault/notes/a.md").is_file());
        // The registry's live count refuses too, even for the list entry alone.
        fs::remove_file(inside.join("jobs/run1.json")).unwrap();
        let error = delete(&inside, &Choice::default(), 1).unwrap_err();
        assert!(error.contains("job"), "{error}");
        assert!(
            delete(&inside, &Choice::default(), 0).unwrap()[0]
                .outcome
                .is_ok()
        );
    }

    /// The folder holding `git`, for the child's PATH: the rename journal checks the room marker
    /// with Git.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn git_dir() -> PathBuf {
        let path = std::env::var_os("PATH").unwrap();
        std::env::split_paths(&path)
            .find(|dir| dir.join("git").is_file())
            .expect("rename fixtures need Git to check the room marker")
    }

    /// A rename keeps the pane slots, the selection (the focused pane and the remembered room) and
    /// the saved leader sessions, read again as after a restart.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_rename_keeps_pane_slots_selection_and_sessions_after_a_restart() {
        use crate::state::{panes, settings};

        let temp = tempfile::tempdir().unwrap();
        let git = git_dir();
        if isolated(
            "state::room_actions::tests::a_rename_keeps_pane_slots_selection_and_sessions_after_a_restart",
            temp.path(),
            Some(&git),
        ) {
            return;
        }
        let fixture = Room::init(temp.path().join("first")).unwrap();
        fixture.enroll().unwrap();
        registry::register_room(fixture.path(), Utc::now()).unwrap();
        fixture
            .log_cost(roomia_core::room::CostEntry {
                time: Utc::now(),
                agent: "codex".into(),
                account: None,
                role: None,
                model: None,
                effort: None,
                note: None,
                input_tokens: 12,
                cached_tokens: 0,
                output_tokens: 3,
                seconds: 1.0,
                session: "kept".into(),
                job: None,
                metrics: Default::default(),
                session_totals: None,
            })
            .unwrap();
        let other = Room::init(temp.path().join("other")).unwrap();
        let old = fixture.path().to_owned();
        let mut layout = panes::Layout::single(other.path().to_owned());
        assert!(layout.open(old.clone(), 1));
        assert!(layout.focus_room(&old));
        layout.ratios = vec![0.65, 0.35];
        let layout_path = temp.path().join("layout.toml");
        panes::save(&layout_path, &layout).unwrap();
        settings::remember_room(&old).unwrap();
        let dir = leaders::directory().unwrap();
        let record = leaders::Record {
            room: old.clone(),
            account: "codex".into(),
            program: "codex".into(),
            pid: 0,
            birth: None,
            wrapper: 0,
            run: leaders::new_run_id(),
            session: Some("kept".into()),
            transcript: None,
            workspace: old.clone(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            room_id: fixture.id().unwrap().map(|id| id.to_string()),
        };
        leaders::remember_start(&dir, &record, None).unwrap();

        assert!(rename(&old, "first").is_err());
        let renamed = rename(&old, "final").unwrap();
        let new = temp.path().join("final").canonicalize().unwrap();
        assert_eq!(renamed.room.canonicalize().unwrap(), new);
        assert_eq!((renamed.sessions, renamed.warning), (1, None));

        // While the app runs, the open panes follow the room in place.
        let mut ids = std::collections::HashMap::new();
        let open = [other.path().to_owned(), old.clone()];
        let moved = panes::resolve_open_rooms(&open, &RoomPaths::read(), &mut ids);
        let mut live = layout.clone();
        live.resolve_rooms(|room| moved.get(room).and_then(Clone::clone));
        assert_eq!(live.panes[0].room, other.path());
        assert_eq!(live.panes[live.focused].room, new);
        assert_eq!(live.ratios, layout.ratios);

        // After a restart: the saved layout, the remembered room and the sessions.
        let loaded = panes::load(&layout_path).unwrap();
        assert_eq!(loaded.panes.len(), 2);
        assert_eq!(loaded.panes[0].room, other.path());
        assert_eq!(loaded.panes[loaded.focused].room, new);
        assert_eq!(loaded.ratios, layout.ratios);
        let mut startup = roomia_core::settings::Settings::default();
        startup.startup.room = "last".to_owned();
        assert_eq!(settings::startup_room(None, &startup), Some(new.clone()));
        let saved = leaders::sessions_for(&dir, &new);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].session, record.session);
        assert!(leaders::sessions_for(&dir, &old).is_empty());
        let reopened = Room::open(&new).unwrap();
        let usage = reopened.cost_history().unwrap();
        assert_eq!((usage[0].input_tokens, usage[0].output_tokens), (12, 3));
    }
}
