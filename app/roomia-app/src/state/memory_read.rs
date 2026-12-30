//! Memory tab filesystem reads and the explicit user-note writes.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use chrono::Utc;
use roomia_core::{
    chat::{
        ChatKind, ChatParseState,
        transcript::{line_start, read_transcript},
    },
    leader_input::{self, Request as LeaderRequest, State as LeaderInputState, Store, Target},
    room::Room,
    settings::TomlFile,
    vault::{
        NoteActor, NoteChange, RebuildReport, RebuildSelection, Vault,
        affects::Affects,
        garden::{self, GardenPlan, GardenRun, ReviewAgent, ReviewPlan},
        inventory, is_user_note,
        metrics::{self, ReviewRecord},
        note::Note,
        parts, slug,
        stale::Staleness,
    },
    wake::{LEADER_RECIPIENT, Registry},
    wake_codex,
};

use super::hardware::HardwareLevel;
use super::lands::is_wiki;
use super::memory::GardenPick;
use super::memory::{GraphFacts, IndexedNotes, MemoryNote, Snapshot, is_log_path, stub_note};
use super::vault_index::{
    self, BuildMeta, Expect, IndexEntry, Invalid, NoteRef, Opened, UpdateStats, VaultIndex,
};
use super::vault_index_sync::{
    DiskSource, IndexLock, Refresh, git_changed, git_head, needs_git_diff, refresh_plan, stat_walk,
    stat_walk_periodic,
};
use super::wiki_parts::{ExplainDone, ExplainRequest, WikiChange, WikiRead};

/// Root-level map notes `Vault::all_notes` skips, loaded so the Memory tab can open on `Start.md`.
const ROOT_MAPS: [&str; 2] = ["Start.md", "Guide.md"];

mod words {
    use roomia_i18n::t;

    pub fn no_vault() -> &'static str {
        t(
            "memory_read.no_vault",
            "No vault yet: run `roomia vault init`.",
        )
    }
    pub fn no_binary(error: &str) -> String {
        t("memory_read.no_binary", "No roomia binary: {error}").replace("{error}", error)
    }
    pub fn could_not_run(error: &str) -> String {
        t("memory_read.could_not_run", "could not run roomia: {error}").replace("{error}", error)
    }
    pub fn command_failed(what: &str) -> String {
        t("memory_read.command_failed", "{what} failed").replace("{what}", what)
    }
    pub fn could_not_create(path: &str, error: &str) -> String {
        t(
            "memory_read.could_not_create",
            "Could not create {path}: {error}",
        )
        .replace("{path}", path)
        .replace("{error}", error)
    }
    pub fn no_unused_filename() -> &'static str {
        t(
            "memory_read.no_unused_filename",
            "Could not find an unused user-note filename.",
        )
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
    pub fn only_user_notes() -> &'static str {
        t(
            "memory_read.only_user_notes",
            "Only notes directly inside the vault's user folder can be saved.",
        )
    }
    pub fn vault_gone() -> &'static str {
        t("memory_read.vault_gone", "The room vault no longer exists.")
    }
    pub fn room_folder_gone(path: &str) -> String {
        t(
            "memory_read.room_folder_gone",
            "The room folder {path} no longer exists.",
        )
        .replace("{path}", path)
    }
    pub fn leader_unknown_agent(agent: &str) -> String {
        t(
            "memory.leader_unknown_agent",
            "The leader recommended \"{agent}\", which is not available here.",
        )
        .replace("{agent}", agent)
    }
    pub fn leader_invalid_reply() -> &'static str {
        t(
            "memory.leader_invalid_reply",
            "Could not read a worker name from the leader's reply.",
        )
    }
    pub fn leader_codex_not_bound() -> &'static str {
        t(
            "memory.leader_codex_not_bound",
            "The Codex leader session is not bound yet.",
        )
    }
    pub fn leader_request_missing() -> &'static str {
        t(
            "memory.leader_request_missing",
            "The leader request is no longer recorded.",
        )
    }
}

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
        // Empty notes are hidden from the tab and stay on disk.
        .filter(|note| !note.note.is_unfilled())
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
        // Core lists no wiki page; the app shows them while the room has the wiki.
        if vault.wiki() {
            let rows = stat_walk(vault.root(), true);
            for row in rows.into_iter().filter(|row| is_wiki(&row.path)) {
                if let Ok(text) = fs::read_to_string(vault.root().join(&row.path)) {
                    notes.push(MemoryNote {
                        path: row.path,
                        note: Note::parse(&text),
                        state: Staleness::Fresh,
                    });
                }
            }
        }
        notes.sort_by(|a, b| a.path.cmp(&b.path));
    }
    let folders = seed_folders(notes.iter().map(|note| note.path.as_str()));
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
    let out = roomia_platform::programs::git()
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

/// The top folders that seed the map. The wiki's is left out, so turning the wiki on or off moves
/// no coast of the other lands.
fn seed_folders<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    paths
        .filter(|path| !is_wiki(path))
        .filter_map(|path| path.split_once('/').map(|(top, _)| top.to_owned()))
        .collect()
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

/// What the index sync of a [`refresh`] did with the disk index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexSync {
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
    /// The room's `[vault] wiki`: whether the wiki's pages are indexed and shown.
    wiki: bool,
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
            wiki: vault.wiki(),
        }
    }

    /// Whether a refresh at `level` leaves the index as it is: on Light the vault is not walked
    /// once there is an index, unless the wiki was turned on or off since it was built.
    fn skips_walk(&self, level: HardwareLevel) -> bool {
        !stat_walk_periodic(level) && vault_index::built_with_wiki(&self.path) == Some(self.wiki)
    }
}

/// Opens the Memory tab from the disk index (plan H12) without reading a single `.md`: a
/// [`Snapshot`] of body-less stubs plus their graph facts, so the map paints first. `Ok(None)`
/// when there is no index yet (the first [`refresh`] builds one) or no vault; `Err` when the
/// file is unusable (the next [`refresh`] rebuilds it). Either way the caller goes on with
/// [`refresh`], which always replaces this snapshot (`Snapshot::early`).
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
        // Nothing to paint early; the refresh of an empty vault costs nothing.
        return Ok(None);
    }
    let mut snapshot = snapshot_from_index(
        &index,
        vault.root(),
        &key,
        include_logs,
        vault.critical_paths(),
    );
    snapshot.early = true;
    snapshot.stamp = !snapshot.stamp;
    Ok(Some(snapshot))
}

/// Everything a snapshot from `index` depends on, hashed: the index body (every record, string
/// and list), the read options and the room settings. Equal stamps mean the snapshot would be
/// the same, so an unchanged vault costs no stub building.
fn index_stamp(
    index: &VaultIndex,
    root: &Path,
    key: &IndexKey,
    include_logs: bool,
    obsidian: bool,
    critical: &[String],
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    index.checksum().hash(&mut hasher);
    root.hash(&mut hasher);
    key.first_commit.hash(&mut hasher);
    key.wiki.hash(&mut hasher);
    include_logs.hash(&mut hasher);
    obsidian.hash(&mut hasher);
    critical.hash(&mut hasher);
    hasher.finish()
}

/// The index's notes as a [`Snapshot::from_index`], filtered and seeded the way [`read`] does.
fn snapshot_from_index(
    index: &VaultIndex,
    root: &Path,
    key: &IndexKey,
    include_logs: bool,
    critical: Vec<String>,
) -> Snapshot {
    let obsidian = find_obsidian().is_some();
    let stamp = index_stamp(index, root, key, include_logs, obsidian, &critical);
    let mut indexed = IndexedNotes {
        notes: Vec::with_capacity(index.len()),
        facts: Vec::with_capacity(index.len()),
        hashes: Vec::with_capacity(index.len()),
    };
    for note in index
        .notes()
        .filter(|note| include_logs || !is_log_path(note.path()))
        .filter(|note| !note.unfilled())
        // An index saved before the wiki was turned off still holds its pages.
        .filter(|note| key.wiki || !is_wiki(note.path()))
    {
        indexed.notes.push(stub_of(&note));
        indexed.facts.push(note.graph_note());
        indexed.hashes.push(note.content_hash());
    }
    let folders = seed_folders(indexed.notes.iter().map(|note| note.path.as_str()));
    Snapshot::from_index(
        root.to_owned(),
        indexed,
        obsidian,
        critical,
        map_seed(key.first_commit.as_deref(), &folders),
        stamp,
    )
}

/// A note as the snapshot keeps it: the frontmatter the index stores (schema 2), the indexed
/// title and staleness, no body.
fn stub_of(note: &NoteRef<'_>) -> MemoryNote {
    let frontmatter = note
        .front()
        .and_then(|block| Note::parse(block).frontmatter);
    stub_note(
        note.path().to_owned(),
        frontmatter,
        &note.title(),
        note.state(),
    )
}

/// The periodic read of the Memory tab: bring the disk index up to date and build the snapshot.
/// Under the index's writer lock it stats every note and rereads only what [`refresh_plan`]
/// names (`git diff` since HEAD, moved size or mtime, changed staleness in `states`); an
/// unchanged vault reads no `.md`. `Ok(None)` when the snapshot would keep stamp `previous`.
///
/// Without a cache folder, or when the index can be neither written nor opened, it falls back
/// to the full [`read`] and keeps only its stubs. On Light the periodic refresh does not stat
/// the vault: if the index exists the whole sync step is skipped and it returns `None`; the
/// first build and the first refresh after turning the wiki on or off always walk.
pub fn refresh(
    room_path: &Path,
    include_logs: bool,
    states: Option<&HashMap<String, Staleness>>,
    previous: Option<u64>,
    level: HardwareLevel,
) -> Result<Option<Snapshot>, String> {
    match vault_index::cache_root() {
        Some(cache) => refresh_in(room_path, include_logs, states, previous, &cache, level),
        None => refresh_by_full_read(room_path, include_logs, previous),
    }
}

