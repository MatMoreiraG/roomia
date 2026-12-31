//! Creates or reuses a room for a folder picked in the app.

use std::{
    fmt, fs,
    io::{self, ErrorKind},
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{Context, Result, ensure};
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
    /// The folder has content and is not in a git repository.
    HasContent(PathBuf),
    /// git could not be run at all.
    GitMissing(io::Error),
    /// git refused; the text is what it said.
    Git(PathBuf, String),
    /// git has no name and email to commit with; the text is what it said.
    NoGitIdentity(String),
    InvalidFolderName(String),
    FolderExists(PathBuf),
}

impl fmt::Display for NewRoomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::FolderMissing(path) => text::folder_missing(path),
            Self::NotDirectory(path) => text::not_directory(path),
            Self::NotARoom(path) => text::not_a_room(path),
            Self::NotWritable(path, error) => text::not_writable(path, &error.to_string()),
            Self::Initialization(path, error) => text::initialization(path, &format!("{error:#}")),
            Self::Index(path, error) => text::index(path, &format!("{error:#}")),
            Self::HasContent(path) => text::has_content(path),
            Self::GitMissing(error) => text::git_missing(&error.to_string()),
            Self::Git(path, error) => text::git_failed(path, error),
            Self::NoGitIdentity(error) => text::no_git_identity(error),
            Self::InvalidFolderName(name) => text::invalid_folder_name(name),
            Self::FolderExists(path) => text::folder_exists(path),
        };
        f.write_str(&message)
    }
}

impl std::error::Error for NewRoomError {}

/// User-facing refusals and errors, routed through `roomia_i18n::t`.
mod text {
    use std::path::Path;

    use roomia_i18n::t;

    fn at(template: &str, path: &Path) -> String {
        template.replace("{path}", &path.display().to_string())
    }

    pub fn folder_missing(path: &Path) -> String {
        at(
            t(
                "new_room.error_folder_missing",
                "Folder does not exist: {path}",
            ),
            path,
        )
    }

    pub fn not_directory(path: &Path) -> String {
        at(
            t(
                "new_room.error_not_directory",
                "Path is not a folder: {path}",
            ),
            path,
        )
    }

    pub fn not_a_room(path: &Path) -> String {
        at(
            t(
                "new_room.error_not_a_room",
                "Not a roomia room: {path}. Use New room to create one here.",
            ),
            path,
        )
    }

    pub fn not_writable(path: &Path, error: &str) -> String {
        at(
            t(
                "new_room.error_not_writable",
                "Folder is not writable: {path} ({error})",
            ),
            path,
        )
        .replace("{error}", error)
    }

    pub fn initialization(path: &Path, error: &str) -> String {
        at(
            t(
                "new_room.error_initialization",
                "Could not create the room in {path}: {error}",
            ),
            path,
        )
        .replace("{error}", error)
    }

    pub fn index(path: &Path, error: &str) -> String {
        at(
            t(
                "new_room.error_index",
                "Could not add {path} to the room index: {error}",
            ),
            path,
        )
        .replace("{error}", error)
    }

    pub fn has_content(path: &Path) -> String {
        at(
            t(
                "new_room.error_has_content",
                "{path} has files but is not a git repository, so no room can be made in it. roomia starts git only in an empty folder, so it never commits files you did not choose. Create a new subfolder inside it, or make it a git repository yourself and try again.",
            ),
            path,
        )
    }

    pub fn git_missing(error: &str) -> String {
        t(
            "new_room.error_git_missing",
            "git is not installed or could not be run; roomia needs it: {error}",
        )
        .replace("{error}", error)
    }

    pub fn git_failed(path: &Path, error: &str) -> String {
        at(
            t("new_room.error_git_failed", "git failed in {path}: {error}"),
            path,
        )
        .replace("{error}", error)
    }

    pub fn no_git_identity(error: &str) -> String {
        t(
            "new_room.error_no_git_identity",
            "git has no name and email to commit with, so no room was made. Set them with these commands, then try again:\n\ngit config --global user.name \"Your Name\"\ngit config --global user.email \"you@example.com\"\n\ngit said: {error}",
        )
        .replace("{error}", error)
    }

