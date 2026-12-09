//! Memory tab filesystem reads and the explicit user-note writes.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use chrono::Utc;
use roomia_core::{
    room::Room,
    vault::{
        NoteActor, Vault,
        note::{Frontmatter, Note, Value},
        stale::Staleness,
    },
};

use super::memory::{GraphFacts, MemoryNote, Snapshot, is_log_path};
use super::vault_index::{
    self, BuildMeta, Expect, IndexEntry, Invalid, NoteRef, Opened, UpdateStats, VaultIndex,
};
use super::vault_index_sync::{
    DiskSource, IndexLock, Refresh, git_changed, git_head, needs_git_diff, refresh_plan, stat_walk,
};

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
    Ok(Snapshot::new(
        vault.root().to_owned(),
        notes,
        find_obsidian().is_some(),
        vault.critical_paths(),
        map_seed,
    ))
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

/// What [`sync_index`] did with the disk index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexSync {
    /// No vault yet, or no cache folder: nothing to index.
    Skipped,
    /// Another writer holds the lock (a second app instance, or a sync still running here); the
    /// next refresh tries again.
    Busy,
    /// The file was missing or unusable and was rebuilt from every note.
    Rebuilt {
        reason: Invalid,
        write_error: Option<String>,
    },
    /// Nothing changed since the index was saved.
    Kept,
    /// Only the changed notes were read again; the new file is saved.
    Updated(UpdateStats),
}

/// Where a vault's index lives and what its header must say.
struct IndexKey {
    first_commit: Option<String>,
    expect: Expect,
    path: PathBuf,
}

impl IndexKey {
    fn of(vault: &Vault, cache_root: &Path) -> Self {
        let first_commit = first_commit(vault.root());
        let vault_id = vault_index::vault_id(vault.root(), first_commit.as_deref());
        Self {
            first_commit,
            expect: Expect {
                vault_id,
                app_version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            path: vault_index::index_path(cache_root, vault_id),
        }
    }
}

/// Opens the Memory tab from the disk index (plan H12) without reading a single `.md`: a
/// [`Snapshot`] of body-less stubs plus their graph facts, so the map paints first. `Ok(None)`
/// when there is no index yet (the full read builds one) or no vault; `Err` when the file is
/// unusable (the next [`sync_index`] rebuilds it). Either way the caller goes on with [`read`].
pub fn read_from_index(room_path: &Path, include_logs: bool) -> Result<Option<Snapshot>, String> {
    match vault_index::cache_root() {
        Some(cache) => read_from_index_in(room_path, include_logs, &cache),
        None => Ok(None),
    }
}

fn read_from_index_in(
    room_path: &Path,
    include_logs: bool,
    cache_root: &Path,
) -> Result<Option<Snapshot>, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok(None);
    }
    let key = IndexKey::of(&vault, cache_root);
    let index = match VaultIndex::open(&key.path, &key.expect) {
        Ok(index) => index,
        Err(Invalid::Io(_)) if !key.path.exists() => return Ok(None),
        Err(reason) => return Err(format!("{}: {reason}", key.path.display())),
    };
    if index.is_empty() {
        // Nothing to paint early; the full read of an empty vault costs nothing.
        return Ok(None);
    }
    Ok(Some(snapshot_from_index(
        &index,
        vault.root(),
        key.first_commit.as_deref(),
        include_logs,
        vault.critical_paths(),
    )))
}

/// The index's notes as a [`Snapshot::from_index`], filtered and seeded the way [`read`] does.
fn snapshot_from_index(
    index: &VaultIndex,
    root: &Path,
    first_commit: Option<&str>,
    include_logs: bool,
    critical: Vec<String>,
) -> Snapshot {
    let mut notes = Vec::with_capacity(index.len());
    let mut facts = Vec::with_capacity(index.len());
    for note in index
        .notes()
        .filter(|note| include_logs || !is_log_path(note.path()))
    {
        notes.push(stub_note(&note));
        facts.push(note.graph_note());
    }
    let folders: Vec<String> = notes
        .iter()
        .filter_map(|note| note.path.split_once('/').map(|(top, _)| top.to_owned()))
        .collect();
    Snapshot::from_index(
        root.to_owned(),
        notes,
        facts,
        find_obsidian().is_some(),
        critical,
        map_seed(first_commit, &folders),
    )
}