fn refresh_in(
    room_path: &Path,
    include_logs: bool,
    states: Option<&HashMap<String, Staleness>>,
    previous: Option<u64>,
    cache_root: &Path,
    level: HardwareLevel,
) -> Result<Option<Snapshot>, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return refresh_by_full_read(room_path, include_logs, previous);
    }
    let key = IndexKey::of(&vault, cache_root);
    if key.skips_walk(level) {
        return Ok(None);
    }
    let empty = HashMap::new();
    let index = match sync_locked(&vault, &key, states.unwrap_or(&empty), level) {
        Ok((sync, Some(index))) => {
            if let IndexSync::Rebuilt {
                reason,
                write_error,
            } = sync
            {
                eprintln!("vault index rebuilt ({reason})");
                if let Some(error) = write_error {
                    eprintln!("vault index: {error}");
                }
            }
            index
        }
        // Another writer is busy with the file: read what it last saved.
        Ok((_, None)) => match VaultIndex::open(&key.path, &key.expect) {
            Ok(index) => index,
            Err(_) => return refresh_by_full_read(room_path, include_logs, previous),
        },
        Err(error) => {
            eprintln!("vault index: {error}; reading every note");
            return refresh_by_full_read(room_path, include_logs, previous);
        }
    };
    let critical = vault.critical_paths();
    let stamp = index_stamp(
        &index,
        vault.root(),
        &key,
        include_logs,
        find_obsidian().is_some(),
        &critical,
    );
    if previous == Some(stamp) {
        return Ok(None);
    }
    Ok(Some(snapshot_from_index(
        &index,
        vault.root(),
        &key,
        include_logs,
        critical,
    )))
}

/// The fallback without a usable index: the full read, every body, cut down to stubs at once.
fn refresh_by_full_read(
    room_path: &Path,
    include_logs: bool,
    previous: Option<u64>,
) -> Result<Option<Snapshot>, String> {
    let full = read(room_path, include_logs)?;
    if previous == Some(full.stamp) {
        return Ok(None);
    }
    Ok(Some(full.into_stubs()))
}

/// The staleness pass: core's full scan of the vault (`Vault::all_notes`), which reads every
/// note and compares its anchors with the project's code, reduced to each note's staleness.
/// The bodies it read are dropped before it returns. It is the one remaining full read; the
/// Memory tab runs it on a room's first refresh and then every `memory::STALENESS_EVERY`.
pub fn staleness(room_path: &Path) -> Result<HashMap<String, Staleness>, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    Ok(vault
        .all_notes(false)
        .map_err(|error| format!("{error:#}"))?
        .into_iter()
        .map(|note| (note.path, note.state))
        .collect())
}

/// What the file of the file note at `note` affects; `None` when it names no file. The first
/// call reads the whole project: run it off the UI thread.
pub fn affects(room_path: &Path, note: &str) -> Result<Option<Affects>, String> {
    let room = open_room(room_path)?;
    Vault::at(room.path(), &room.workspace())
        .affects(note)
        .map_err(|error| format!("{error:#}"))
}

/// Brings the disk index up to date (see [`refresh`]); the tests' entry point.
#[cfg(test)]
fn sync_index_in(
    room_path: &Path,
    states: &HashMap<String, Staleness>,
    cache_root: &Path,
    level: HardwareLevel,
) -> Result<IndexSync, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Err("no vault".into());
    }
    let key = IndexKey::of(&vault, cache_root);
    sync_locked(&vault, &key, states, level).map(|(sync, _)| sync)
}

/// Under the writer lock: open the file (missing or bad → rebuild from every note and save),
/// else read again only what [`refresh_plan`] names and save atomically. On Light, when the
/// index already exists, the whole sync step is skipped. Returns the index as it now is, or
/// `None` with [`IndexSync::Busy`] when another writer holds the lock.
fn sync_locked(
    vault: &Vault,
    key: &IndexKey,
    states: &HashMap<String, Staleness>,
    level: HardwareLevel,
) -> Result<(IndexSync, Option<VaultIndex>), String> {
    let Some(_lock) = IndexLock::try_acquire(&key.path)
        .map_err(|error| format!("cannot lock the vault index: {error}"))?
    else {
        return Ok((IndexSync::Busy, None));
    };
    // An empty stat walk would read as "all notes deleted", so the index is left alone.
    if key.skips_walk(level) {
        return Ok((IndexSync::Kept, None));
    }
    let root = vault.root();
    let rows = stat_walk(root, key.wiki);
    let folders = seed_folders(rows.iter().map(|row| row.path.as_str()));
    let meta = BuildMeta {
        app_version: key.expect.app_version.clone(),
        vault_id: key.expect.vault_id,
        head: git_head(root),
        built_at_ns: Utc::now().timestamp_nanos_opt().unwrap_or(0),
        map_seed: map_seed(key.first_commit.as_deref(), &folders),
        critical_hash: vault_index::critical_hash(&vault.critical_paths()),
        wiki: key.wiki,
    };
    let (index, opened) = vault_index::open_or_rebuild(&key.path, &key.expect, || {
        let mut source = DiskSource {
            root,
            states,
            old: None,
            wiki: key.wiki,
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
        let sync = IndexSync::Rebuilt {
            reason,
            write_error,
        };
        return Ok((sync, Some(index)));
    }
    let diff = needs_git_diff(index.header().meta.head.as_deref(), meta.head.as_deref())
        .and_then(|old| git_changed(root, old, meta.head.as_deref()?, key.wiki));
    match refresh_plan(&index, &meta, diff.as_deref(), &rows, states) {
        Refresh::Keep => Ok((IndexSync::Kept, Some(index))),
        Refresh::Update(changed) => {
            let mut source = DiskSource {
                root,
                states,
                old: Some(&index),
                wiki: key.wiki,
                reads: 0,
            };
            let (new, stats) = index
                .update(&meta, &changed, &mut source)
                .map_err(|error| error.to_string())?;
            vault_index::write_atomic(&key.path, &new)
                .map_err(|error| format!("cannot save the vault index: {error}"))?;
            Ok((IndexSync::Updated(stats), Some(new)))
        }
    }
}

/// The staleness of every note of a full read.
#[cfg(test)]
pub fn states_of(snapshot: &Snapshot) -> HashMap<String, Staleness> {
    snapshot
        .notes
        .iter()
        .map(|note| (note.path.clone(), note.state))
        .collect()
}

/// The day and agent pages "Update summaries" covers, all of them. Writes nothing. Blocking: call
/// it off the UI thread.
pub fn summary_counts(room_path: &Path) -> Result<(usize, usize), String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Err(words::no_vault().to_owned());
    }
    Ok(vault.rebuild_counts())
}

/// `roomia vault rebuild` for the Memory tab's button: writes the day and agent pages `selection`
/// takes again from the session notes and commits them. Runs no agent. Blocking: call it off the
/// UI thread.
pub fn rebuild_pages(
    room_path: &Path,
    selection: RebuildSelection,
) -> Result<RebuildReport, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Err(words::no_vault().to_owned());
    }
    vault
        .rebuild_selected(selection)
        .map_err(|error| format!("{error:#}"))
}

/// Builds what the garden plan reads when the room has no readable inventory: `roomia vault
/// inventory`, then `roomia vault scaffold --apply`. The scaffold writes notes, so without
/// `confirmed` `false` is returned and nothing runs. Calls no agent. Blocking: call it off the UI thread.
pub fn prepare_garden(
    binary: Result<PathBuf, String>,
    room_path: &Path,
    confirmed: bool,
) -> Result<bool, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    let file = room.path().join(roomia_core::vault::INVENTORY_FILE);
    // Without a vault, `garden_plan` says so.
    if !vault.exists() || inventory::load(&file).is_ok() {
        return Ok(true);
    }
    if !confirmed {
        return Ok(false);
    }
    let binary = binary.map_err(|error| words::no_binary(&error))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    run_cli(
        vault_command(&binary, room_path, &["inventory"]),
        "roomia vault inventory",
    )?;
    if let Err(error) = run_cli(
        vault_command(&binary, room_path, &["scaffold", "--apply"]),
        "roomia vault scaffold",
    ) {
        // The next click must run both steps again.
        let _ = fs::remove_file(&file);
        return Err(error);
    }
    Ok(true)
}

fn vault_command(binary: &Path, room: &Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .arg("vault")
        .args(args)
        .stdin(std::process::Stdio::null());
    command
}

/// The garden plan for the Memory tab's "Update notes" dialog: the batches `roomia vault
/// garden --plan --category ...` lists for the notes `selection` takes, each packet measured
/// once, today's spending and limit, and the agents routing `vault`. Calls no agent. Blocking:
/// call it off the UI thread.
pub fn garden_plan(
    room_path: &Path,
    selection: garden::GardenSelection,
) -> Result<GardenPlan, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Err(words::no_vault().to_owned());
    }
    let error = |error: anyhow::Error| format!("{error:#}");
    let found =
        inventory::load(&room.path().join(roomia_core::vault::INVENTORY_FILE)).map_err(error)?;
    let batches = vault
        .garden_plan_selected(&found, None, selection)
        .map_err(error)?;
    let costs = vault.garden_costs(&batches, &found).map_err(error)?;
    let ages = vault.plan_ages(&batches);
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let settings = roomia_core::route::Settings::load(room.path()).map_err(error)?;
    Ok(GardenPlan {
        costs,
        spent: garden::spent_on(room.path(), &date),
        limit: vault.garden_daily_tokens(),
        agents: garden::gardeners(&settings),
        order: garden::plan_order(&batches, &ages),
        refresh: batches
            .iter()
            .flat_map(|batch| &batch.items)
            .filter(|item| item.refresh)
            .count(),
    })
}

