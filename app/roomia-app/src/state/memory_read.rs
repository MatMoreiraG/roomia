//! Memory tab filesystem reads and the explicit user-note writes.

use std::{
    fs::{self, OpenOptions},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use chrono::Utc;
use roomia_core::{
    room::Room,
    vault::{NoteActor, Vault, note::Note, stale::Staleness},
};

use super::memory::{MemoryNote, Snapshot, is_log_path};

/// Root-level map notes `Vault::all_notes` skips, loaded so the Memory tab can open on `Start.md`.
const ROOT_MAPS: [&str; 2] = ["Start.md", "Guide.md"];

static NEW_NOTE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub fn read(room_path: &Path, include_logs: bool) -> Result<Snapshot, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    let mut notes: Vec<MemoryNote> = vault
        .all_notes(include_logs)
        .map_err(|error| format!("{error:#}"))?
        .into_iter()
        .map(MemoryNote::from)
        .filter(|note| include_logs || !is_log_path(&note.path))
        .collect();
    if vault.exists() {
        for name in ROOT_MAPS {
            if notes.iter().any(|note| note.path == name) {
                continue;
            }
            if let Ok(text) = fs::read_to_string(vault.root().join(name)) {
                notes.push(MemoryNote {
                    path: name.to_owned(),
                    note: Note::parse(&text),
                    state: Staleness::Unknown,
                });
            }
        }
        notes.sort_by(|a, b| a.path.cmp(&b.path));
    }
    let folders: Vec<String> = notes
        .iter()
        .filter_map(|note| note.path.split_once('/').map(|(top, _)| top.to_owned()))
        .collect();
    let first_commit = first_commit(vault.root());
    let map_seed = map_seed(first_commit.as_deref(), &folders);
    Ok(Snapshot {
        vault_root: vault.root().to_owned(),
        notes,
        obsidian_installed: find_obsidian().is_some(),
        critical: vault.critical_paths(),
        map_seed,
    })
}

/// First line of `git rev-list --max-parents=0 HEAD` in `dir`; `None` if git fails.
fn first_commit(dir: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// FNV-1a 64 over `first_commit` (or "") + `\0` + folder names joined by `\0`.
/// The function sorts and dedups the names itself, so input order never matters.
pub fn map_seed(first_commit: Option<&str>, top_folders: &[String]) -> u64 {
    let mut names: Vec<&str> = top_folders.iter().map(String::as_str).collect();
    names.sort_unstable();
    names.dedup();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(first_commit.unwrap_or("").as_bytes());
    feed(&[0]);
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            feed(&[0]);
        }
        feed(name.as_bytes());
    }
    hash
}

pub fn create_user_note(room_path: &Path) -> Result<String, String> {
    let room = open_room(room_path)?;
    let workspace = room.workspace();
    let vault = if Vault::at(room.path(), &workspace).exists() {
        Vault::at(room.path(), &workspace)
    } else {
        Vault::init(room.path(), &workspace).map_err(|error| format!("{error:#}"))?
    };
    let user_dir = vault.root().join("user");
    fs::create_dir_all(&user_dir)
        .map_err(|error| format!("Could not create {}: {error}", user_dir.display()))?;
    let timestamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    for _ in 0..100 {
        let sequence = NEW_NOTE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!("note-{timestamp}-{sequence}.md");
        let path = user_dir.join(&name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => {
                let relative = format!("user/{name}");
                return Ok(relative);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!("Could not create {}: {error}", path.display()));
            }
        }
    }
    Err("Could not find an unused user-note filename.".into())
}

/// `user/NAME.md`: the only notes the app writes.
fn is_user_note(relative: &str) -> bool {
    let rel = Path::new(relative);
    rel.components().count() == 2
        && matches!(
            rel.components().next(),
            Some(Component::Normal(folder)) if folder == "user"
        )
        && rel.extension().is_some_and(|extension| extension == "md")
}

/// Removes a note "New note" created when the editor closes without saving it, if the file is
/// still empty (anything written to it on disk is kept). Returns whether it was removed.
pub fn discard_empty_note(room_path: &Path, relative: &str) -> Result<bool, String> {
    if !is_user_note(relative) {
        return Ok(false);
    }
    let room = open_room(room_path)?;
    let path = Vault::at(room.path(), &room.workspace())
        .root()
        .join(relative);
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => fs::remove_file(&path)
            .map(|()| true)
            .map_err(|error| format!("Could not remove {}: {error}", path.display())),
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Could not read {}: {error}", path.display())),
    }
}

pub fn save_user_note(room_path: &Path, relative: &str, content: &str) -> Result<(), String> {
    if !is_user_note(relative) {
        return Err("Only notes directly inside the vault's user folder can be saved.".into());
    }
    let room = open_room(room_path)?;
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.exists() {
        return Err("The room vault no longer exists.".into());
    }
    vault
        .save_user_note(NoteActor::User, relative, content)
        .map_err(|error| format!("{error:#}"))
}

pub fn find_obsidian() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(if cfg!(windows) {
            "obsidian.exe"
        } else {
            "obsidian"
        });
        candidate.is_file().then_some(candidate)
    })
}