/// A note with the frontmatter facts the index keeps and no body, for the lists and filters
/// until the full read lands. Without a summary the body is the indexed title alone, so
/// `note_title` gives the same title as for the real note.
fn stub_note(note: &NoteRef<'_>) -> MemoryNote {
    let mut front = Frontmatter::default();
    let scalars = [
        ("type", note.note_type()),
        ("status", note.status()),
        ("summary", note.summary()),
        ("created", note.created()),
        ("checked", note.checked()),
    ];
    for (key, value) in scalars {
        if let Some(value) = value {
            front.set(key, Value::Text(value.to_owned()));
        }
    }
    let aliases: Vec<String> = note.alias_list().map(str::to_owned).collect();
    if !aliases.is_empty() {
        front.set("aliases", Value::List(aliases));
    }
    if note.entry_flag() {
        front.set("entry", Value::Text("true".to_owned()));
    }
    if note.rebuilt() {
        front.set("tags", Value::List(vec!["rebuild".to_owned()]));
    }
    let body = match note.summary() {
        Some(_) => String::new(),
        None => format!("{}\n", note.title()),
    };
    MemoryNote {
        path: note.path().to_owned(),
        note: Note {
            frontmatter: Some(front),
            body,
        },
        state: note.state(),
    }
}

/// Brings the disk index up to date; runs on a background thread after a read that changed
/// something. Under the writer lock: open the file (missing or bad → rebuild from every note
/// and save), else read again only what [`refresh_plan`] names (the `git diff` since the
/// index's HEAD, the stat walk, staleness changes from `states`) and save atomically. `states`
/// is the staleness the last full read computed, by path.
pub fn sync_index(
    room_path: &Path,
    states: &HashMap<String, Staleness>,
) -> Result<IndexSync, String> {
    match vault_index::cache_root() {
        Some(cache) => sync_index_in(room_path, states, &cache),
        None => Ok(IndexSync::Skipped),
    }
}

fn sync_index_in(
    room_path: &Path,
    states: &HashMap<String, Staleness>,
    cache_root: &Path,
) -> Result<IndexSync, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Ok(IndexSync::Skipped);
    }
    let key = IndexKey::of(&vault, cache_root);
    let Some(_lock) = IndexLock::try_acquire(&key.path)
        .map_err(|error| format!("cannot lock the vault index: {error}"))?
    else {
        return Ok(IndexSync::Busy);
    };
    let root = vault.root();
    let rows = stat_walk(root);
    let folders: Vec<String> = rows
        .iter()
        .filter_map(|row| row.path.split_once('/').map(|(top, _)| top.to_owned()))
        .collect();
    let meta = BuildMeta {
        app_version: key.expect.app_version.clone(),
        vault_id: key.expect.vault_id,
        head: git_head(root),
        built_at_ns: Utc::now().timestamp_nanos_opt().unwrap_or(0),
        map_seed: map_seed(key.first_commit.as_deref(), &folders),
        critical_hash: vault_index::critical_hash(&vault.critical_paths()),
    };
    let (index, opened) = vault_index::open_or_rebuild(&key.path, &key.expect, || {
        let mut source = DiskSource {
            root,
            states,
            old: None,
            reads: 0,
        };
        let entries = rows
            .iter()
            .filter_map(|row| vault_index::NoteSource::read(&mut source, &row.path))
            .map(|note| IndexEntry::parse(&note))
            .collect();
        VaultIndex::from_entries(&meta, entries)
    })
    .map_err(|error| error.to_string())?;
    if let Opened::Rebuilt {
        reason,
        write_error,
    } = opened
    {
        return Ok(IndexSync::Rebuilt {
            reason,
            write_error,
        });
    }
    let diff = needs_git_diff(index.header().meta.head.as_deref(), meta.head.as_deref())
        .and_then(|old| git_changed(root, old, meta.head.as_deref()?));
    match refresh_plan(&index, &meta, diff.as_deref(), &rows, states) {
        Refresh::Keep => Ok(IndexSync::Kept),
        Refresh::Update(changed) => {
            let mut source = DiskSource {
                root,
                states,
                old: Some(&index),
                reads: 0,
            };
            let (new, stats) = index
                .update(&meta, &changed, &mut source)
                .map_err(|error| error.to_string())?;
            vault_index::write_atomic(&key.path, &new)
                .map_err(|error| format!("cannot save the vault index: {error}"))?;
            Ok(IndexSync::Updated(stats))
        }
    }
}