/// The writers and models the refresh card offers: the agents routing `vault` that this room
/// can call, and the pick saved for the room. Calls no agent. Blocking: call it off the UI
/// thread.
pub fn garden_pick(room_path: &Path) -> Result<GardenPick, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    let error = |error: anyhow::Error| format!("{error:#}");
    let settings = roomia_core::route::Settings::load(room.path()).map_err(error)?;
    let gardeners = garden::gardeners(&settings);
    let mut agents = garden::review_agents(&room).map_err(error)?;
    agents.retain(|agent| gardeners.contains(&agent.agent));
    mark_leader(&mut agents);
    Ok(GardenPick::new(
        agents,
        vault.garden_agent(),
        vault.garden_model(),
    ))
}

/// Saves the refresh card's pick under `[vault]` in the room's room.toml; no agent or no model
/// removes the key. Blocking: call it off the UI thread.
pub fn set_garden_writer(
    room_path: &Path,
    agent: Option<&str>,
    model: Option<&str>,
) -> Result<(), String> {
    set_room_keys(
        room_path,
        &[
            ("vault.garden_agent", agent.map(toml_edit::Value::from)),
            ("vault.garden_model", model.map(toml_edit::Value::from)),
        ],
    )
}

/// The plan for the Memory tab's "Verify notes" dialog: the notes never reviewed or
/// changed since their last review, in the garden's order, each packet measured, today's
/// spending and limit, and the agents the room can call (quotas read from disk). Calls no
/// agent. Blocking: call it off the UI thread.
pub fn review_plan(room_path: &Path) -> Result<ReviewPlan, String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    if !vault.exists() {
        return Err(words::no_vault().to_owned());
    }
    let error = |error: anyhow::Error| format!("{error:#}");
    let mut plan = vault.review_plan().map_err(error)?;
    plan.agents = garden::review_agents(&room).map_err(error)?;
    mark_leader(&mut plan.agents);
    Ok(plan)
}

/// Marks the account the leader session runs on, which is never the default pick.
fn mark_leader(agents: &mut [ReviewAgent]) {
    if let Some(leader) = std::env::var(roomia_core::instances::LEADER_VAR)
        .ok()
        .filter(|name| !name.is_empty())
    {
        for agent in agents.iter_mut().filter(|agent| agent.agent == leader) {
            agent.leader = true;
        }
    }
}

/// The Memory tab's wiki parts screen: the parts with their estimates and states, and the agents
/// to pick from. With the wiki off nothing is listed. Calls no agent. Blocking: call it off the
/// UI thread.
pub fn wiki_parts(room_path: &Path) -> Result<WikiRead, String> {
    let room = open_room(room_path)?;
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.wiki() {
        return Ok(WikiRead::Off);
    }
    let error = |error: anyhow::Error| format!("{error:#}");
    let options = inventory::Options {
        room: Some(room.path().to_owned()),
        ..Default::default()
    };
    // The record of what was written lies beside `vault-index.json`.
    let records = room.path().join(parts::RECORDS_FILE);
    let listing = parts::list(&workspace, &records, &options).map_err(error)?;
    let mut agents = garden::review_agents(&room).map_err(error)?;
    mark_leader(&mut agents);
    Ok(WikiRead::On {
        listing,
        agents,
        auto_update: vault.wiki_auto_update(),
        saved_agent: vault.wiki_agent(),
        saved_model: vault.wiki_model(),
    })
}

/// Writes one wiki setting of the room, under `[vault]` in its room.toml. Memory is not
/// affected. Blocking: call it off the UI thread.
pub fn set_wiki(room_path: &Path, change: &WikiChange) -> Result<(), String> {
    let text = |value: &str| Some(toml_edit::Value::from(value));
    let keys = match change {
        WikiChange::Wiki(on) => vec![("vault.wiki", Some(toml_edit::Value::from(*on)))],
        WikiChange::AutoUpdate(on) => {
            vec![("vault.wiki_auto_update", Some(toml_edit::Value::from(*on)))]
        }
        WikiChange::Agent(name) => {
            let room = open_room(room_path)?;
            let saved = Vault::at(room.path(), &room.workspace()).wiki_agent();
            let mut keys = Vec::new();
            // The model belongs to the agent it was picked for.
            if saved.as_deref() != Some(name.as_str()) {
                keys.push(("vault.wiki_model", None));
            }
            keys.push(("vault.wiki_agent", text(name)));
            keys
        }
        WikiChange::Model { agent, model } => vec![
            ("vault.wiki_agent", text(agent)),
            ("vault.wiki_model", model.as_deref().and_then(text)),
        ],
    };
    set_room_keys(room_path, &keys)
}

/// Writes each key of the room's room.toml in turn; `None` removes it.
fn set_room_keys(
    room_path: &Path,
    keys: &[(&str, Option<toml_edit::Value>)],
) -> Result<(), String> {
    let room = open_room(room_path)?;
    let config = room.path().join("room.toml");
    let check = |text: &str| {
        toml::from_str::<toml::Table>(text)
            .map(drop)
            .map_err(|error| error.to_string())
    };
    for (key, value) in keys {
        // Read again for each key: a save refuses a file that changed since it was read.
        let mut file = TomlFile::load(&config).map_err(|error| format!("{error:#}"))?;
        match value {
            Some(value) => file.set(key, value.clone(), check),
            None => file.unset(key, check),
        }
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Lines in the room's `vault-reviews.jsonl` now, so a review run reads only what it appends.
pub fn review_log_len(room_path: &Path) -> usize {
    metrics::reviews(room_path).len()
}

/// The reviews appended after the first `start`.
pub fn reviews_since(room_path: &Path, start: usize) -> Vec<ReviewRecord> {
    metrics::reviews(room_path)
        .into_iter()
        .skip(start)
        .collect()
}

fn review_command(
    binary: &Path,
    room: &Path,
    run: &super::memory::ReviewRun,
) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["vault", "review", "--apply", "--count"])
        .arg(run.count.to_string())
        .args(["--agent", &run.agent]);
    if let Some(model) = &run.model {
        command.args(["--model", model]);
    }
    if let Some(categories) = category_flag(&[
        (run.selection.never, "never"),
        (run.selection.changed, "changed"),
    ]) {
        command.arg("--category").arg(categories);
    }
    command.stdin(std::process::Stdio::null());
    command
}

/// The counts on `Review done: X reviewed, Y failed, ...`, the last line of `roomia vault
/// review --apply`.
fn review_done(stdout: &str) -> Option<(usize, usize)> {
    let line = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("Review done: "))?;
    let (reviewed, rest) = line.split_once(" reviewed, ")?;
    let failed = rest.split_whitespace().next()?;
    Some((reviewed.parse().ok()?, failed.parse().ok()?))
}

/// `roomia vault review --apply --count N --agent A [--model M]` for the review card's Run.
/// Returns the notes reviewed and failed. Blocking for the whole run: call it off the UI thread.
pub fn run_review(
    binary: Result<PathBuf, String>,
    room_path: &Path,
    run: &super::memory::ReviewRun,
    log_start: usize,
) -> Result<(usize, usize), String> {
    let binary = binary.map_err(|error| words::no_binary(&error))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let stdout = run_cli(
        review_command(&binary, room_path, run),
        "roomia vault review",
    )?;
    Ok(review_done(&stdout).unwrap_or_else(|| {
        let done = reviews_since(room_path, log_start).len();
        (done, run.count.saturating_sub(done))
    }))
}

/// Runs a roomia command to its end: its standard output, or the last error line.
fn run_cli(mut command: std::process::Command, what: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| words::could_not_run(&error.to_string()))?;
    if !output.status.success() {
        return Err(error_line(&String::from_utf8_lossy(&output.stderr), what));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The last `Error` line of a failed command, or its last line with text.
fn error_line(stderr: &str, what: &str) -> String {
    stderr
        .lines()
        .rev()
        .find(|line| line.starts_with("Error"))
        .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
        .map(|line| line.trim_start_matches("Error: ").to_owned())
        .unwrap_or_else(|| words::command_failed(what))
}

fn explain_command(
    binary: &Path,
    room: &Path,
    agent: &str,
    model: Option<&str>,
    parts: &[String],
) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["vault", "explain", "--apply", "--stop-on-stdin", "--agent"])
        .arg(agent);
    if let Some(model) = model {
        command.args(["--model", model]);
    }
    command
        .args(parts.iter().map(|part| format!("--part={part}")))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command
}

/// The last line of `roomia vault explain --apply`: `Explain done|stopped: A calls made, B left,
/// C pages written, D claims filed`.
fn explain_done(line: &str) -> Option<ExplainDone> {
    let (stopped, rest) = match line.strip_prefix("Explain done: ") {
        Some(rest) => (false, rest),
        None => (true, line.strip_prefix("Explain stopped: ")?),
    };
    let mut counts = rest.split(", ").map(|count| {
        count
            .split_whitespace()
            .next()
            .and_then(|number| number.parse::<usize>().ok())
    });
    Some(ExplainDone {
        stopped,
        made: counts.next()??,
        left: counts.next()??,
        pages: counts.next()??,
        claims: counts.next()??,
    })
}

