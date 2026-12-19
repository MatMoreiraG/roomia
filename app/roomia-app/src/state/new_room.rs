//! Creates or reuses a room for a folder picked in the app.

use std::{
    fmt, fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use chrono::Utc;
use roomia_core::{
    accounts::account_dir,
    instances::Instance,
    profile::{self, Profile},
    registry::register_room,
    room::Room,
    route::Settings,
    vault::Vault,
};

#[derive(Debug)]
pub enum NewRoomError {
    FolderMissing(PathBuf),
    NotDirectory(PathBuf),
    /// Open room: the folder holds no room, and opening must not create one.
    NotARoom(PathBuf),
    NotWritable(PathBuf, io::Error),
    Initialization(PathBuf, anyhow::Error),
    Index(PathBuf, anyhow::Error),
}

impl fmt::Display for NewRoomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FolderMissing(path) => write!(f, "Folder does not exist: {}", path.display()),
            Self::NotDirectory(path) => write!(f, "Path is not a folder: {}", path.display()),
            Self::NotARoom(path) => write!(
                f,
                "Not a roomia room: {}. Use New room to create one here.",
                path.display()
            ),
            Self::NotWritable(path, error) => {
                write!(f, "Folder is not writable: {} ({error})", path.display())
            }
            Self::Initialization(path, error) => {
                write!(
                    f,
                    "Could not create the room in {}: {error:#}",
                    path.display()
                )
            }
            Self::Index(path, error) => write!(
                f,
                "Could not add {} to the room index: {error:#}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for NewRoomError {}

/// The folder as a canonical path, or why it cannot be a room folder.
fn canonical_folder(folder: &Path) -> Result<PathBuf, NewRoomError> {
    let metadata = fs::metadata(folder).map_err(|error| match error.kind() {
        ErrorKind::NotFound => NewRoomError::FolderMissing(folder.to_owned()),
        ErrorKind::NotADirectory => NewRoomError::NotDirectory(folder.to_owned()),
        _ => initialization_error(folder, error.into()),
    })?;
    if !metadata.is_dir() {
        return Err(NewRoomError::NotDirectory(folder.to_owned()));
    }
    folder
        .canonicalize()
        .map_err(|error| initialization_error(folder, error.into()))
}

/// Returns the canonical room folder. Retrying also retries registration of an existing room.
/// The app always asks for a profile (`create_room_with`); this one uses the default and is kept
/// for the tests.
#[cfg(test)]
pub fn create_room(folder: &Path) -> Result<PathBuf, NewRoomError> {
    create_in(folder, None)
}

/// Makes the room with the profile `profile_name`. A room already in the folder is reused as it
/// is, whatever the profile.
pub fn create_room_with(folder: &Path, profile_name: &str) -> Result<PathBuf, NewRoomError> {
    create_in(folder, Some(profile_name))
}

/// `profile_name` is `None` for the default profile, looked up only when a room is made.
fn create_in(folder: &Path, profile_name: Option<&str>) -> Result<PathBuf, NewRoomError> {
    let folder = canonical_folder(folder)?;
    let room = prepare_room(&folder, profile_name)
        .map_err(|error| initialization_error(&folder, error))?;
    register_room(room.path(), Utc::now())
        .map_err(|error| NewRoomError::Index(room.path().to_owned(), error))?;
    Ok(room.path().to_owned())
}

/// Opens an existing room in the app: registers the room found in `folder` (the folder itself,
/// `room` or `.roomia` inside it) and returns its path. Creates nothing; a folder without a
/// room is `NotARoom`.
pub fn open_room(folder: &Path) -> Result<PathBuf, NewRoomError> {
    let folder = canonical_folder(folder)?;
    let found = find_room(&folder).ok_or_else(|| NewRoomError::NotARoom(folder.clone()))?;
    let room = Room::open(&found).map_err(|error| initialization_error(&found, error))?;
    register_room(room.path(), Utc::now())
        .map_err(|error| NewRoomError::Index(room.path().to_owned(), error))?;
    Ok(room.path().to_owned())
}

/// The room folder at `folder`, `folder/room` or `folder/.roomia`: the first holding a
/// `sessions.json`.
fn find_room(folder: &Path) -> Option<PathBuf> {
    [
        folder.to_owned(),
        folder.join("room"),
        folder.join(".roomia"),
    ]
    .into_iter()
    .find(|candidate| candidate.join("sessions.json").is_file())
}

fn initialization_error(folder: &Path, error: anyhow::Error) -> NewRoomError {
    match error.downcast::<io::Error>() {
        Ok(error)
            if matches!(
                error.kind(),
                ErrorKind::PermissionDenied
                    | ErrorKind::ReadOnlyFilesystem
                    | ErrorKind::StorageFull
            ) =>
        {
            NewRoomError::NotWritable(folder.to_owned(), error)
        }
        Ok(error) => NewRoomError::Initialization(folder.to_owned(), error.into()),
        Err(error) => NewRoomError::Initialization(folder.to_owned(), error),
    }
}

fn prepare_room(folder: &Path, profile_name: Option<&str>) -> Result<Room> {
    roomia_core::workspace::require_git_repository(folder)?;
    let path = folder.join(".roomia");
    if let Some(existing) = find_room(folder) {
        return Room::open(existing);
    }

    let has_room_config = path.join("room.toml").try_exists()?;
    let room = if has_room_config || path.join("routing.toml").try_exists()? {
        let workspace = (!has_room_config).then_some(folder);
        Room::init_with_workspace(&path, workspace)?
    } else {
        let name = match profile_name {
            Some(name) => name.to_owned(),
            None => profile::default_name()?,
        };
        let profile = Profile::load(&name)?;
        let rendered = profile.render(&path, account_dir)?;
        let settings = Settings::parse_at(&rendered.routing, &path)?;
        for agent in profile.agents.iter().flatten() {
            let instance = Instance::resolve_at(&path, &settings, agent)?;
            ensure!(
                !instance.logged_out(folder),
                "Agent {agent} in profile {name} is not logged in"
            );
            ensure!(
                instance.installed_in(folder),
                "Agent {agent} in profile {name} is not installed"
            );
        }
        Room::init_from_profile(&path, Some(folder), &rendered)?
    };

    // Match `roomia init`: a vault failure still leaves a usable room.
    if let Err(error) = Vault::init(room.path(), &room.workspace()) {
        eprintln!("Could not create the room vault: {error:#}");
    }
    Ok(room)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::{leaders, view::RoomsIndex};

    /// A project folder that is already a git repository, as roomia requires; it never runs
    /// `git init` itself.
    fn git_project() -> tempfile::TempDir {
        let project = tempfile::tempdir_in(disk_temp()).unwrap();
        let status = std::process::Command::new("git")
            .arg("init")
            .arg("--quiet")
            .arg(project.path())
            .status()
            .unwrap();
        assert!(status.success());
        project
    }

    // Isolate the default profile and the registry without changing the test process environment.
    fn isolated(test: &str) -> bool {
        const CHILD: &str = "ROOMIA_NEW_ROOM_TEST";
        if std::env::var_os(CHILD).is_some() {
            return false;
        }
        let home = tempfile::tempdir_in(disk_temp()).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        // Windows finds the home, roomia's state and temp files through these instead.
        if cfg!(windows) {
            child
                .env("USERPROFILE", home.path())
                .env("APPDATA", home.path().join("AppData/Roaming"))
                .env("LOCALAPPDATA", home.path().join("AppData/Local"))
                .env("TEMP", home.path())
                .env("TMP", home.path())
                .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)));
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    /// A temp folder on disk, not in a RAM `/tmp` (Windows has no `/var/tmp`).
    fn disk_temp() -> std::path::PathBuf {
        if cfg!(unix) {
            "/var/tmp".into()
        } else {
            std::env::temp_dir()
        }
    }

    #[test]
    fn creates_a_room_and_lists_it_in_the_index() {
        if isolated("state::new_room::tests::creates_a_room_and_lists_it_in_the_index") {
            return;
        }
        let project = git_project();
        let room = create_room(project.path()).unwrap();
        assert_eq!(room, project.path().canonicalize().unwrap().join(".roomia"));
        let opened = Room::open(&room).unwrap();
        assert_eq!(opened.workspace(), project.path().canonicalize().unwrap());
        assert!(
            fs::read_to_string(room.join("room.toml"))
                .unwrap()
                .contains("name = \"standard\"")
        );
        let index = RoomsIndex::read().unwrap();
        assert_eq!(index.rooms.len(), 1);
        assert_eq!(index.rooms[0].room, room);
        assert!(index.rooms[0].exists);
    }

    #[test]
    fn creates_a_room_with_a_named_non_default_profile() {
        if isolated("state::new_room::tests::creates_a_room_with_a_named_non_default_profile") {
            return;
        }
        let (_, text) = profile::read(profile::STANDARD).unwrap();
        profile::setup::save("alternate", &text).unwrap();
        let project = git_project();
        let room = create_room_with(project.path(), "alternate").unwrap();
        let room_toml = fs::read_to_string(room.join("room.toml")).unwrap();
        assert!(room_toml.contains("name = \"alternate\""), "{room_toml}");
        assert_eq!(RoomsIndex::read().unwrap().rooms.len(), 1);

        let other = tempfile::tempdir_in(disk_temp()).unwrap();
        let error = create_room_with(other.path(), "missing").unwrap_err();
        assert!(matches!(error, NewRoomError::Initialization(_, _)));
        assert!(!other.path().join(".roomia").exists());
    }

    #[test]
    fn reuses_an_existing_room_and_keeps_its_files() {
        if isolated("state::new_room::tests::reuses_an_existing_room_and_keeps_its_files") {
            return;
        }
        let project = git_project();
        let room = Room::init_with_workspace(project.path().join(".roomia"), Some(project.path()))
            .unwrap();
        let board = room.path().join("board.md");
        fs::write(&board, "existing board").unwrap();
        assert_eq!(create_room(room.path()).unwrap(), room.path());
        assert_eq!(create_room(project.path()).unwrap(), room.path());
        assert_eq!(fs::read_to_string(board).unwrap(), "existing board");
        assert_eq!(RoomsIndex::read().unwrap().rooms.len(), 1);
    }

    #[test]
    fn reports_a_missing_folder_and_a_file_path() {
        let project = tempfile::tempdir_in(disk_temp()).unwrap();
        let path = project.path().join("picked");
        let missing = create_room(&path).unwrap_err();
        assert!(matches!(missing, NewRoomError::FolderMissing(_)));
        assert_eq!(
            missing.to_string(),
            format!("Folder does not exist: {}", path.display())
        );

        fs::write(&path, "file").unwrap();
        let file = create_room(&path).unwrap_err();
        assert!(matches!(file, NewRoomError::NotDirectory(_)));
        assert_eq!(
            file.to_string(),
            format!("Path is not a folder: {}", path.display())
        );
    }

    #[test]
    fn creating_a_room_without_git_explains_and_creates_nothing() {
        let project = tempfile::tempdir_in(disk_temp()).unwrap();
        let error = create_room(project.path()).unwrap_err();
        assert!(matches!(error, NewRoomError::Initialization(_, _)));
        let text = error.to_string();
        assert!(text.contains("is not a git repository"), "{text}");
        assert!(text.contains("git init && git add -A"), "{text}");
        assert_eq!(fs::read_dir(project.path()).unwrap().count(), 0);
    }

    #[test]
    fn opening_a_folder_without_a_room_creates_nothing_and_points_to_new_room() {
        let project = tempfile::tempdir_in(disk_temp()).unwrap();
        let error = open_room(project.path()).unwrap_err();
        assert!(matches!(error, NewRoomError::NotARoom(_)));
        let text = error.to_string();
        assert!(text.starts_with("Not a roomia room: "), "{text}");
        assert!(text.contains("New room"), "{text}");
        assert_eq!(fs::read_dir(project.path()).unwrap().count(), 0);

        let path = project.path().join("picked");
        assert!(matches!(
            open_room(&path).unwrap_err(),
            NewRoomError::FolderMissing(_)
        ));
        fs::write(&path, "file").unwrap();
        assert!(matches!(
            open_room(&path).unwrap_err(),
            NewRoomError::NotDirectory(_)
        ));
    }

    #[test]
    fn opens_an_existing_room_from_the_project_or_the_room_folder() {
        if isolated(
            "state::new_room::tests::opens_an_existing_room_from_the_project_or_the_room_folder",
        ) {
            return;
        }
        let project = git_project();
        let room = Room::init_with_workspace(project.path().join(".roomia"), Some(project.path()))
            .unwrap();
        let board = room.path().join("board.md");
        fs::write(&board, "existing board").unwrap();
        assert!(RoomsIndex::read().unwrap().rooms.is_empty());
        assert_eq!(open_room(project.path()).unwrap(), room.path());
        assert_eq!(open_room(room.path()).unwrap(), room.path());
        assert_eq!(fs::read_to_string(board).unwrap(), "existing board");
        let index = RoomsIndex::read().unwrap();
        assert_eq!(index.rooms.len(), 1);
        assert_eq!(index.rooms[0].room, room.path());
    }

    #[test]
    fn retries_registration_after_an_index_write_error() {
        if isolated("state::new_room::tests::retries_registration_after_an_index_write_error") {
            return;
        }
        let dir = leaders::directory().unwrap().with_file_name("rooms");
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::write(&dir, "blocks the index directory").unwrap();
        let project = git_project();
        let error = create_room(project.path()).unwrap_err();
        assert!(matches!(error, NewRoomError::Index(_, _)));
        assert!(error.to_string().contains("to the room index"));
        let room = Room::open(project.path().join(".roomia")).unwrap();
        fs::remove_file(dir).unwrap();
        assert_eq!(create_room(project.path()).unwrap(), room.path());
        assert_eq!(RoomsIndex::read().unwrap().rooms[0].room, room.path());
    }
}