    pub fn invalid_folder_name(name: &str) -> String {
        t(
            "new_room.error_invalid_folder_name",
            "Invalid folder name {name}: type one name, without path separators",
        )
        .replace("{name}", &format!("{name:?}"))
    }

    pub fn folder_exists(path: &Path) -> String {
        at(
            t("new_room.error_folder_exists", "{path} already exists"),
            path,
        )
    }
}

/// What New room can do with a folder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FolderState {
    /// Inside a git repository: used as it is.
    Repository,
    /// Nothing in it and no repository: the app starts one.
    Empty,
    /// Content and no repository: refused.
    HasContent,
}

/// git in `folder`, deaf to the variables that would point it at another repository.
fn git(folder: &Path, args: &[&str]) -> Result<Output, NewRoomError> {
    let mut command: Command = roomia_platform::programs::git();
    command
        .current_dir(folder)
        .args([
            "-c",
            "commit.gpgSign=false",
            "-c",
            "user.useConfigOnly=true",
        ])
        .args(args)
        .stdin(Stdio::null())
        // The "not a git repository" answer is read below.
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
    ] {
        command.env_remove(key);
    }
    command.output().map_err(NewRoomError::GitMissing)
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

/// Looks at `folder` without changing it.
pub fn folder_state(folder: &Path) -> Result<FolderState, NewRoomError> {
    let folder = canonical_folder(folder)?;
    let output = git(&folder, &["rev-parse", "--git-dir"])?;
    if output.status.success() {
        return Ok(FolderState::Repository);
    }
    let error = said(&output);
    // A repository git will not use (another owner, a bad config) is not a missing one.
    if !error.contains("not a git repository") {
        return Err(NewRoomError::Git(folder, error));
    }
    let empty = fs::read_dir(&folder)
        .map_err(|error| initialization_error(&folder, error.into()))?
        .next()
        .is_none();
    Ok(if empty {
        FolderState::Empty
    } else {
        FolderState::HasContent
    })
}

/// `git init` and an empty first commit in the empty `folder`. On failure the folder is left
/// empty again, so that it can be tried again.
fn start_repository(folder: &Path) -> Result<(), NewRoomError> {
    let run = |args: &[&str]| -> Result<(), NewRoomError> {
        let output = git(folder, args)?;
        if output.status.success() {
            Ok(())
        } else {
            Err(NewRoomError::Git(folder.to_owned(), said(&output)))
        }
    };
    run(&["init", "--quiet"])?;
    let committed = (|| -> Result<(), NewRoomError> {
        for ident in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
            let output = git(folder, &["var", ident])?;
            if !output.status.success() {
                return Err(NewRoomError::NoGitIdentity(said(&output)));
            }
        }
        run(&["commit", "--quiet", "--allow-empty", "-m", "Initial commit"])
    })();
    if committed.is_err() {
        // Made just above, in a folder that was empty.
        if let Err(error) = fs::remove_dir_all(folder.join(".git")) {
            eprintln!("Could not remove the unused git repository: {error}");
        }
    }
    committed
}

/// Makes the folder `name` directly inside `parent` and returns it.
pub fn create_subfolder(parent: &Path, name: &str) -> Result<PathBuf, NewRoomError> {
    let name = name.trim();
    if !valid_folder_name(name) {
        return Err(NewRoomError::InvalidFolderName(name.to_owned()));
    }
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => Ok(path),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            Err(NewRoomError::FolderExists(path))
        }
        Err(error) => Err(initialization_error(parent, error.into())),
    }
}

/// Whether `name` is one plain folder name, not a path.
fn valid_folder_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(part)), None) if part == name
    ) && !name.eq_ignore_ascii_case(".git")
}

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
    roomia_platform::fs::canonicalize(folder)
        .map_err(|error| initialization_error(folder, error.into()))
}

/// The test command the files of `folder` make obvious: `cargo check && cargo test` for a
/// `Cargo.toml`, or `npm test` for a `package.json` with a test script. The script `npm init`
/// writes only fails, so it does not count.
pub fn suggested_test_command(folder: &Path) -> Option<&'static str> {
    if folder.join("Cargo.toml").is_file() {
        return Some("cargo check && cargo test");
    }
    let text = fs::read_to_string(folder.join("package.json")).ok()?;
    let package: serde_json::Value = serde_json::from_str(&text).ok()?;
    let script = package.get("scripts")?.get("test")?.as_str()?;
    (!script.trim().is_empty() && !script.contains("no test specified")).then_some("npm test")
}