/// `roomia vault explain --apply` for Generate. The request's control gets each printed line and
/// holds the command's standard input, which a stop closes. Blocking for the whole run: call it
/// off the UI thread.
pub fn run_explain(
    binary: Result<PathBuf, String>,
    room_path: &Path,
    request: &ExplainRequest,
) -> Result<ExplainDone, String> {
    const WHAT: &str = "roomia vault explain";
    let binary = binary.map_err(|error| words::no_binary(&error))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let model = request.model.as_deref();
    let mut child = explain_command(&binary, room_path, &request.agent, model, &request.parts)
        .spawn()
        .map_err(|error| words::could_not_run(&error.to_string()))?;
    if let Some(stdin) = child.stdin.take() {
        request.control.hold(stdin);
    }
    // Read aside, so a command that writes much of it cannot block on a full pipe.
    let errors = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    });
    let mut done = None;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            request.control.line(&line);
            done = explain_done(&line).or(done);
        }
    }
    let status = child
        .wait()
        .map_err(|error| words::could_not_run(&error.to_string()))?;
    if !status.success() {
        let errors = errors.and_then(|thread| thread.join().ok());
        return Err(error_line(&errors.unwrap_or_default(), WHAT));
    }
    done.ok_or_else(|| words::command_failed(WHAT))
}

/// Lines in the room's garden log now, so a refresh reads only the runs it appends.
pub fn garden_log_len(room_path: &Path) -> usize {
    garden::runs(room_path).len()
}

/// The garden log runs appended after the first `start`.
pub fn garden_runs_since(room_path: &Path, start: usize) -> Vec<GardenRun> {
    garden::runs(room_path).into_iter().skip(start).collect()
}

/// The `--category` value of the names a selection takes; `None` when it takes all of them, so
/// the CLI gets no flag and selects the same notes.
fn category_flag(names: &[(bool, &str)]) -> Option<String> {
    let taken: Vec<&str> = names
        .iter()
        .filter(|(taken, _)| *taken)
        .map(|(_, name)| *name)
        .collect();
    (taken.len() < names.len()).then(|| taken.join(","))
}

/// `writer` is the picked gardener and its model; a model is never passed without one.
fn garden_command(
    binary: &Path,
    room: &Path,
    count: usize,
    selection: garden::GardenSelection,
    writer: Option<(&str, Option<&str>)>,
) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["vault", "garden", "--apply", "--count"])
        .arg(count.to_string())
        .stdin(std::process::Stdio::null());
    if let Some(categories) =
        category_flag(&[(selection.empty, "empty"), (selection.stale, "stale")])
    {
        command.arg("--category").arg(categories);
    }
    if let Some((agent, model)) = writer {
        command.args(["--agent", agent]);
        if let Some(model) = model {
            command.args(["--model", model]);
        }
    }
    command
}

/// The counts on `Garden done: X filed, Y left as they were`, the last line of `roomia vault
/// garden --apply`.
fn garden_done(stdout: &str) -> Option<(usize, usize)> {
    let line = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("Garden done: "))?;
    let (filed, rest) = line.split_once(" filed, ")?;
    let failed = rest.split_whitespace().next()?;
    Some((filed.parse().ok()?, failed.parse().ok()?))
}

/// `roomia vault garden --apply --count N [--category ...] [--agent A [--model M]]` for the
/// card's Run: the agents write the first `count` notes of the plan for `selection` through the
/// CLI's own apply path. Returns the notes filed and failed. Blocking for the whole run: call it
/// off the UI thread.
pub fn run_garden(
    binary: Result<PathBuf, String>,
    room_path: &Path,
    count: usize,
    selection: garden::GardenSelection,
    writer: Option<(&str, Option<&str>)>,
    log_start: usize,
) -> Result<(usize, usize), String> {
    let binary = binary.map_err(|error| words::no_binary(&error))?;
    let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
    let stdout = run_cli(
        garden_command(&binary, room_path, count, selection, writer),
        "roomia vault garden",
    )?;
    Ok(garden_done(&stdout).unwrap_or_else(|| {
        super::memory::refresh_outcome(&garden_runs_since(room_path, log_start))
    }))
}

pub fn create_user_note(room_path: &Path, title: Option<&str>) -> Result<String, String> {
    let room = open_room(room_path)?;
    let workspace = room.workspace();
    let vault = if Vault::at(room.path(), &workspace).exists() {
        Vault::at(room.path(), &workspace)
    } else {
        Vault::init(room.path(), &workspace).map_err(|error| format!("{error:#}"))?
    };
    let user_dir = vault.root().join("user");
    fs::create_dir_all(&user_dir).map_err(|error| {
        words::could_not_create(&user_dir.display().to_string(), &error.to_string())
    })?;
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        return titled_note_name(&user_dir, title);
    }
    // The person reads the name, so it carries their clock.
    let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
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
                return Err(words::could_not_create(
                    &path.display().to_string(),
                    &error.to_string(),
                ));
            }
        }
    }
    Err(words::no_unused_filename().into())
}

/// The file name for a note titled `title`: its slug, or `slug-2`, `slug-3`... when taken.
fn titled_note_name(user_dir: &Path, title: &str) -> Result<String, String> {
    // A cut can land on a joining dash.
    let stem = slug(title);
    let stem = stem.chars().take(100).collect::<String>();
    let stem = stem.trim_end_matches('-');
    for number in 1..=100 {
        let name = if number == 1 {
            format!("{stem}.md")
        } else {
            format!("{stem}-{number}.md")
        };
        let path = user_dir.join(&name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(format!("user/{name}")),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(words::could_not_create(
                    &path.display().to_string(),
                    &error.to_string(),
                ));
            }
        }
    }
    Err(words::no_unused_filename().into())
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
        Ok(meta) if meta.is_file() && meta.len() == 0 => {
            fs::remove_file(&path).map(|()| true).map_err(|error| {
                words::could_not_remove(&path.display().to_string(), &error.to_string())
            })
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(words::could_not_read(
            &path.display().to_string(),
            &error.to_string(),
        )),
    }
}

pub fn save_user_note(room_path: &Path, relative: &str, content: &str) -> Result<(), String> {
    if !is_user_note(relative) {
        return Err(words::only_user_notes().into());
    }
    let room = open_room(room_path)?;
    let workspace = room.workspace();
    let vault = Vault::at(room.path(), &workspace);
    if !vault.exists() {
        return Err(words::vault_gone().into());
    }
    vault
        .save_user_note(NoteActor::User, relative, content)
        .map_err(|error| format!("{error:#}"))
}

/// Appends the user's comment to the note at `relative`, as `roomia note comment` does.
pub fn comment_note(room_path: &Path, relative: &str, text: &str) -> Result<(), String> {
    let room = open_room(room_path)?;
    let vault = Vault::at(room.path(), &room.workspace());
    // `change_note` reports success without a vault, and the comment would be lost.
    if !vault.exists() {
        return Err(words::vault_gone().into());
    }
    vault
        .change_note(
            NoteActor::User,
            relative,
            NoteChange::Comment(text.to_owned()),
        )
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
        return Err(words::room_folder_gone(&path.display().to_string()));
    }
    Room::open(path).map_err(|error| format!("{error:#}"))
}

/// Prefix the leader uses to return a machine-readable worker recommendation.
pub const WORKER_PICK_MARKER: &str = "ROOMIA_WORKER_PICK:";

static LEADER_PICK_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Which Memory vault dialog is asking the running leader to recommend a worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LeaderPickKind {
    Refresh,
    Review,
}

impl LeaderPickKind {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Refresh => "refresh",
            Self::Review => "review",
        }
    }
}

/// The worker recommendation returned by the running leader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaderSuggestion {
    pub agent: String,
    pub model: Option<String>,
    pub reason: Option<String>,
}

/// State of a leader-assisted worker selection for one Memory dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LeaderPickState {
    /// Automatic routing or an explicit worker is selected.
    #[default]
    Idle,
    /// Submitting or delivering the session-bound request to the running leader.
    Sending { request_id: Option<String> },
    /// The leader session acknowledged the request; waiting for its recommendation.
    Waiting { request_id: String },
    /// The leader session was unavailable or the request could not be completed.
    Unavailable {
        request_id: Option<String>,
        reason: String,
    },
    /// Delivery could not be confirmed; do not resend automatically.
    Ambiguous { request_id: String, reason: String },
    /// The leader replied; waiting for the person to confirm before anything starts.
    Proposed {
        request_id: String,
        suggestion: LeaderSuggestion,
    },
    /// The person confirmed the leader's recommendation.
    Confirmed(LeaderSuggestion),
}