fn open_room(path: &Path) -> Result<Room, String> {
    if !path.exists() {
        return Err(format!(
            "The room folder {} no longer exists.",
            path.display()
        ));
    }
    Room::open(path).map_err(|error| format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    #[test]
    fn map_seed_is_deterministic_and_sensitive() {
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = super::map_seed(Some("abc"), &f(&["notes", "user"]));
        assert_eq!(a, super::map_seed(Some("abc"), &f(&["notes", "user"])));
        assert_ne!(a, super::map_seed(Some("abd"), &f(&["notes", "user"])));
        assert_ne!(a, super::map_seed(Some("abc"), &f(&["notes", "users"])));
        assert_eq!(
            a,
            super::map_seed(Some("abc"), &f(&["user", "notes", "user"]))
        );
        let none = super::map_seed(None, &f(&["notes", "user"]));
        assert_eq!(none, super::map_seed(None, &f(&["notes", "user"])));
        assert_ne!(none, a);
    }

    use super::*;

    fn test_room(base: &Path) -> (PathBuf, PathBuf) {
        let project = base.join("project");
        let room_path = project.join(".roomia");
        fs::create_dir_all(&room_path).unwrap();
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {project:?}\n[room]\nchairs = 1\n"),
        )
        .unwrap();
        fs::write(room_path.join("sessions.json"), "{}").unwrap();
        (project, room_path)
    }

    #[test]
    fn creates_and_saves_plain_user_notes_in_vault_git() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        let relative = create_user_note(&room_path).unwrap();
        assert!(relative.starts_with("user/note-"));
        assert!(relative.ends_with(".md"));
        let room = Room::open(&room_path).unwrap();
        let vault = Vault::at(&room_path, &room.workspace());
        assert_eq!(
            fs::read_to_string(vault.root().join(&relative)).unwrap(),
            ""
        );
        save_user_note(&room_path, &relative, "Free text\n[[another note]]").unwrap();

        let author = Command::new("git")
            .current_dir(vault.root())
            .args(["log", "-1", "--format=%an"])
            .output()
            .unwrap();
        assert!(author.status.success());
        assert_eq!(String::from_utf8_lossy(&author.stdout).trim(), "user");
        fs::create_dir_all(vault.root().join("knowledge")).unwrap();
        fs::write(vault.root().join("knowledge/how.md"), "A useful how note").unwrap();
        fs::create_dir_all(vault.root().join("log")).unwrap();
        fs::write(vault.root().join("log/today.md"), "A log entry").unwrap();
        assert_eq!(
            fs::read_to_string(vault.root().join(&relative)).unwrap(),
            "Free text\n[[another note]]"
        );
        let visible = read(&room_path, false).unwrap();
        assert!(visible.notes.iter().any(|note| note.path == relative));
        assert!(
            visible
                .notes
                .iter()
                .any(|note| note.path == "knowledge/how.md")
        );
        assert!(!visible.notes.iter().any(|note| note.path == "log/today.md"));
        let with_logs = read(&room_path, true).unwrap();
        assert!(
            with_logs
                .notes
                .iter()
                .any(|note| note.path == "log/today.md")
        );
    }

    #[test]
    fn refuses_paths_outside_the_user_folder() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        assert!(save_user_note(&room_path, "../knowledge/agent.md", "x").is_err());
        assert!(save_user_note(&room_path, "user/nested/note.md", "x").is_err());
    }

    #[test]
    fn closing_an_unsaved_new_note_removes_only_an_empty_file() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        let room = Room::open(&room_path).unwrap();
        let root = Vault::at(&room_path, &room.workspace()).root().to_owned();

        let empty = create_user_note(&room_path).unwrap();
        assert_eq!(discard_empty_note(&room_path, &empty), Ok(true));
        assert!(!root.join(&empty).exists());
        // Already gone: nothing to do.
        assert_eq!(discard_empty_note(&room_path, &empty), Ok(false));

        // Text written to the file by another program stays.
        let written = create_user_note(&room_path).unwrap();
        fs::write(root.join(&written), "kept").unwrap();
        assert_eq!(discard_empty_note(&room_path, &written), Ok(false));
        assert!(root.join(&written).exists());

        // Never outside `user/`.
        fs::create_dir_all(root.join("knowledge")).unwrap();
        fs::write(root.join("knowledge/empty.md"), "").unwrap();
        assert_eq!(
            discard_empty_note(&room_path, "knowledge/empty.md"),
            Ok(false)
        );
        assert!(root.join("knowledge/empty.md").exists());
    }

    #[test]
    fn reads_start_map_and_controls_sessions_and_bulletin_with_include_logs() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        let room = Room::open(&room_path).unwrap();
        let vault = Vault::init(&room_path, &room.workspace()).unwrap();
        fs::create_dir_all(vault.root().join("sessions/2026-12")).unwrap();
        fs::write(
            vault
                .root()
                .join("sessions/2026-12/Job ab12c (2026-12-06).md"),
            "---\ntype: session\njob: ab12c\naccount: claude2\noutcome: merged\nsummary: Did it\n---\nBody\n",
        )
        .unwrap();
        fs::create_dir_all(vault.root().join("bulletin")).unwrap();
        fs::write(
            vault.root().join("bulletin/2026-12-06.md"),
            "---\ntype: day\nsummary: Day log\n---\n",
        )
        .unwrap();

        let without_logs = read(&room_path, false).unwrap();
        assert!(
            without_logs
                .notes
                .iter()
                .any(|note| note.path == "Start.md")
        );
        assert!(
            !without_logs
                .notes
                .iter()
                .any(|note| note.path.starts_with("sessions/"))
        );
        assert!(
            !without_logs
                .notes
                .iter()
                .any(|note| note.path.starts_with("bulletin/"))
        );

        let with_logs = read(&room_path, true).unwrap();
        assert!(with_logs.notes.iter().any(|note| note.path == "Start.md"));
        assert!(
            with_logs
                .notes
                .iter()
                .any(|note| note.path == "sessions/2026-12/Job ab12c (2026-12-06).md")
        );
        assert!(
            with_logs
                .notes
                .iter()
                .any(|note| note.path == "bulletin/2026-12-06.md")
        );
    }
}