/// The staleness of every note of a full read, for [`sync_index`].
pub fn states_of(snapshot: &Snapshot) -> HashMap<String, Staleness> {
    snapshot
        .notes
        .iter()
        .map(|note| (note.path.clone(), note.state))
        .collect()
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

    /// A vault with a few linked notes (and a log note), all mtimes an hour old so the stat walk
    /// trusts them, committed in the vault's git.
    fn indexed_vault(base: &Path) -> (PathBuf, PathBuf) {
        let (_project, room_path) = test_room(base);
        let room = Room::open(&room_path).unwrap();
        let vault = Vault::init(&room_path, &room.workspace()).unwrap();
        let root = vault.root().to_owned();
        for (path, text) in [
            (
                "knowledge/one.md",
                "---\ntype: knowledge\nsummary: First note\naliases: [uno]\ncreated: 2026-12-01\n---\nSee [[two]].\n",
            ),
            (
                "knowledge/two.md",
                "---\ntype: trap\nstatus: outdated\n---\n# Second title\n\nBack to [[uno]].\n",
            ),
            (
                "decisions/three.md",
                "---\ntype: rule\ntags: [rebuild]\nentry: true\n---\nNo summary here.\n",
            ),
            ("log/today.md", "A log entry [[one]]\n"),
        ] {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        }
        commit(&root, "notes");
        age_notes(&root);
        (room_path, root)
    }

    /// Commits in the temporary test vault the way `Vault::commit` does: no user config, no hooks.
    fn commit(root: &Path, message: &str) {
        for args in [
            vec!["add", "-A"],
            vec![
                "commit",
                "-q",
                "--no-verify",
                "--allow-empty",
                "-m",
                message,
            ],
        ] {
            let out = Command::new("git")
                .args(["-c", "core.hooksPath=/dev/null"])
                .args(&args)
                .current_dir(root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@roomia.invalid")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@roomia.invalid")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// Moves every note's mtime an hour back, out of the untrusted window around a build.
    fn age_notes(root: &Path) {
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for row in crate::state::vault_index_sync::stat_walk(root) {
            fs::File::options()
                .write(true)
                .open(root.join(&row.path))
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
    }

    fn index_file(room_path: &Path, cache: &Path) -> PathBuf {
        let room = Room::open(room_path).unwrap();
        IndexKey::of(&Vault::at(room_path, &room.workspace()), cache).path
    }

    #[test]
    fn no_index_yet_means_no_early_snapshot_and_the_sync_builds_one() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, _root) = indexed_vault(temp.path());
        assert_eq!(read_from_index_in(&room_path, true, &cache), Ok(None));
        let full = read(&room_path, true).unwrap();
        let sync = sync_index_in(&room_path, &states_of(&full), &cache).unwrap();
        assert!(
            matches!(
                sync,
                IndexSync::Rebuilt {
                    reason: Invalid::Io(_),
                    write_error: None
                }
            ),
            "{sync:?}"
        );
        assert!(index_file(&room_path, &cache).is_file());
        assert!(
            !index_file(&room_path, &cache).starts_with(temp.path().join("project")),
            "the index is never inside the vault"
        );
        assert_eq!(
            sync_index_in(&room_path, &states_of(&full), &cache),
            Ok(IndexSync::Kept)
        );
    }

    #[test]
    fn the_map_opens_from_the_index_without_any_note_file() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, root) = indexed_vault(temp.path());
        let full_with_logs = read(&room_path, true).unwrap();
        let full_without = read(&room_path, false).unwrap();
        sync_index_in(&room_path, &states_of(&full_with_logs), &cache).unwrap();

        // No `.md` is left: the snapshot can only come from the index file.
        for row in crate::state::vault_index_sync::stat_walk(&root) {
            fs::remove_file(root.join(row.path)).unwrap();
        }
        for (include_logs, full) in [(true, &full_with_logs), (false, &full_without)] {
            let early = read_from_index_in(&room_path, include_logs, &cache)
                .unwrap()
                .expect("index snapshot");
            assert!(!early.has_bodies());
            let paths = |s: &Snapshot| s.notes.iter().map(|n| n.path.clone()).collect::<Vec<_>>();
            assert_eq!(paths(&early), paths(full), "include_logs {include_logs}");
            assert_eq!(early.map_seed, full.map_seed);
            assert_eq!(early.critical, full.critical);
            assert_ne!(early.stamp, full.stamp, "the full read always replaces it");
            // The graph facts are exactly what the full read would give the graph.
            assert_eq!(
                early.facts.as_deref().unwrap(),
                &crate::state::memory::GraphNote::from_notes(&full.notes)
            );
            // The stubs answer the lists like the real notes.
            for (stub, real) in early.notes.iter().zip(&full.notes) {
                assert_eq!(stub.title(), real.title(), "{}", real.path);
                assert_eq!(stub.note.note_type(), real.note.note_type());
                assert_eq!(stub.note.summary(), real.note.summary());
                assert_eq!(stub.note.status(), real.note.status());
                assert_eq!(stub.note.aliases(), real.note.aliases());
                assert_eq!(stub.state, real.state);
                assert_eq!(GraphFacts::faded(stub), GraphFacts::faded(real));
                assert_eq!(GraphFacts::rebuilt(stub), GraphFacts::rebuilt(real));
                assert_eq!(stub.entry_flag(), real.entry_flag());
            }
        }
    }

    #[test]
    fn edit_and_commit_reparses_only_that_note() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, root) = indexed_vault(temp.path());
        let states = states_of(&read(&room_path, true).unwrap());
        assert!(matches!(
            sync_index_in(&room_path, &states, &cache),
            Ok(IndexSync::Rebuilt { .. })
        ));
        assert_eq!(
            sync_index_in(&room_path, &states, &cache),
            Ok(IndexSync::Kept)
        );

        fs::write(
            root.join("knowledge/two.md"),
            "---\ntype: trap\nstatus: active\n---\n# Second title\n\nNow [[three]].\n",
        )
        .unwrap();
        commit(&root, "edit two");
        let Ok(IndexSync::Updated(stats)) = sync_index_in(&room_path, &states, &cache) else {
            panic!("expected an update");
        };
        assert_eq!(
            stats,
            UpdateStats {
                reparsed: 1,
                unchanged: 0,
                removed: 0
            }
        );
        let early = read_from_index_in(&room_path, true, &cache)
            .unwrap()
            .unwrap();
        let two = early
            .facts
            .as_deref()
            .unwrap()
            .iter()
            .find(|note| note.path == "knowledge/two.md")
            .unwrap();
        assert_eq!(two.links, ["three"]);
        assert!(!two.faded, "status active now");

        // A deleted and committed note leaves the index.
        fs::remove_file(root.join("decisions/three.md")).unwrap();
        commit(&root, "drop three");
        let Ok(IndexSync::Updated(stats)) = sync_index_in(&room_path, &states, &cache) else {
            panic!("expected an update");
        };
        assert_eq!(stats.removed, 1);
        assert_eq!(stats.reparsed, 0);
    }

    #[test]
    fn a_second_writer_leaves_the_index_alone() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, _root) = indexed_vault(temp.path());
        let states = states_of(&read(&room_path, true).unwrap());
        let file = index_file(&room_path, &cache);
        let held = IndexLock::try_acquire(&file).unwrap().unwrap();
        assert_eq!(
            sync_index_in(&room_path, &states, &cache),
            Ok(IndexSync::Busy)
        );
        assert!(
            !file.exists(),
            "nothing written while another writer holds the lock"
        );
        drop(held);
        assert!(matches!(
            sync_index_in(&room_path, &states, &cache),
            Ok(IndexSync::Rebuilt { .. })
        ));
    }

    #[test]
    fn a_corrupt_index_is_not_used_and_is_rebuilt_by_the_next_sync() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, _root) = indexed_vault(temp.path());
        let states = states_of(&read(&room_path, true).unwrap());
        sync_index_in(&room_path, &states, &cache).unwrap();
        let file = index_file(&room_path, &cache);
        let mut bytes = fs::read(&file).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&file, bytes).unwrap();
        assert!(read_from_index_in(&room_path, true, &cache).is_err());
        assert_eq!(
            sync_index_in(&room_path, &states, &cache),
            Ok(IndexSync::Rebuilt {
                reason: Invalid::BodyChecksum,
                write_error: None
            })
        );
        assert!(
            read_from_index_in(&room_path, true, &cache)
                .unwrap()
                .is_some()
        );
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