impl LeaderPickState {
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    /// True whenever leader-assisted selection has not been confirmed yet, so Start stays blocked.
    pub fn blocks_start(&self) -> bool {
        !matches!(self, Self::Idle | Self::Confirmed(_))
    }

    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::Sending { request_id } | Self::Unavailable { request_id, .. } => {
                request_id.as_deref()
            }
            Self::Waiting { request_id }
            | Self::Ambiguous { request_id, .. }
            | Self::Proposed { request_id, .. } => Some(request_id.as_str()),
            Self::Idle | Self::Confirmed(_) => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct LeaderPickSlot {
    revision: u64,
    state: LeaderPickState,
}

static LEADER_PICKS: OnceLock<Mutex<HashMap<(PathBuf, LeaderPickKind), LeaderPickSlot>>> =
    OnceLock::new();

fn leader_picks() -> &'static Mutex<HashMap<(PathBuf, LeaderPickKind), LeaderPickSlot>> {
    LEADER_PICKS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn leader_pick_state(room: &Path, kind: LeaderPickKind) -> LeaderPickState {
    let map = leader_picks()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    map.get(&(room.to_path_buf(), kind))
        .map(|slot| slot.state.clone())
        .unwrap_or_default()
}

pub fn clear_leader_pick(room: &Path, kind: LeaderPickKind) {
    let mut map = leader_picks()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let slot = map.entry((room.to_path_buf(), kind)).or_default();
    slot.revision = slot.revision.wrapping_add(1);
    slot.state = LeaderPickState::Idle;
}

pub fn start_leader_pick(room: &Path, kind: LeaderPickKind) -> u64 {
    let mut map = leader_picks()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let slot = map.entry((room.to_path_buf(), kind)).or_default();
    slot.revision = slot.revision.wrapping_add(1);
    slot.state = LeaderPickState::Sending { request_id: None };
    slot.revision
}

pub fn update_leader_pick(
    room: &Path,
    kind: LeaderPickKind,
    revision: u64,
    state: LeaderPickState,
) -> bool {
    let mut map = leader_picks()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some(slot) = map.get_mut(&(room.to_path_buf(), kind)) else {
        return false;
    };
    if slot.revision != revision {
        return false;
    }
    slot.state = state;
    true
}

pub fn leader_pick_is_current(room: &Path, kind: LeaderPickKind, revision: u64) -> bool {
    let map = leader_picks()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    map.get(&(room.to_path_buf(), kind))
        .is_some_and(|slot| slot.revision == revision)
}

pub fn confirm_leader_pick(room: &Path, kind: LeaderPickKind) -> Option<LeaderSuggestion> {
    let mut map = leader_picks()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let slot = map.get_mut(&(room.to_path_buf(), kind))?;
    let LeaderPickState::Proposed { suggestion, .. } = &slot.state else {
        return None;
    };
    let confirmed = suggestion.clone();
    slot.revision = slot.revision.wrapping_add(1);
    slot.state = LeaderPickState::Confirmed(confirmed.clone());
    Some(confirmed)
}

/// Summary of the pending Memory operation sent to the running leader.
#[derive(Clone, Debug)]
pub struct LeaderPickContext {
    pub kind: LeaderPickKind,
    pub notes: usize,
    pub categories: String,
    pub estimated_tokens: u64,
    pub estimated_calls: usize,
    pub budget_left: u64,
    pub agents: Vec<ReviewAgent>,
}

/// Builds the session-bound prompt asking the running leader to recommend a worker.
pub fn build_worker_pick_prompt(ctx: &LeaderPickContext) -> String {
    let task = match ctx.kind {
        LeaderPickKind::Refresh => "update vault notes (Memory refresh)",
        LeaderPickKind::Review => "verify vault notes (Memory review)",
    };
    let mut lines = vec![
        format!("Choose one worker to {task}."),
        format!(
            "Scope: {} notes ({}), estimated {} tokens in {} calls, {} tokens left in today's budget.",
            ctx.notes, ctx.categories, ctx.estimated_tokens, ctx.estimated_calls, ctx.budget_left
        ),
        "Available workers:".to_owned(),
    ];
    for agent in &ctx.agents {
        let mut flags = Vec::new();
        if !agent.quota_left {
            flags.push("no quota");
        }
        if agent.leader {
            flags.push("leader");
        }
        let mut models = Vec::new();
        for model in agent.model.iter().chain(&agent.models) {
            if !models.iter().any(|seen| seen == model) {
                models.push(model.clone());
            }
        }
        let flag_text = if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(", "))
        };
        let model_text = if models.is_empty() {
            "models: CLI default".to_owned()
        } else {
            format!("models: {}", models.join(", "))
        };
        lines.push(format!("- {}{} ({})", agent.agent, flag_text, model_text));
    }
    lines.push(
        "Do not run any command or start the refresh/review yourself. The user will confirm first."
            .to_owned(),
    );
    lines.push(format!(
        "Reply with one line in this exact format:\n{WORKER_PICK_MARKER} agent=<name> model=<model-or-default> reason=<short reason>"
    ));
    lines.join("\n")
}

/// Parses a leader reply for `ROOMIA_WORKER_PICK: agent=... [model=...] [reason=...]`.
/// Returns `None` when the marker is not present yet.
pub fn parse_worker_pick_reply(
    text: &str,
    agents: &[ReviewAgent],
) -> Option<Result<LeaderSuggestion, String>> {
    let payload = text.lines().rev().find_map(|line| {
        line.find(WORKER_PICK_MARKER)
            .map(|idx| &line[idx + WORKER_PICK_MARKER.len()..])
    })?;
    let payload = payload.trim();
    if payload.is_empty() {
        return Some(Err(words::leader_invalid_reply().to_owned()));
    }
    let mut agent_raw: Option<String> = None;
    let mut model_raw: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut rest = payload;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("reason=") {
            let trimmed = after.trim().trim_matches('`').trim();
            if !trimmed.is_empty() {
                reason = Some(trimmed.to_owned());
            }
            break;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        rest = &rest[end..];
        if let Some(value) = token.strip_prefix("agent=") {
            agent_raw = Some(clean_pick_token(value));
        } else if let Some(value) = token.strip_prefix("model=") {
            model_raw = Some(clean_pick_token(value));
        }
    }
    let Some(agent_name) = agent_raw.filter(|name| !name.is_empty()) else {
        return Some(Err(words::leader_invalid_reply().to_owned()));
    };
    let Some(matched) = agents
        .iter()
        .find(|candidate| candidate.agent.eq_ignore_ascii_case(&agent_name))
    else {
        return Some(Err(words::leader_unknown_agent(&agent_name)));
    };
    let model = model_raw.and_then(|value| {
        let lower = value.to_ascii_lowercase();
        if value.is_empty() || matches!(lower.as_str(), "default" | "none" | "-" | "cli" | "auto") {
            None
        } else {
            Some(value)
        }
    });
    Some(Ok(LeaderSuggestion {
        agent: matched.agent.clone(),
        model,
        reason,
    }))
}

fn clean_pick_token(raw: &str) -> String {
    raw.trim()
        .trim_matches(|ch| matches!(ch, '"' | '\'' | '`' | ',' | ';'))
        .to_owned()
}

pub fn next_leader_pick_id(kind: LeaderPickKind) -> String {
    let seq = LEADER_PICK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let millis = Utc::now().timestamp_millis();
    format!("memory-{}-{millis}-{seq}", kind.slug())
}

pub fn submit_leader_pick(
    room: &Path,
    id: &str,
    target: Target,
    prompt: &str,
) -> Result<LeaderRequest, String> {
    let store = Store::new(room);
    match store.submit(id, target, prompt, Utc::now()) {
        Ok(leader_input::Submitted::New(req) | leader_input::Submitted::Duplicate(req)) => Ok(req),
        Err(error) => Err(error.to_string()),
    }
}

pub fn leader_input_state(room: &Path, id: &str) -> Result<LeaderInputState, String> {
    let store = Store::new(room);
    let _ = store.expire(Utc::now());
    let requests = store.requests().map_err(|error| error.to_string())?;
    requests
        .into_iter()
        .find(|request| request.id == id)
        .map(|request| request.state)
        .ok_or_else(|| words::leader_request_missing().to_owned())
}