/// Whether `folder` already holds a room or its settings, which New room keeps as they are.
pub fn has_room_files(folder: &Path) -> bool {
    let path = folder.join(".roomia");
    find_room(folder).is_some()
        || path.join("room.toml").exists()
        || path.join("routing.toml").exists()
}

/// Returns the canonical room folder. Retrying also retries registration of an existing room.
/// The app always asks for a profile (`create_room_with`); this one uses the default and is kept
/// for the tests.
#[cfg(test)]
pub fn create_room(folder: &Path) -> Result<PathBuf, NewRoomError> {
    create_in(folder, None, None)
}

/// Makes the room with the profile `profile_name`. `test_command` becomes `[tests] command` of
/// its room.toml; `None` keeps the profile's. A room already in the folder is reused as it is,
/// whatever the profile and the command.
pub fn create_room_with(
    folder: &Path,
    profile_name: &str,
    test_command: Option<&str>,
) -> Result<PathBuf, NewRoomError> {
    create_in(folder, Some(profile_name), test_command)
}

/// `profile_name` is `None` for the default profile, looked up only when a room is made.
fn create_in(
    folder: &Path,
    profile_name: Option<&str>,
    test_command: Option<&str>,
) -> Result<PathBuf, NewRoomError> {
    let folder = canonical_folder(folder)?;
    match folder_state(&folder)? {
        FolderState::Repository => {}
        FolderState::Empty => start_repository(&folder)?,
        FolderState::HasContent => return Err(NewRoomError::HasContent(folder)),
    }
    let room = prepare_room(&folder, profile_name, test_command)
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

/// `room_toml` with `command` as its `[tests] command`.
fn with_test_command(room_toml: &str, command: &str) -> Result<String> {
    let mut document: toml_edit::DocumentMut = room_toml.parse()?;
    document
        .entry("tests")
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .context("tests must be a table")?
        .insert("command", toml_edit::value(command));
    Ok(document.to_string())
}

fn prepare_room(
    folder: &Path,
    profile_name: Option<&str>,
    test_command: Option<&str>,
) -> Result<Room> {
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
        let mut rendered = profile.render(&path, account_dir)?;
        if let Some(command) = test_command {
            rendered.room = with_test_command(&rendered.room, command)?;
        }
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
        let project = crate::state::test_temp_dir();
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
        let home = crate::state::test_temp_dir();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", home.path())
            // Only the identity a test writes in its HOME counts.
            .env("GIT_CONFIG_NOSYSTEM", "1")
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

    #[test]
    fn creates_a_room_and_lists_it_in_the_index() {
        if isolated("state::new_room::tests::creates_a_room_and_lists_it_in_the_index") {
            return;
        }
        let project = git_project();
        let room = create_room(project.path()).unwrap();
        assert_eq!(
            room,
            roomia_platform::fs::canonicalize(project.path())
                .unwrap()
                .join(".roomia")
        );
        let opened = Room::open(&room).unwrap();
        assert_eq!(
            opened.workspace(),
            roomia_platform::fs::canonicalize(project.path()).unwrap()
        );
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
        let room = create_room_with(project.path(), "alternate", None).unwrap();
        let room_toml = fs::read_to_string(room.join("room.toml")).unwrap();
        assert!(room_toml.contains("name = \"alternate\""), "{room_toml}");
        assert_eq!(RoomsIndex::read().unwrap().rooms.len(), 1);

        let other = git_project();
        let error = create_room_with(other.path(), "missing", None).unwrap_err();
        assert!(matches!(error, NewRoomError::Initialization(_, _)));
        assert!(!other.path().join(".roomia").exists());
    }

    #[test]
    fn a_test_command_is_saved_in_the_tests_table_of_a_new_room() {
        if isolated(
            "state::new_room::tests::a_test_command_is_saved_in_the_tests_table_of_a_new_room",
        ) {
            return;
        }
        let project = git_project();
        let room = create_room_with(project.path(), profile::STANDARD, Some("cargo test")).unwrap();
        let text = fs::read_to_string(room.join("room.toml")).unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(
            config["tests"]["command"].as_str(),
            Some("cargo test"),
            "{text}"
        );
        assert!(has_room_files(project.path()));
    }

    #[test]
    fn suggests_a_test_command_only_when_the_folder_makes_it_obvious() {
        let folder = crate::state::test_temp_dir();
        let package = folder.path().join("package.json");
        assert_eq!(suggested_test_command(folder.path()), None);
        for text in [
            "not json",
            "{}",
            r#"{"scripts":{"build":"tsc"}}"#,
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        ] {
            fs::write(&package, text).unwrap();
            assert_eq!(suggested_test_command(folder.path()), None, "{text}");
        }
        fs::write(&package, r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        assert_eq!(suggested_test_command(folder.path()), Some("npm test"));
        fs::write(folder.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(
            suggested_test_command(folder.path()),
            Some("cargo check && cargo test")
        );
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
        let project = crate::state::test_temp_dir();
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
    fn a_folder_with_content_and_no_git_is_refused_and_left_alone() {
        let project = crate::state::test_temp_dir();
        fs::write(project.path().join("notes.txt"), "mine").unwrap();
        assert_eq!(
            folder_state(project.path()).unwrap(),
            FolderState::HasContent
        );
        let error = create_room(project.path()).unwrap_err();
        assert!(matches!(error, NewRoomError::HasContent(_)));
        let text = error.to_string();
        assert!(text.contains("is not a git repository"), "{text}");
        assert!(text.contains("subfolder"), "{text}");
        assert!(!text.contains("git add"), "{text}");
        assert_eq!(fs::read_dir(project.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_empty_folder_gets_a_repository_a_commit_and_a_room() {
        if isolated("state::new_room::tests::an_empty_folder_gets_a_repository_a_commit_and_a_room")
        {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = Test\n\temail = test@example.com\n",
        )
        .unwrap();
        let project = crate::state::test_temp_dir();
        assert_eq!(folder_state(project.path()).unwrap(), FolderState::Empty);
        let room = create_room(project.path()).unwrap();
        assert!(room.join("room.toml").is_file());
        assert_eq!(
            folder_state(project.path()).unwrap(),
            FolderState::Repository
        );
        let head = git(project.path(), &["rev-parse", "--verify", "HEAD"]).unwrap();
        assert!(head.status.success(), "{}", said(&head));
        assert_eq!(RoomsIndex::read().unwrap().rooms.len(), 1);
    }

    #[test]
    fn without_a_git_identity_an_empty_folder_stays_empty_and_says_why() {
        if isolated(
            "state::new_room::tests::without_a_git_identity_an_empty_folder_stays_empty_and_says_why",
        ) {
            return;
        }
        let project = crate::state::test_temp_dir();
        let error = create_room(project.path()).unwrap_err();
        assert!(matches!(error, NewRoomError::NoGitIdentity(_)), "{error}");
        assert!(error.to_string().contains("git config --global user.name"));
        assert_eq!(fs::read_dir(project.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_inside_a_repository_is_used_as_it_is() {
        let project = git_project();
        assert_eq!(
            folder_state(project.path()).unwrap(),
            FolderState::Repository
        );
        let inside = create_subfolder(project.path(), "inside").unwrap();
        assert_eq!(folder_state(&inside).unwrap(), FolderState::Repository);
    }

    #[test]
    fn creates_one_subfolder_and_refuses_paths() {
        let parent = crate::state::test_temp_dir();
        let made = create_subfolder(parent.path(), " app ").unwrap();
        assert_eq!(made, parent.path().join("app"));
        assert!(made.is_dir());
        assert!(matches!(
            create_subfolder(parent.path(), "app"),
            Err(NewRoomError::FolderExists(_))
        ));
        for name in ["", " ", ".", "..", "a/b", "../a", "/a", "a/", ".git"] {
            assert!(
                matches!(
                    create_subfolder(parent.path(), name),
                    Err(NewRoomError::InvalidFolderName(_))
                ),
                "{name:?}"
            );
        }
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
    }

    #[test]
    fn opening_a_folder_without_a_room_creates_nothing_and_points_to_new_room() {
        let project = crate::state::test_temp_dir();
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