pub fn dismiss_leader_pick(room: &Path, id: &str) -> Result<(), String> {
    let store = Store::new(room);
    match store.dismiss(id, Utc::now()) {
        Ok(_) | Err(leader_input::Error::Unknown { .. }) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Resolves the live Codex leader's session-bound `Target` and `CODEX_HOME` from the room registry.
pub fn codex_leader_target(
    room: &Path,
    expected_generation: u64,
) -> Result<(Target, Option<PathBuf>), String> {
    let registry = Registry::load(room).map_err(|error| format!("{error:#}"))?;
    let Some(reg) = registry.active(LEADER_RECIPIENT).filter(|r| {
        r.room == room
            && r.program == "codex"
            && r.generation == expected_generation
            && r.session_id
                .as_deref()
                .is_some_and(|sid| !sid.trim().is_empty())
    }) else {
        return Err(words::leader_codex_not_bound().to_owned());
    };
    let target = Target {
        program: "codex".to_owned(),
        session_id: reg.session_id.clone().unwrap_or_default(),
        generation: reg.generation,
    };
    Ok((target, reg.codex_home.clone()))
}

pub fn deliver_codex_pick(
    room: &Path,
    id: &str,
    target: &Target,
) -> Result<LeaderRequest, leader_input::Error> {
    leader_input::codex::deliver(&Store::new(room), id, target)
}

/// Watches the active leader session's transcript/rollout for a `ROOMIA_WORKER_PICK:` reply
/// appended after the request was submitted.
pub enum LeaderReplyWatch {
    Claude {
        path: PathBuf,
        from: u64,
        offset: Option<u64>,
        parse: ChatParseState,
    },
    Codex {
        codex_home: Option<PathBuf>,
        session_id: String,
        path: Option<PathBuf>,
        offset: u64,
    },
}

impl LeaderReplyWatch {
    pub fn claude(path: PathBuf) -> Self {
        let from = fs::symlink_metadata(&path).map_or(0, |meta| meta.len());
        Self::Claude {
            path,
            from,
            offset: None,
            parse: ChatParseState::new("leader-worker-pick"),
        }
    }

    pub fn codex(codex_home: Option<PathBuf>, session_id: String) -> Self {
        let path = find_codex_rollout(codex_home.as_deref(), &session_id);
        let offset = path
            .as_ref()
            .and_then(|p| fs::symlink_metadata(p).ok())
            .map_or(0, |meta| meta.len());
        Self::Codex {
            codex_home,
            session_id,
            path,
            offset,
        }
    }

    /// Reads any new assistant message texts appended since the last poll (newest first).
    pub fn poll_texts(&mut self) -> Vec<String> {
        match self {
            Self::Claude {
                path,
                from,
                offset,
                parse,
            } => {
                let start = match *offset {
                    Some(pos) => pos,
                    None => match line_start(path, *from) {
                        Ok(Some(pos)) => pos,
                        _ => return Vec::new(),
                    },
                };
                let Ok(chunk) = read_transcript(path, parse, start) else {
                    return Vec::new();
                };
                *offset = Some(chunk.next_offset);
                chunk
                    .items
                    .iter()
                    .rev()
                    .filter_map(|item| match &item.kind {
                        ChatKind::AgentMessage { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect()
            }
            Self::Codex {
                codex_home,
                session_id,
                path,
                offset,
            } => {
                if path.is_none() {
                    *path = find_codex_rollout(codex_home.as_deref(), session_id);
                }
                let Some(rollout) = path.as_ref() else {
                    return Vec::new();
                };
                let Some((mut texts, next_offset)) = read_codex_assistant_texts(rollout, *offset)
                else {
                    return Vec::new();
                };
                *offset = next_offset;
                texts.reverse();
                texts
            }
        }
    }

    pub fn poll(&mut self, agents: &[ReviewAgent]) -> Option<Result<LeaderSuggestion, String>> {
        for text in self.poll_texts() {
            if let Some(parsed) = parse_worker_pick_reply(&text, agents) {
                return Some(parsed);
            }
        }
        None
    }
}

fn collect_codex_rollouts(dir: &Path, out: &mut Vec<(std::time::SystemTime, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_codex_rollouts(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-"))
            && let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
        {
            out.push((modified, path));
        }
    }
}

fn find_codex_rollout(codex_home: Option<&Path>, session_id: &str) -> Option<PathBuf> {
    let sessions = wake_codex::sessions_dir(codex_home)?;
    let mut files = Vec::new();
    collect_codex_rollouts(&sessions, &mut files);
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in files {
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let mut first = String::new();
        if BufReader::new(file).read_line(&mut first).is_err() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&first) else {
            continue;
        };
        if value["type"].as_str() == Some("session_meta")
            && value["payload"]["id"].as_str() == Some(session_id)
        {
            return Some(path);
        }
    }
    None
}

fn read_codex_assistant_texts(path: &Path, offset: u64) -> Option<(Vec<String>, u64)> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= offset {
        return Some((Vec::new(), offset));
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut pos = offset;
    let mut line = String::new();
    let mut texts = Vec::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).ok()?;
        if read == 0 {
            break;
        }
        if !line.ends_with('\n') {
            break;
        }
        pos += read as u64;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match value["type"].as_str() {
            Some("event_msg") if value["payload"]["type"].as_str() == Some("agent_message") => {
                if let Some(msg) = value["payload"]["message"].as_str() {
                    texts.push(msg.to_owned());
                }
            }
            Some("response_item") if value["payload"]["role"].as_str() == Some("assistant") => {
                if let Some(parts) = value["payload"]["content"].as_array() {
                    let combined: String = parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !combined.is_empty() {
                        texts.push(combined);
                    }
                }
            }
            _ => {}
        }
    }
    Some((texts, pos))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use roomia_core::vault::garden::{self, ReviewSelection};

    #[test]
    fn garden_command_runs_the_cli_apply_path_for_count_notes() {
        // The room, the note count, the picked agent and model, and the arguments after those.
        for (room, count, writer, picked) in [
            ("/work/room x", 1_000, None, &[][..]),
            (
                "/work/room",
                8,
                Some(("cheap", None)),
                &["--agent", "cheap"][..],
            ),
            (
                "/work/room",
                8,
                Some(("cheap", Some("small"))),
                &["--agent", "cheap", "--model", "small"][..],
            ),
        ] {
            let command = super::garden_command(
                std::path::Path::new("/opt/roomia"),
                std::path::Path::new(room),
                count,
                garden::GardenSelection::default(),
                writer,
            );
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let count = count.to_string();
            let mut expected = vec![
                "--room", room, "vault", "garden", "--apply", "--count", &count,
            ];
            expected.extend_from_slice(picked);
            assert_eq!(args, expected);
        }
    }

    #[test]
    fn the_chosen_garden_and_review_categories_are_the_cli_flags() {
        let flag = ["--category".to_owned(), "stale".to_owned()];
        let garden_args = |selection| {
            super::garden_command(
                std::path::Path::new("/opt/roomia"),
                std::path::Path::new("/work/room"),
                8,
                selection,
                None,
            )
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
        };
        let stale_only = garden::GardenSelection {
            empty: false,
            stale: true,
        };
        assert!(garden_args(stale_only).ends_with(&flag));
        assert!(
            !garden_args(garden::GardenSelection::default())
                .iter()
                .any(|arg| arg == "--category")
        );

        let review = |selection| crate::state::memory::ReviewRun {
            count: 2,
            agent: "auto".into(),
            model: None,
            selection,
        };
        let never_only = ReviewSelection {
            never: true,
            changed: false,
        };
        let path = std::path::Path::new("/work/room");
        let command = super::review_command(
            std::path::Path::new("/opt/roomia"),
            path,
            &review(never_only),
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.ends_with(&["--category".to_owned(), "never".to_owned()]));
        let command = super::review_command(
            std::path::Path::new("/opt/roomia"),
            path,
            &review(ReviewSelection::default()),
        );
        assert!(!command.get_args().any(|arg| arg == "--category"));
    }

    #[test]
    fn explain_command_runs_the_cli_apply_path_for_the_parts() {
        // The picked model, the parts, and the arguments after the agent.
        for (model, parts, rest) in [
            (
                None,
                &["crates/core", "."][..],
                &["--part=crates/core", "--part=."][..],
            ),
            (
                Some("small"),
                &["."][..],
                &["--model", "small", "--part=."][..],
            ),
        ] {
            let parts: Vec<String> = parts.iter().map(|part| (*part).to_owned()).collect();
            let command = super::explain_command(
                std::path::Path::new("/opt/roomia"),
                std::path::Path::new("/work/room"),
                "codex",
                model,
                &parts,
            );
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let mut expected = vec![
                "--room",
                "/work/room",
                "vault",
                "explain",
                "--apply",
                "--stop-on-stdin",
                "--agent",
                "codex",
            ];
            expected.extend_from_slice(rest);
            assert_eq!(args, expected);
        }
    }

    #[test]
    fn a_new_wiki_agent_drops_the_saved_model() -> anyhow::Result<()> {
        use super::{WikiChange, set_wiki};

        let temp = tempfile::tempdir()?;
        let room = roomia_core::room::Room::init(temp.path().join("room"))?;
        let vault = roomia_core::vault::Vault::at(room.path(), &room.workspace());
        let model = WikiChange::Model {
            agent: "one".into(),
            model: Some("small".into()),
        };
        set_wiki(room.path(), &model).map_err(anyhow::Error::msg)?;
        set_wiki(room.path(), &WikiChange::Agent("one".into())).map_err(anyhow::Error::msg)?;
        assert_eq!(vault.wiki_model().as_deref(), Some("small"));
        set_wiki(room.path(), &WikiChange::Agent("two".into())).map_err(anyhow::Error::msg)?;
        assert_eq!(vault.wiki_agent().as_deref(), Some("two"));
        assert_eq!(vault.wiki_model(), None);
        Ok(())
    }

    #[test]
    fn the_last_explain_line_gives_the_counts() {
        let line = "Explain stopped: 2 calls made, 3 left, 4 pages written, 5 claims filed";
        let done = super::ExplainDone {
            stopped: true,
            made: 2,
            left: 3,
            pages: 4,
            claims: 5,
        };
        assert_eq!(super::explain_done(line), Some(done));
        assert_eq!(super::explain_done("Explain call 1 of 2: 3 files"), None);
    }

    #[test]
    fn review_command_runs_the_cli_review_for_count_agent_and_model() {
        let run = crate::state::memory::ReviewRun {
            count: 25,
            agent: "claude2".into(),
            model: Some("opus".into()),
            selection: ReviewSelection::default(),
        };
        let command = super::review_command(
            std::path::Path::new("/opt/roomia"),
            std::path::Path::new("/work/room"),
            &run,
        );
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            [
                "--room",
                "/work/room",
                "vault",
                "review",
                "--apply",
                "--count",
                "25",
                "--agent",
                "claude2",
                "--model",
                "opus"
            ]
        );
        let no_model = crate::state::memory::ReviewRun { model: None, ..run };
        let command = super::review_command(
            std::path::Path::new("/opt/roomia"),
            std::path::Path::new("/work/room"),
            &no_model,
        );
        assert!(!command.get_args().any(|arg| arg == "--model"));
    }

    #[test]
    fn review_done_reads_the_last_line() {
        let out = "Review: 9 pending (5 never reviewed, 4 changed since), 1 current; today 0 of 300000 tokens spent.\n\
                   Review done: 7 reviewed, 2 failed, 5 verified, 1 queued again; today 9000 of 300000 tokens spent.\n";
        assert_eq!(super::review_done(out), Some((7, 2)));
        assert_eq!(super::review_done("nothing"), None);
    }

    #[test]
    fn garden_done_reads_the_last_line() {
        let out = "Garden: 2 batches, 9 notes; today 0 of 300000 tokens spent.\n\
                   Garden done: 7 filed, 2 left as they were; today 9000 of 300000 tokens spent. Log: x\n";
        assert_eq!(super::garden_done(out), Some((7, 2)));
        assert_eq!(super::garden_done("nothing here"), None);
    }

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

    use crate::state::hardware::HardwareLevel;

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
        let relative = create_user_note(&room_path, None).unwrap();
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
    fn a_titled_note_gets_a_slug_name_and_a_number_when_taken() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        let room = Room::open(&room_path).unwrap();
        let root = Vault::at(&room_path, &room.workspace()).root().to_owned();

        let first = create_user_note(&room_path, Some("My Note!")).unwrap();
        assert_eq!(first, "user/my-note.md");
        assert!(root.join(&first).is_file());
        // The same title again takes the next number.
        let second = create_user_note(&room_path, Some("my note")).unwrap();
        assert_eq!(second, "user/my-note-2.md");
        // Accents fold and unsafe characters split words.
        let accented = create_user_note(&room_path, Some("  Café: au lait?  ")).unwrap();
        assert_eq!(accented, "user/cafe-au-lait.md");
        // An empty or missing title keeps the clock name.
        for title in [Some("   "), None] {
            let relative = create_user_note(&room_path, title).unwrap();
            assert!(relative.starts_with("user/note-"));
            assert!(relative.ends_with(".md"));
        }
    }

    #[test]
    fn refuses_paths_outside_the_user_folder() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        assert!(save_user_note(&room_path, "../knowledge/agent.md", "x").is_err());
        assert!(save_user_note(&room_path, "user/nested/note.md", "x").is_err());
    }

    #[test]
    fn a_comment_needs_a_vault_and_a_note_that_takes_it() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        assert!(comment_note(&room_path, "decisions/a.md", "x").is_err());
        let relative = create_user_note(&room_path, None).unwrap();
        assert!(comment_note(&room_path, &relative, "x").is_err());
    }

    #[test]
    fn closing_an_unsaved_new_note_removes_only_an_empty_file() {
        let temp = tempfile::tempdir().unwrap();
        let (_project, room_path) = test_room(temp.path());
        let room = Room::open(&room_path).unwrap();
        let root = Vault::at(&room_path, &room.workspace()).root().to_owned();

        let empty = create_user_note(&room_path, None).unwrap();
        assert_eq!(discard_empty_note(&room_path, &empty), Ok(true));
        assert!(!root.join(&empty).exists());
        // Already gone: nothing to do.
        assert_eq!(discard_empty_note(&room_path, &empty), Ok(false));

        // Text written to the file by another program stays.
        let written = create_user_note(&room_path, None).unwrap();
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
        for row in crate::state::vault_index_sync::stat_walk(root, true) {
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
        IndexKey::of(&Vault::at(room.path(), &room.workspace()), cache).path
    }

    #[test]
    fn no_index_yet_means_no_early_snapshot_and_the_sync_builds_one() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, _root) = indexed_vault(temp.path());
        assert_eq!(read_from_index_in(&room_path, true, &cache), Ok(None));
        let full = read(&room_path, true).unwrap();
        let sync =
            sync_index_in(&room_path, &states_of(&full), &cache, HardwareLevel::Auto).unwrap();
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
            sync_index_in(&room_path, &states_of(&full), &cache, HardwareLevel::Auto),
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
        sync_index_in(
            &room_path,
            &states_of(&full_with_logs),
            &cache,
            HardwareLevel::Auto,
        )
        .unwrap();

        // No `.md` is left: the snapshot can only come from the index file.
        for row in crate::state::vault_index_sync::stat_walk(&root, true) {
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
            sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto),
            Ok(IndexSync::Rebuilt { .. })
        ));
        assert_eq!(
            sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto),
            Ok(IndexSync::Kept)
        );

        fs::write(
            root.join("knowledge/two.md"),
            "---\ntype: trap\nstatus: active\n---\n# Second title\n\nNow [[three]].\n",
        )
        .unwrap();
        commit(&root, "edit two");
        let Ok(IndexSync::Updated(stats)) =
            sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto)
        else {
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
        let Ok(IndexSync::Updated(stats)) =
            sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto)
        else {
            panic!("expected an update");
        };
        assert_eq!(stats.removed, 1);
        assert_eq!(stats.reparsed, 0);
    }

    #[test]
    fn an_empty_stub_is_hidden_from_both_reads_and_stays_on_disk() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, root) = indexed_vault(temp.path());
        let empty = root.join("knowledge/empty.md");
        let text = "---\ntype: concept\nsummary: \"empty: not described yet\"\nwriter: roomia\n\
                    status: stub\n---\nempty: not described yet\n\n## What it is\n";
        fs::write(&empty, text).unwrap();

        let full = read(&room_path, true).unwrap();
        let indexed = refresh_in(&room_path, true, None, None, &cache, HardwareLevel::Auto)
            .unwrap()
            .expect("a first snapshot");
        for snapshot in [&full, &indexed] {
            assert!(!snapshot.notes.is_empty());
            assert!(
                snapshot
                    .notes
                    .iter()
                    .all(|note| note.path != "knowledge/empty.md")
            );
        }
        assert_eq!(fs::read_to_string(&empty).unwrap(), text);
    }

    /// Acceptance (H13): the periodic refresh keeps stubs only, reads no `.md` when nothing
    /// changed, and reads exactly the edited note when one changed.
    #[test]
    fn a_refresh_reads_only_changed_notes_and_keeps_no_bodies() {
        use crate::state::note_body;
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, root) = indexed_vault(temp.path());

        // First refresh: no index yet, so it is built from every note.
        let first = refresh_in(&room_path, true, None, None, &cache, HardwareLevel::Auto)
            .unwrap()
            .expect("a first snapshot");
        assert!(!first.has_bodies());
        assert!(!first.early);
        assert_eq!(first.hashes.len(), first.notes.len());
        let full = read(&room_path, true).unwrap();
        let paths = |s: &Snapshot| s.notes.iter().map(|n| n.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&first), paths(&full));
        for (stub, real) in first.notes.iter().zip(&full.notes) {
            assert_eq!(
                stub.note.frontmatter, real.note.frontmatter,
                "{}",
                real.path
            );
            assert_eq!(stub.title(), real.title());
            assert!(
                stub.note.body.len() <= stub.title().len() + 1,
                "no body kept"
            );
            assert_eq!(
                first.hash_of(&stub.path),
                Some(vault_index::hash64(
                    &fs::read(root.join(&stub.path)).unwrap()
                ))
            );
        }

        // Nothing changed: no `.md` read, no snapshot built.
        let reads = note_body::reads();
        assert_eq!(
            refresh_in(
                &room_path,
                true,
                None,
                Some(first.stamp),
                &cache,
                HardwareLevel::Auto
            ),
            Ok(None)
        );
        assert_eq!(
            note_body::reads(),
            reads,
            "an unchanged vault reads no note"
        );

        // One uncommitted edit (another program writing the file): one read.
        fs::write(
            root.join("knowledge/two.md"),
            "---\ntype: trap\nstatus: active\nwriter: user\n---\n# Second title\n\nLong body.\n",
        )
        .unwrap();
        // Out of the untrusted window around the build, without touching the other notes.
        fs::File::options()
            .write(true)
            .open(root.join("knowledge/two.md"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(1800))
            .unwrap();
        let reads = note_body::reads();
        let second = refresh_in(
            &room_path,
            true,
            None,
            Some(first.stamp),
            &cache,
            HardwareLevel::Auto,
        )
        .unwrap()
        .expect("the edit shows");
        assert_eq!(
            note_body::reads() - reads,
            1,
            "only the edited note is read"
        );
        let two = second
            .notes
            .iter()
            .find(|note| note.path == "knowledge/two.md")
            .unwrap();
        assert_eq!(two.note.field("writer"), Some("user"));
        assert_eq!(two.note.body, "Second title\n");
        assert_ne!(
            second.hash_of("knowledge/two.md"),
            first.hash_of("knowledge/two.md")
        );
        assert_eq!(
            second.hash_of("knowledge/one.md"),
            first.hash_of("knowledge/one.md")
        );

        // Without logs the same index answers, filtered.
        let no_logs = refresh_in(
            &room_path,
            false,
            None,
            Some(second.stamp),
            &cache,
            HardwareLevel::Auto,
        )
        .unwrap()
        .unwrap();
        assert!(no_logs.notes.iter().all(|note| !is_log_path(&note.path)));
    }

    /// History notes and 60 wiki pages in several folders, with the two index pages.
    fn wiki_vault(base: &Path) -> (PathBuf, PathBuf, Vec<String>) {
        let (room_path, root) = indexed_vault(base);
        let mut pages = Vec::new();
        let mut write = |path: String, body: String| {
            let full = root.join(&path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            let text = format!("---\nwriter: roomia\ndigest: 0\n---\n{body}");
            fs::write(full, text).unwrap();
            pages.push(path);
        };
        let mut list = String::from("# All files\n\n");
        for (folder, count) in [
            ("app/src", 20),
            ("app/views", 15),
            ("core", 15),
            ("docs", 10),
        ] {
            for i in 0..count {
                let file = format!("{folder}/f{i:02}.rs");
                list += &format!("- [[wiki/files/{file}|{file}]]\n");
                write(
                    format!("wiki/files/{file}.md"),
                    format!(
                        "# {file}\n\nSee [[wiki/files/{folder}/f00.rs|f00.rs]].\n\n\
                         ## Claims\n\n- It works (`{file}:3`)\n"
                    ),
                );
            }
        }
        write("wiki/All files.md".into(), list);
        write(
            "wiki/Home.md".into(),
            "# Wiki\n\n- [[wiki/All files|All files]]: 60 / 60\n".into(),
        );
        commit(&root, "wiki");
        age_notes(&root);
        (room_path, root, pages)
    }

    #[test]
    fn wiki_pages_on_disk_become_lands_while_the_wiki_is_on() {
        use crate::state::{
            graph_prepare::PreparedGraph,
            memory::{MemoryTab, is_proposed, is_unverified},
            memory_index::ResolveIndex,
        };
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, _root, pages) = wiki_vault(temp.path());
        let refreshed =
            |previous, level| refresh_in(&room_path, true, None, previous, &cache, level).unwrap();
        let graph_of = |snapshot: &Snapshot| {
            let facts = snapshot.facts.as_deref().unwrap();
            let indices = (0..facts.len()).collect();
            PreparedGraph::build(facts, &snapshot.critical, indices, snapshot.map_seed)
        };
        let rows_of = |snapshot: &Snapshot| {
            let mut tab = MemoryTab::default();
            tab.show_room(&room_path);
            tab.set_snapshot(&room_path, Ok(snapshot.clone()));
            tab.settle_graph();
            tab.toggle_folder("wiki");
            let rows = tab.tree_rows();
            rows.iter().map(|row| row.path.clone()).collect::<Vec<_>>()
        };

        let on = refreshed(None, HardwareLevel::Auto).expect("a first snapshot");
        let graph = graph_of(&on);
        let wiki_lands = graph.lands.keys().filter(|key| is_wiki(key)).count();
        assert_eq!(wiki_lands, 4, "{:?}", graph.lands.list);
        for path in &pages {
            let note = on.notes.iter().position(|note| &note.path == path);
            let note = note.unwrap_or_else(|| panic!("{path} is not in the snapshot"));
            assert!(graph.lands.key_of(note).is_some_and(is_wiki), "{path}");
            let shown = &on.notes[note];
            assert_eq!(shown.state, Staleness::Fresh);
            assert!(!is_proposed(shown) && !is_unverified(shown));
        }
        let rows = rows_of(&on);
        for index_page in ["wiki/Home.md", "wiki/All files.md"] {
            assert!(rows.iter().any(|row| row == index_page), "{index_page}");
        }
        let links = ResolveIndex::new(on.facts.as_deref().unwrap());
        let target = links.resolve("wiki/files/core/f03.rs|f03.rs").unwrap();
        assert_eq!(on.notes[target].path, "wiki/files/core/f03.rs.md");
        // The full read agrees, and core lists none of the pages.
        let paths = |s: &Snapshot| s.notes.iter().map(|n| n.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&read(&room_path, true).unwrap()), paths(&on));
        assert!(
            !staleness(&room_path)
                .unwrap()
                .keys()
                .any(|path| is_wiki(path))
        );
        assert_eq!(refreshed(Some(on.stamp), HardwareLevel::Auto), None);

        // Turned off and on again, also on Light, where the vault is not walked otherwise.
        let mut stamp = on.stamp;
        for level in [HardwareLevel::Auto, HardwareLevel::Light] {
            set_wiki(&room_path, &WikiChange::Wiki(false)).unwrap();
            let early = read_from_index_in(&room_path, true, &cache)
                .unwrap()
                .unwrap();
            assert!(!early.notes.iter().any(|note| is_wiki(&note.path)));
            let off = refreshed(Some(stamp), level).expect("the pages leave");
            assert!(!off.notes.iter().any(|note| is_wiki(&note.path)));
            assert!(!graph_of(&off).lands.keys().any(is_wiki));
            assert!(!rows_of(&off).iter().any(|row| row.starts_with("wiki")));
            assert_eq!(
                off.map_seed, on.map_seed,
                "the other lands keep their coasts"
            );

            set_wiki(&room_path, &WikiChange::Wiki(true)).unwrap();
            let back = refreshed(Some(off.stamp), level).expect("the pages come back");
            assert_eq!(paths(&back), paths(&on));
            stamp = back.stamp;
        }
        assert_eq!(refreshed(Some(stamp), HardwareLevel::Light), None);
    }

    #[test]
    fn the_staleness_pass_feeds_the_index_without_keeping_bodies() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, _root) = indexed_vault(temp.path());
        let states = staleness(&room_path).unwrap();
        assert!(states.contains_key("knowledge/one.md"));
        assert!(!states.keys().any(|path| is_log_path(path)));
        let mut changed = states.clone();
        changed.insert("knowledge/one.md".into(), Staleness::AnchorLost);
        let snapshot = refresh_in(
            &room_path,
            true,
            Some(&changed),
            None,
            &cache,
            HardwareLevel::Auto,
        )
        .unwrap()
        .unwrap();
        let one = snapshot
            .notes
            .iter()
            .find(|note| note.path == "knowledge/one.md")
            .unwrap();
        assert_eq!(one.state, Staleness::AnchorLost);
        // The next refresh without a pass keeps the recorded staleness.
        let again = refresh_in(&room_path, true, None, None, &cache, HardwareLevel::Auto)
            .unwrap()
            .unwrap();
        assert_eq!(again.stamp, snapshot.stamp);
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
            sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto),
            Ok(IndexSync::Busy)
        );
        assert!(
            !file.exists(),
            "nothing written while another writer holds the lock"
        );
        drop(held);
        assert!(matches!(
            sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto),
            Ok(IndexSync::Rebuilt { .. })
        ));
    }

    #[test]
    fn a_corrupt_index_is_not_used_and_is_rebuilt_by_the_next_sync() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let (room_path, _root) = indexed_vault(temp.path());
        let states = states_of(&read(&room_path, true).unwrap());
        sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto).unwrap();
        let file = index_file(&room_path, &cache);
        let mut bytes = fs::read(&file).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&file, bytes).unwrap();
        assert!(read_from_index_in(&room_path, true, &cache).is_err());
        assert_eq!(
            sync_index_in(&room_path, &states, &cache, HardwareLevel::Auto),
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

    #[test]
    fn leader_worker_pick_prompt_and_parser_validate_agents_and_models() {
        let agents = vec![
            ReviewAgent {
                agent: "codex".into(),
                models: vec!["gpt-5".into()],
                model: None,
                heavy: false,
                weight: 1,
                quota_left: true,
                leader: false,
            },
            ReviewAgent {
                agent: "claude".into(),
                models: vec!["sonnet".into()],
                model: None,
                heavy: false,
                weight: 1,
                quota_left: false,
                leader: true,
            },
        ];
        let prompt = build_worker_pick_prompt(&LeaderPickContext {
            kind: LeaderPickKind::Refresh,
            notes: 12,
            categories: "empty, stale".into(),
            estimated_tokens: 45_000,
            estimated_calls: 3,
            budget_left: 200_000,
            agents: agents.clone(),
        });
        assert!(prompt.contains(WORKER_PICK_MARKER));
        assert!(prompt.contains("codex"));
        assert!(prompt.contains("Do not run any command"));

        assert_eq!(
            parse_worker_pick_reply("Thinking about it...", &agents),
            None
        );
        let parsed = parse_worker_pick_reply(
            "Here is my pick:\nROOMIA_WORKER_PICK: agent=Codex model=gpt-5 reason=Has quota left",
            &agents,
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed.agent, "codex");
        assert_eq!(parsed.model.as_deref(), Some("gpt-5"));
        assert_eq!(parsed.reason.as_deref(), Some("Has quota left"));

        let default_model = parse_worker_pick_reply(
            "ROOMIA_WORKER_PICK: agent=codex model=default reason=Fastest",
            &agents,
        )
        .unwrap()
        .unwrap();
        assert_eq!(default_model.model, None);

        assert!(
            parse_worker_pick_reply("ROOMIA_WORKER_PICK: agent=unknown", &agents)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn leader_pick_blocks_start_until_confirmed() {
        let room = PathBuf::from("/tmp/roomia-leader-pick-test-room");
        clear_leader_pick(&room, LeaderPickKind::Refresh);
        assert!(!leader_pick_state(&room, LeaderPickKind::Refresh).blocks_start());

        let rev = start_leader_pick(&room, LeaderPickKind::Refresh);
        assert!(leader_pick_state(&room, LeaderPickKind::Refresh).blocks_start());

        let suggestion = LeaderSuggestion {
            agent: "codex".into(),
            model: Some("gpt-5".into()),
            reason: Some("Quota left".into()),
        };
        assert!(update_leader_pick(
            &room,
            LeaderPickKind::Refresh,
            rev,
            LeaderPickState::Proposed {
                request_id: "req-1".into(),
                suggestion: suggestion.clone(),
            },
        ));
        assert!(leader_pick_state(&room, LeaderPickKind::Refresh).blocks_start());

        let confirmed = confirm_leader_pick(&room, LeaderPickKind::Refresh);
        assert_eq!(confirmed, Some(suggestion));
        assert!(!leader_pick_state(&room, LeaderPickKind::Refresh).blocks_start());
        clear_leader_pick(&room, LeaderPickKind::Refresh);
    }
}
