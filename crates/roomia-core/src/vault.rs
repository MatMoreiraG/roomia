//! The room vault: markdown notes about the project in `<room>/vault/`, a git repository of its
//! own, plus `<room>/vault-index.json` with what roomia computes about them.
//!
//! ```text
//! vault/
//!   index.md      written by code
//!   knowledge/    how, trap
//!   decisions/    decision, rule
//!   open/         issue
//!   log/          legacy only: old vaults keep day files, now.md, handoff.md and
//!                 jobs/YYYY-MM/<id>.md here; nothing writes them any more (the job record is
//!                 `sessions/`, `bulletin/` and `agents/`)
//!   user/         the user's notes, no schema
//!   claims/       one TOML record per claim about the code, made on first use (`claims.rs`)
//!   wiki/         pages for the person, written by code; not notes (`pages.rs`)
//!   .drafts/<job>/  per-job outbox (not tracked)
//!   .trash/       deletes made in the app
//! ```
//!
//! A note without `writer` belongs to the user: code reads it and never writes into it. Notes
//! code files are named by a slug of their summary and never renamed afterwards.

pub mod affects;
mod audit;
pub mod claims;
mod config;
pub(crate) mod coverage;
pub mod explain;
pub mod explain_log;
pub mod explain_reply;
pub mod explain_review;
pub mod explain_run;
pub mod garden;
mod generated;
pub mod index;
pub mod install;
pub mod inventory;
mod job;
mod link;
pub mod lint;
pub mod metrics;
pub mod note;
pub mod obsidian;
mod outbox;
pub mod pages;
pub mod parts;
pub mod ranges;
pub mod retrieve;
mod route;
mod scaffold;
pub mod schema;
pub mod select;
mod session;
pub mod stale;
pub(crate) mod template;
mod write;

pub use install::install_block;
pub(crate) use job::{ChangedPath, JobNote, active_draft, changed_paths};
pub use link::{LinkRun, Names};
pub use scaffold::{MigrateReport, RebuildReport};
pub(crate) use session::declared_unfinished;
pub use session::{LeaderJob, LeaderNote, LeaderSections, NO_SUMMARY};
pub use write::{NoteActor, NoteChange, is_user_note};

use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::{
    room::{RoomFence, atomic_write},
    state::UnlockOnDrop,
};
use index::{Anchor, Entry, VaultIndex};
use note::{MAX_KEYS, Note, NoteType, SUMMARY_CHARS, Value};
use stale::{Project, Renames, Staleness};

/// The folders of a new vault, below its root: one per note kind ([`schema::Kind::folder`]),
/// then templates, the person's own notes, drafts and the trash. The old `knowledge/` and
/// `open/` are made when something is first filed there; `log/` is no longer made (nothing
/// writes there since T22, see `roomia vault migrate` for old vaults).
pub const FOLDERS: [&str; 18] = [
    "modules",
    "files",
    "commands",
    "settings",
    "screens",
    "programs",
    "agents",
    "concepts",
    "decisions",
    "problems",
    "sessions",
    "bulletin",
    // Legacy folders: old note types still file here until the vault migration (T22).
    "knowledge",
    "open",
    schema::TEMPLATES_FOLDER,
    schema::USER_FOLDER,
    ".drafts",
    ".trash",
];
/// The most words a slug takes from a summary.
pub const SLUG_WORDS: usize = 6;
/// The writer id code uses for the notes it owns, such as `index.md`.
pub const CODE_WRITER: &str = "roomia";
/// Whether `writer` names a note that code owns and may regenerate.
pub fn is_code_writer(writer: Option<&str>) -> bool {
    matches!(writer, Some(CODE_WRITER))
}

/// Statuses that keep a note out of `roomia vault notes` and the job pointers.
const RETIRED: [&str; 7] = [
    "wrong",
    "outdated",
    "superseded",
    "rejected",
    "proposed",
    "done",
    "dropped",
];
const INDEX_NOTE: &str = "---\nwriter: roomia\n---\n# Vault\n\nRoomia keeps this page up to date. \
                          Notes live in concepts/, decisions/ and problems/; your own go in user/.\n";
/// The `index.md` text older vaults got, replaced on init so they learn the new folders.
const OLD_INDEX_NOTE: &str = "---\nwriter: roomia\n---\n# Vault\n\nRoomia keeps this page up to date. \
                          Notes live in knowledge/, decisions/ and open/; your own go in user/.\n";
const GITIGNORE: &str = ".drafts/\n";

/// A vault and the project its notes talk about.
pub struct Vault {
    root: PathBuf,
    index_path: PathBuf,
    workspace: PathBuf,
    /// The room this handle was opened for; checked under the vault lock before a write.
    fence: RoomFence,
}

/// The fields code stamps on a note it files.
pub struct Stamp<'a> {
    pub writer: &'a str,
    pub job: Option<&'a str>,
    /// `YYYY-MM-DD`.
    pub created: &'a str,
    /// The project commit where the note's anchors are true.
    pub checked: Option<&'a str>,
}

/// Whether a recorded decision was confirmed by its owner or inferred as a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionProvenance {
    OwnerConfirmed,
    Inferred,
}

/// The inventory `roomia vault inventory` writes in the room folder.
pub const INVENTORY_FILE: &str = "vault-inventory.json";

/// A job whose changes landed in the project, for [`Vault::after_landing`].
pub(crate) struct Landing<'a> {
    pub job: &'a str,
    /// Workspace paths the landing changed, added or removed.
    pub paths: &'a [String],
    pub at: chrono::DateTime<chrono::FixedOffset>,
}

/// What [`Vault::after_landing`] did.
#[derive(Debug, Default)]
pub(crate) struct Landed {
    /// The scaffold run, when the vault is scaffolded and has an inventory.
    pub scaffold: Option<crate::scaffold::Report>,
    /// Notes found stale, by vault path.
    pub stale: Vec<String>,
    /// Ids of the claims that need a look, whether this landing or an earlier change did it.
    pub stale_claims: Vec<String>,
    /// Queue entries that were new or moved up.
    pub queued: usize,
    /// `main.rs` or `mcp.rs` changed: the commands in the inventory are only refreshed by
    /// `roomia vault inventory`.
    pub commands_stale: bool,
    /// Steps that failed without stopping the rest.
    pub warnings: Vec<String>,
}

/// Paths whose change alters the CLI commands or MCP tools the inventory lists.
fn reruns_commands(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    (name == "main.rs" && path.contains("roomia-cli/")) || name == "mcp.rs"
}

/// Notes a refresh can write: not the person's, not session, day, map or agent pages, not
/// retired.
fn queueable(rel: &str, note: &Note) -> bool {
    !note.belongs_to_user()
        && !rel.starts_with(&format!("{}/", schema::USER_FOLDER))
        && !matches!(
            note.kind(),
            Some(
                schema::Kind::Session | schema::Kind::Day | schema::Kind::Map | schema::Kind::Agent
            )
        )
        && !matches!(
            note.status(),
            Some("removed" | "superseded" | "rejected" | "done" | "dropped")
        )
}

/// What `roomia note new` asks to file.
#[derive(Clone, Debug)]
pub struct NewNote<'a> {
    pub kind: NoteType,
    pub summary: &'a str,
    /// Workspace anchors; `None` leaves them to the job's changes.
    pub paths: Option<Vec<String>>,
    /// Rule scope (only `room`, only for rules).
    pub scope: Option<&'a str>,
    /// The name of what the note is about, for kinds not named by their summary.
    pub title: Option<&'a str>,
    /// Other names the linker should match.
    pub aliases: Vec<String>,
}

/// A note `roomia vault notes PATH` lists.
#[derive(Debug)]
pub struct Found {
    /// The note's path inside the vault, such as `knowledge/merge-lock.md`.
    pub path: String,
    pub note: Note,
    pub state: Staleness,
    /// Matched through a folder anchor that covers the path, not the file itself.
    pub by_folder: bool,
}

/// A note in the vault, including its current staleness when it has indexed anchors.
#[derive(Debug)]
pub struct Listed {
    /// The note's path inside the vault.
    pub path: String,
    pub note: Note,
    pub state: Staleness,
}

impl Found {
    /// The note's type, or `note` for the user's notes without one.
    pub fn kind(&self) -> &str {
        self.note.note_type().unwrap_or("note")
    }

    /// The summary, or for notes without one the first line of text, at most
    /// [`SUMMARY_CHARS`] characters.
    pub fn summary(&self) -> String {
        let text = self.note.summary().map(str::to_owned).unwrap_or_else(|| {
            self.note
                .body
                .lines()
                .map(|line| line.trim().trim_start_matches('#').trim())
                .find(|line| !line.is_empty())
                .unwrap_or_default()
                .to_owned()
        });
        if text.chars().count() <= SUMMARY_CHARS {
            return text;
        }
        let mut cut: String = text.chars().take(SUMMARY_CHARS - 1).collect();
        cut.push('…');
        cut
    }
}

impl Vault {
    /// The vault of the room at `room`, whose notes talk about `workspace`.
    pub fn at(room: &Path, workspace: &Path) -> Self {
        Self {
            root: room.join("vault"),
            index_path: room.join("vault-index.json"),
            workspace: workspace.to_owned(),
            fence: RoomFence::default(),
        }
    }

    /// Fence this handle to the room it was opened for: taking the vault lock then refuses with
    /// `RoomMoved` when the room path names another directory or room UUID.
    pub(crate) fn fenced(mut self, fence: RoomFence) -> Self {
        self.fence = fence;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn exists(&self) -> bool {
        self.root.join(".git").exists()
    }

    /// Creates the folders, `index.md` and the vault's git repository with a first commit. Safe
    /// to run again: it only adds what is missing. The repository ignores the user's and the
    /// system's git configuration.
    pub fn init(room: &Path, workspace: &Path) -> Result<Self> {
        let vault = Self::at(room, workspace);
        fs::create_dir_all(&vault.root)?;
        let _lock = vault.lock()?;
        for folder in FOLDERS {
            fs::create_dir_all(vault.root.join(folder))
                .with_context(|| format!("could not create the vault folder {folder}"))?;
        }
        let has_head = vault.exists() && vault.head().is_some();
        if has_head {
            vault.audit_locked(None, None)?;
        }
        let index = vault.root.join("index.md");
        write_new(&index, INDEX_NOTE)?;
        let index_replaced = fs::read_to_string(&index).ok().as_deref() == Some(OLD_INDEX_NOTE);
        if index_replaced {
            fs::write(&index, INDEX_NOTE)?;
        }
        write_new(&vault.root.join(".gitignore"), GITIGNORE)?;
        write_new(&vault.root.join("Guide.md"), template::GUIDE)?;
        write_new(&vault.root.join("Start.md"), &template::start_page())?;
        for (name, text) in template::template_files() {
            write_new(&vault.root.join(schema::TEMPLATES_FOLDER).join(name), &text)?;
        }
        if !vault.root.join(".git").exists() {
            vault.git(&["init", "--quiet", "--initial-branch=main"])?;
        }
        if !has_head {
            vault.commit(CODE_WRITER, "Start the vault")?;
        } else if index_replaced {
            vault.commit(CODE_WRITER, "Refresh the index text")?;
        }
        Ok(vault)
    }

    /// Stages everything in the vault; whether there is something to commit.
    fn stage_all(&self) -> Result<bool> {
        self.git(&["add", "--all", "--", "."])?;
        let staged = self
            .vault_git()
            .args(["diff", "--cached", "--quiet"])
            .status()
            .context("could not run git in the vault")?;
        Ok(!staged.success())
    }

    /// Stages everything in the vault and commits it authored as `author`. Does nothing when
    /// there is nothing to commit.
    fn commit(&self, author: &str, message: &str) -> Result<()> {
        let staged = self.stage_all()?;
        if !staged && self.head().is_some() {
            return Ok(());
        }
        run(self
            .commit_command(author, message, None)
            .arg("--allow-empty"))
    }

    fn lock(&self) -> Result<UnlockOnDrop> {
        // The vault lives in the room. Checked before the open and again once the lock is held;
        // writes under the lock still go by path.
        let room = self.root.parent();
        if let Some(room) = room {
            self.fence.check(room)?;
        }
        let file = roomia_platform::fs::open_dir_lock(&self.root)?;
        file.lock_file().context("could not lock the vault")?;
        if let Some(room) = room {
            self.fence.check(room)?;
        }
        Ok(UnlockOnDrop(file))
    }

    /// A lock that other readers share and that waits for (and is waited for by) a writer.
    fn lock_shared(&self) -> Result<UnlockOnDrop> {
        let file = roomia_platform::fs::open_dir_lock(&self.root)?;
        file.lock_file_shared()
            .context("could not lock the vault")?;
        Ok(UnlockOnDrop(file))
    }

    fn commit_command(&self, author: &str, message: &str, trailer: Option<&str>) -> Command {
        let mut command = self.vault_git();
        command
            .env("GIT_AUTHOR_NAME", author)
            .env("GIT_AUTHOR_EMAIL", format!("{author}@roomia.invalid"))
            .args(["commit", "--quiet", "--no-verify", "-m", message]);
        if let Some(kind) = trailer {
            command.arg("-m").arg(format!("Roomia-Kind: {kind}"));
        }
        command
    }

    /// Commit only the files written by this operation, even if other edits are staged.
    fn commit_paths(&self, author: &str, message: &str, paths: &[&str]) -> Result<()> {
        self.commit_paths_kind(author, message, paths, None)
    }

    /// [`Vault::commit_paths`] with a `Roomia-Kind: KIND` trailer on the commit.
    fn commit_paths_kind(
        &self,
        author: &str,
        message: &str,
        paths: &[&str],
        kind: Option<&str>,
    ) -> Result<()> {
        run(self
            .vault_git()
            .args(["add", "--intent-to-add", "--"])
            .args(paths))?;
        let changed = self
            .vault_git()
            .args(["diff", "--quiet", "HEAD", "--"])
            .args(paths)
            .status()?;
        if changed.success() {
            return Ok(());
        }
        run(self
            .commit_command(author, message, kind)
            .args(["--only", "--"])
            .args(paths))
    }

    /// Files a note by its type and stamps the code fields. Old types go under a slug of their
    /// summary (`-2`, `-3`... when the name is taken); new kinds go under
    /// [`schema::title_for`] of their `title` field, or of the summary for decisions and
    /// problems (` (2)`, ` (3)`... when taken). The `title` field itself is dropped: the file
    /// name carries it. Returns its path inside the vault. Nothing is committed: the caller
    /// commits once for everything it filed.
    fn file(&self, note: &Note, stamp: &Stamp) -> Result<String> {
        let (kind, summary) = filing_fields(note)?;
        ensure_titled(note, kind, summary)?;
        let title = note_title(note, kind, summary);
        let mut front = note.frontmatter.clone().unwrap_or_default();
        front.remove("title");
        ensure!(!stamp.writer.trim().is_empty(), "the writer is empty");
        if front.text("status").is_none() {
            front.set("status", Value::Text(kind.initial_status().to_owned()));
        }
        front.set("writer", Value::Text(stamp.writer.to_owned()));
        for (key, value) in [
            ("job", stamp.job),
            ("created", Some(stamp.created)),
            ("checked", stamp.checked),
        ] {
            match value {
                Some(value) => front.set(key, Value::Text(value.to_owned())),
                None => front.remove(key),
            }
        }
        let filed = Note {
            frontmatter: Some(front),
            body: note.body.clone(),
        };
        if kind == NoteType::Rule && filed.scope() == Some("room") && is_active(&filed) {
            ensure!(
                self.active_room_rules_count()? < retrieve::MAX_ROOM_RULES,
                "cannot add another room rule: {} standing rules already exist (retire or supersede one first)",
                retrieve::MAX_ROOM_RULES
            );
        }
        let folder = self.root.join(kind.folder());
        fs::create_dir_all(&folder)?;
        ensure_folder(&folder)?;
        let bytes = filed.render();
        let name = match title {
            Some(title) => write_titled(&folder, &title, bytes.as_bytes())?,
            None => write::write_numbered(&folder, &slug(summary), bytes.as_bytes())?,
        };
        let path = format!("{}/{name}", kind.folder());
        if let Err(error) = self.take_baseline(&path, &filed) {
            let _ = fs::remove_file(self.root.join(&path));
            return Err(error);
        }
        Ok(path)
    }

    /// The active notes anchored at `path` (relative to the workspace; a folder or `.` covers
    /// everything under it), best first. Updates the index and its staleness cache.
    pub fn notes(&self, path: &str) -> Result<Vec<Found>> {
        let _lock = self.exists().then(|| self.lock()).transpose()?;
        let query = index::normalize(path.split('#').next().unwrap_or_default().trim())
            .with_context(|| format!("{path} is not a path inside the workspace"))?;
        let project = Project::open(&self.workspace);
        let mut index = self.load_index();
        let notes = self.scan(&mut index)?;
        let key = project.cache_key();
        sync_cache_key(&mut index, &project, &key);

        let superseded = superseded_stems(&notes);
        let mut found = Vec::new();
        for (rel, note) in &notes {
            if !is_active_note(rel, note, &superseded) {
                continue;
            }
            let Some(entry) = index.notes.get(rel) else {
                continue;
            };
            let Some(by_folder) = matches(&entry.anchors, &query) else {
                continue;
            };
            let state = cached_note_state(&mut index.cache, &project, rel, entry, &key);
            found.push(Found {
                path: rel.clone(),
                note: note.clone(),
                state,
                by_folder,
            });
        }
        found.sort_by(|a, b| {
            type_rank(&a.note)
                .cmp(&type_rank(&b.note))
                .then(a.by_folder.cmp(&b.by_folder))
                .then(a.state.is_stale().cmp(&b.state.is_stale()))
                .then(b.note.created().cmp(&a.note.created()))
                .then(a.path.cmp(&b.path))
        });
        if index.cache.dirty {
            self.save_index(&index)?;
        }
        Ok(found)
    }

    /// Reads the visible vault notes and their indexed staleness. Log notes are included only
    /// when requested; unlike `notes`, this does not filter retired or unanchored notes.
    ///
    /// The app calls this every couple of seconds, almost always with nothing changed, so the
    /// first pass holds only a shared lock (readers do not wait for each other; a writer still
    /// does) and saves nothing. The exclusive lock is taken, and the pass repeated from a fresh
    /// index, only when that pass found something to save.
    pub fn all_notes(&self, include_logs: bool) -> Result<Vec<Listed>> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        // Neither of these touches the vault, so they stay out of the lock.
        let project = Project::open(&self.workspace);
        let key = project.cache_key();

        let shared = self.lock_shared()?;
        let mut index = self.load_index();
        let listed = self.list_all(&mut index, &project, &key)?;
        if !index.cache.dirty {
            return Ok(self.finish_listing(listed, include_logs));
        }
        drop(shared);

        let _lock = self.lock()?;
        let mut index = self.load_index();
        let listed = self.list_all(&mut index, &project, &key)?;
        if index.cache.dirty {
            self.save_index(&index)?;
        }
        Ok(self.finish_listing(listed, include_logs))
    }

    /// Scans the vault and lists every note with its staleness, by path.
    fn list_all(
        &self,
        index: &mut VaultIndex,
        project: &Project,
        key: &Option<String>,
    ) -> Result<Vec<Listed>> {
        let notes = self.scan(index)?;
        sync_cache_key(index, project, key);
        let mut listed = Vec::with_capacity(notes.len());
        for (path, note) in notes {
            let state = index
                .notes
                .get(&path)
                .map(|entry| cached_note_state(&mut index.cache, project, &path, entry, key))
                .unwrap_or(Staleness::Unknown);
            listed.push(Listed { path, note, state });
        }
        Ok(listed)
    }

    fn finish_listing(&self, mut listed: Vec<Listed>, include_logs: bool) -> Vec<Listed> {
        if include_logs {
            let mut logs = Vec::new();
            list_log_notes(&self.root, &self.root.join("log"), &mut logs);
            logs.sort();
            for path in logs {
                if let Ok(text) = fs::read_to_string(self.root.join(&path)) {
                    listed.push(Listed {
                        path,
                        note: Note::parse(&text),
                        state: Staleness::Unknown,
                    });
                }
            }
        }
        listed.sort_by(|a, b| a.path.cmp(&b.path));
        listed
    }

    /// Keeps the vault current after a job's changes landed in the project (§2.9). Called
    /// next to `record_job`, once per landing.
    ///
    /// 1. When the vault was scaffolded and `<room>/vault-inventory.json` exists, the inventory
    ///    is collected again (its commands kept: only the CLI can list them) and the scaffold
    ///    runs: generated regions refreshed, new files stubbed, removed ones marked, renamed
    ///    notes moved with the old name as an alias. New stubs are queued.
    /// 2. Notes anchored at a landed path, renames followed, that `stale.rs` finds `maybe
    ///    outdated` or `anchor lost` are queued as stale.
    /// 3. Notes the person or the leader marked wrong or outdated since the last landing are
    ///    queued first.
    /// 4. Claims that need a look are listed ([`Vault::stale_claims`]); none is rewritten.
    pub(crate) fn after_landing(&self, landing: &Landing<'_>) -> Result<Landed> {
        let mut landed = Landed::default();
        if !self.exists() {
            return Ok(landed);
        }
        let room = self.root.parent().context("missing room directory")?;
        // Before the lock below: checking claims takes it.
        match self.stale_claims() {
            Ok(found) => {
                landed.stale_claims = found
                    .claims
                    .into_iter()
                    .map(|(claim, _)| claim.id)
                    .collect();
                for (id, why) in found.unreadable {
                    landed
                        .warnings
                        .push(format!("could not read claim {id}: {why}"));
                }
            }
            Err(error) => landed
                .warnings
                .push(format!("could not check the claims: {error:#}")),
        }
        let _lock = self.lock()?;
        let at = landing.at.to_rfc3339();
        let job = Some(landing.job);
        let mut queued = Vec::new();

        let inventory_file = room.join(INVENTORY_FILE);
        if !landing.paths.is_empty() && inventory_file.is_file() && self.scaffolded() {
            landed.commands_stale = landing.paths.iter().any(|path| reruns_commands(path));
            let before = self.head();
            match self.rescaffold(room, &inventory_file) {
                Ok(report) => {
                    if report.committed {
                        for path in self.added_since(before.as_deref()) {
                            let text =
                                fs::read_to_string(self.root.join(&path)).unwrap_or_default();
                            if Note::parse(&text).status() == Some("stub") {
                                queued.push(garden::entry(
                                    &path,
                                    garden::PRIORITY_STUB,
                                    format!("new stub after job {}", landing.job),
                                    job,
                                    &at,
                                ));
                            }
                        }
                    }
                    landed.scaffold = Some(report);
                }
                Err(error) => landed
                    .warnings
                    .push(format!("could not refresh the scaffold: {error:#}")),
            }
        }

        let project = Project::open(&self.workspace);
        let mut index = self.load_index();
        let notes = self.scan(&mut index)?;
        let key = project.cache_key();
        if index.cache.key != key {
            index.cache.key.clone_from(&key);
            index.cache.states.clear();
            index.cache.dirty = true;
        }
        let mut memo = Renames::new();
        for (rel, note) in &notes {
            if !queueable(rel, note) {
                continue;
            }
            let Some(entry) = index.notes.get_mut(rel) else {
                continue;
            };
            if key.is_some() && !entry.anchors.is_empty() && entry.followed != key {
                project.follow(entry, &mut memo);
                entry.followed.clone_from(&key);
                index.cache.dirty = true;
            }
            let entry = &index.notes[rel];
            let touched = landing
                .paths
                .iter()
                .filter_map(|path| index::normalize(path))
                .any(|path| matches(&entry.anchors, &path).is_some());
            if !touched || matches!(note.status(), Some("stub")) {
                continue;
            }
            let state = cached_note_state(&mut index.cache, &project, rel, entry, &key);
            if matches!(state, Staleness::MaybeOutdated | Staleness::AnchorLost) {
                let why = project.describe(&index.notes[rel], state);
                queued.push(garden::entry(
                    rel,
                    garden::PRIORITY_STALE,
                    format!("{} since job {}: {why}", state.label(), landing.job),
                    job,
                    &at,
                ));
                landed.stale.push(rel.clone());
            }
        }
        if index.cache.dirty {
            self.save_index(&index)?;
        }

        let seen = garden::marks_seen(room);
        for (rel, note) in &notes {
            if !matches!(note.status(), Some("wrong" | "outdated")) || note.belongs_to_user() {
                continue;
            }
            let text = fs::read_to_string(self.root.join(rel)).unwrap_or_default();
            if let Some((marked, said)) = garden::person_mark(&text)
                && seen.is_none_or(|seen| marked > seen)
            {
                queued.push(garden::entry(
                    rel,
                    garden::PRIORITY_MARKED,
                    write::single_line(said),
                    None,
                    &marked.to_rfc3339(),
                ));
            }
        }
        // Under the vault lock no mark can be written between the scan and now.
        garden::set_marks_seen(room, chrono::Local::now().fixed_offset())?;
        landed.queued = garden::queue_notes(room, &self.root, queued)?;
        Ok(landed)
    }

    /// Collects the inventory again, keeping the saved commands, saves it when it changed and
    /// runs the scaffold over it.
    fn rescaffold(&self, room: &Path, file: &Path) -> Result<crate::scaffold::Report> {
        let saved = inventory::load(file)?;
        let mut fresh = inventory::collect(
            &self.workspace,
            &inventory::Options {
                room: Some(room.to_owned()),
                ..inventory::Options::default()
            },
        )?;
        fresh.commands.clone_from(&saved.commands);
        if fresh != saved {
            inventory::save(file, &fresh)?;
        }
        crate::scaffold::scaffold(self, &fresh, true, crate::scaffold::Origin::Landing)
    }

    /// Whether a scaffold run has committed in the vault (`Roomia-Kind: scaffold`). Before
    /// that, landings do not stub the whole project.
    fn scaffolded(&self) -> bool {
        output(self.vault_git().args([
            "log",
            "-1",
            "--format=%H",
            "--fixed-strings",
            "--grep=Roomia-Kind: scaffold",
        ]))
        .is_some_and(|out| !out.trim_ascii().is_empty())
    }

    /// Vault files added since `base` (renamed notes included: renames are not paired).
    fn added_since(&self, base: Option<&str>) -> Vec<String> {
        let Some(base) = base else {
            return Vec::new();
        };
        output(self.vault_git().args([
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            "-z",
            base,
            "HEAD",
            "--",
            ".",
        ]))
        .map(|out| {
            out.split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .filter(|path| path.ends_with(".md"))
                .collect()
        })
        .unwrap_or_default()
    }

    /// Reads every note outside `log/` and the dot folders, and brings the index entries up to
    /// date with them. Returns the notes by path. Sets `index.cache.dirty` when the index no
    /// longer matches what was loaded.
    ///
    /// A note whose file kept the same modification time and size since the last scan in this
    /// process is not read again: its parsed note and digest come from [`NoteCache`] (see there
    /// for when that is safe).
    fn scan(&self, index: &mut VaultIndex) -> Result<BTreeMap<String, Note>> {
        let mut files = Vec::new();
        list_notes(&self.root, &self.root, &mut files);
        files.sort();
        let head = self.head();
        let mut dirty = false;
        let writers = if head != index.vault_head || index.notes.is_empty() {
            dirty |= head != index.vault_head;
            index.vault_head.clone_from(&head);
            Some(self.last_writers())
        } else {
            None
        };
        let mut seen = take_note_cache(&self.root);
        let mut kept = NoteCache::default();
        let mut notes = BTreeMap::new();
        let mut entries = BTreeMap::new();
        for rel in files {
            let Some((note, digest)) = self.load_note(&rel, &mut seen, &mut kept) else {
                continue;
            };
            let old = index.notes.remove(&rel).unwrap_or_default();
            let last_writer = match &writers {
                Some(writers) => writers.get(&rel).cloned(),
                None => old.last_writer.clone(),
            };
            let entry = if old.digest == digest {
                dirty |= old.last_writer != last_writer;
                Entry { last_writer, ..old }
            } else {
                // A new note, or one whose digest changed.
                dirty = true;
                Entry::build(&note, &self.workspace, old, digest, last_writer)
            };
            entries.insert(rel.clone(), entry);
            notes.insert(rel, note);
        }
        // Entries left over belong to notes that are gone.
        dirty |= !index.notes.is_empty();
        index.notes = entries;
        let known = index.cache.states.len();
        index
            .cache
            .states
            .retain(|rel, _| index.notes.contains_key(rel));
        dirty |= index.cache.states.len() != known;
        index.cache.dirty |= dirty;
        store_note_cache(&self.root, kept);
        Ok(notes)
    }

    /// The parsed note and SHA-256 of `rel`, from `seen` when its file is unchanged, else read
    /// from disk. Either way the result is kept in `kept` for the next scan when it is safe to.
    fn load_note(
        &self,
        rel: &str,
        seen: &mut NoteCache,
        kept: &mut NoteCache,
    ) -> Option<(Note, String)> {
        let path = self.root.join(rel);
        // The clock is read before the stat and the stat before the read: a write that lands
        // after either leaves a stamp that differs from the one recorded here.
        let started = SystemTime::now();
        let stamp = fs::metadata(&path)
            .ok()
            .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
        let hit = seen.files.remove(rel);
        if let (Some(hit), Some((modified, len))) = (hit, stamp)
            && hit.modified == modified
            && hit.len == len
        {
            let loaded = (hit.note.clone(), hit.digest.clone());
            kept.keep(rel, hit);
            return Some(loaded);
        }
        let text = read_note_file(&path).ok()?;
        let digest = hex(&Sha256::digest(text.as_bytes()));
        let note = Note::parse(&text);
        if let Some((modified, len)) = stamp
            && is_settled(modified, started)
        {
            kept.keep(
                rel,
                CachedFile {
                    modified,
                    len,
                    note: note.clone(),
                    digest: digest.clone(),
                },
            );
        }
        Some((note, digest))
    }

    /// For projects without git: records what the note's anchors look like now, so later reads
    /// can tell whether they changed. With git, `checked` is the baseline instead.
    fn take_baseline(&self, path: &str, note: &Note) -> Result<()> {
        let project = Project::open(&self.workspace);
        if project.is_git() {
            return Ok(());
        }
        let mut index = self.load_index();
        let text = note.render();
        let mut entry = Entry::build(
            note,
            &self.workspace,
            Entry::default(),
            hex(&Sha256::digest(text.as_bytes())),
            None,
        );
        for anchor in &entry.anchors {
            if let Some(baseline) = project.measure(anchor) {
                entry.baseline.insert(anchor.raw.clone(), baseline);
            }
        }
        index.notes.insert(path.to_owned(), entry);
        index.cache.states.remove(path);
        self.save_index(&index)
    }

    /// The author of the last vault commit that touched each file. Commits carrying the
    /// `Roomia-Kind: link` trailer (the linker's own commits) are skipped, so a relinked note
    /// keeps the writer of its prose.
    fn last_writers(&self) -> HashMap<String, String> {
        let mut writers = HashMap::new();
        let Some(out) = output(self.vault_git().args([
            "log",
            "--format=%x01%an%x02%(trailers:key=Roomia-Kind,valueonly)",
            "--name-only",
            "--no-renames",
            "--",
            ".",
        ])) else {
            return writers;
        };
        let mut author = String::new();
        let mut link_commit = false;
        for line in String::from_utf8_lossy(&out).lines() {
            if let Some(rest) = line.strip_prefix('\u{1}') {
                let (name, kind) = rest.split_once('\u{2}').unwrap_or((rest, ""));
                name.clone_into(&mut author);
                link_commit = kind.split(',').any(|kind| kind.trim() == "link");
            } else if !line.is_empty() && !link_commit {
                writers
                    .entry(line.to_owned())
                    .or_insert_with(|| author.clone());
            }
        }
        writers
    }

    fn load_index(&self) -> VaultIndex {
        fs::read(&self.index_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save_index(&self, index: &VaultIndex) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(index)?;
        bytes.push(b'\n');
        atomic_write(&self.index_path, &bytes)
    }

    fn head(&self) -> Option<String> {
        output(
            self.vault_git()
                .args(["rev-parse", "--verify", "--quiet", "HEAD"]),
        )
        .map(|out| text(&out))
    }

    fn git(&self, args: &[&str]) -> Result<()> {
        run(self.vault_git().args(args))
    }

    /// Git in the vault with no user or system configuration and roomia as the committer.
    fn vault_git(&self) -> Command {
        let mut command = roomia_platform::programs::git();
        command
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .arg("--literal-pathspecs")
            .env("GIT_CONFIG_GLOBAL", roomia_platform::dirs::null_device())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", CODE_WRITER)
            .env("GIT_AUTHOR_EMAIL", "roomia@roomia.invalid")
            .env("GIT_COMMITTER_NAME", CODE_WRITER)
            .env("GIT_COMMITTER_EMAIL", "roomia@roomia.invalid")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.quotePath=false",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "color.ui=false",
            ]);
        remove_git_vars(&mut command);
        command
    }
}

fn filing_fields(note: &Note) -> Result<(NoteType, &str)> {
    let name = note.note_type().context("the note has no type")?;
    let kind = NoteType::parse(name).with_context(|| format!("unknown note type {name}"))?;
    let summary = note.summary().context("the note has no summary")?;
    ensure!(
        summary.chars().count() <= SUMMARY_CHARS,
        "the summary is longer than {SUMMARY_CHARS} characters"
    );
    ensure!(
        note.keys().len() <= MAX_KEYS,
        "a note takes at most {MAX_KEYS} keys"
    );
    Ok((kind, summary))
}

/// Fails when a note of a new kind has nothing to be named after.
fn ensure_titled(note: &Note, kind: NoteType, summary: &str) -> Result<()> {
    ensure!(
        kind.is_legacy() || note_title(note, kind, summary).is_some_and(|title| !title.is_empty()),
        "a {} note needs a title naming what it is about (--title)",
        kind.name()
    );
    Ok(())
}

/// The file stem of a note of a new kind: its `title` field (the term, command or name), or for
/// decisions and problems the summary, as [`schema::title_for`] writes it. `None` for old types,
/// which are filed under a slug.
fn note_title(note: &Note, kind: NoteType, summary: &str) -> Option<String> {
    if kind.is_legacy() {
        return None;
    }
    let kind = kind.kind();
    let name = note
        .field("title")
        .or_else(|| kind.titled_by_summary().then_some(summary))?;
    let source = if kind == schema::Kind::Command {
        schema::Source::Command(name)
    } else {
        schema::Source::Name(name)
    };
    Some(schema::title_for(kind, &source))
}

/// Writes a new note named `title`, or `title (2)`, `title (3)`... when the name is taken.
/// Returns the file name.
fn write_titled(folder: &Path, title: &str, bytes: &[u8]) -> Result<String> {
    for number in 1_u32.. {
        let name = if number == 1 {
            format!("{title}.md")
        } else {
            format!("{title} ({number}).md")
        };
        let path = folder.join(&name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes) {
                    let _ = fs::remove_file(path);
                    return Err(error.into());
                }
                return Ok(name);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("file number exhausted")
}

/// A file name for a summary: its first [`SLUG_WORDS`] words, lowercase, joined by `-`.
/// Accented Latin letters lose their accents; other characters split words.
pub fn slug(summary: &str) -> String {
    let words = slug_words(summary);
    if words.is_empty() {
        return "note".to_owned();
    }
    words
        .into_iter()
        .take(SLUG_WORDS)
        .collect::<Vec<_>>()
        .join("-")
}

/// The words of a slug: `text` lowercased with accents folded, split on non-alphanumerics.
pub(crate) fn slug_words(text: &str) -> Vec<String> {
    let mut folded = String::with_capacity(text.len());
    for c in text.chars().flat_map(char::to_lowercase) {
        folded.push(fold_accent(c));
    }
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn fold_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'ý' | 'ÿ' => 'y',
        other => other,
    }
}

/// Not retired by its status (user notes have none, so they count as active).
fn is_active(note: &Note) -> bool {
    !note
        .status()
        .is_some_and(|status| RETIRED.contains(&status))
}

fn superseded_stems(notes: &BTreeMap<String, Note>) -> BTreeSet<String> {
    notes
        .values()
        .filter(|note| !note.belongs_to_user() && is_active(note))
        .filter_map(|note| note.supersedes().map(str::to_owned))
        .collect()
}

fn is_active_note(rel: &str, note: &Note, superseded: &BTreeSet<String>) -> bool {
    let stem = Path::new(rel).file_stem().and_then(OsStr::to_str);
    is_active(note) && !stem.is_some_and(|stem| superseded.contains(stem))
}

/// How long a file's modification time must be in the past, at the moment it is read, before
/// the scan trusts it to tell later edits apart (`modified` and `len` unchanged means the
/// content is unchanged).
///
/// Timestamps are coarse: 2 s on FAT, 1 s on some network mounts, and even on ext4 a write
/// that follows a read within one kernel clock tick gets the same stamp. An edit that keeps the
/// size (`a.md` "alpha" to "bravo") made in the same tick as the read we cached would then look
/// untouched forever. This is git's "racily clean" problem; like git we do not cache a file
/// whose stamp is too close to the read (or in the future, from clock skew): it is read again by
/// the next scan, and is cached once it has settled. So an edit is always seen at once, and a
/// note edited a moment ago costs one extra read. What this cannot see is a writer that restores
/// the old modification time on purpose (`touch -r`, `rsync -t`) and keeps the size.
const MTIME_MARGIN: Duration = Duration::from_secs(2);
/// The most note text kept between scans, per vault. Past it, notes are read every scan.
const NOTE_CACHE_BYTES: usize = 64 << 20;

/// Whether a file stamped `modified` is old enough, when read at `read_at`, to be cached.
fn is_settled(modified: SystemTime, read_at: SystemTime) -> bool {
    read_at
        .checked_sub(MTIME_MARGIN)
        .is_some_and(|limit| modified <= limit)
}

/// What the last scan of one vault read, by note path, valid while the file's modification time
/// and size are the same. It lives in memory for the process (`NOTE_CACHES`), not in
/// `vault-index.json`: the scan has to return the parsed notes, so the index (digests and
/// anchors only) could save the hashing but not the read. The app scans every couple of seconds
/// and keeps one; the CLI scans once and is not helped, nor changed.
#[derive(Default)]
struct NoteCache {
    files: HashMap<String, CachedFile>,
    bytes: usize,
}

struct CachedFile {
    modified: SystemTime,
    len: u64,
    note: Note,
    digest: String,
}

impl NoteCache {
    fn keep(&mut self, rel: &str, file: CachedFile) {
        let size = usize::try_from(file.len).unwrap_or(usize::MAX);
        if self.bytes.saturating_add(size) <= NOTE_CACHE_BYTES {
            self.bytes += size;
            self.files.insert(rel.to_owned(), file);
        }
    }
}

static NOTE_CACHES: Mutex<BTreeMap<PathBuf, NoteCache>> = Mutex::new(BTreeMap::new());

/// Takes the vault's cache out of the process-wide map, so no lock is held while files are
/// read. A scan that overlaps another in the same process just starts with nothing cached.
fn take_note_cache(root: &Path) -> NoteCache {
    NOTE_CACHES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(root)
        .unwrap_or_default()
}

fn store_note_cache(root: &Path, cache: NoteCache) {
    let mut caches = NOTE_CACHES.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.files.is_empty() {
        caches.remove(root);
    } else {
        caches.insert(root.to_owned(), cache);
    }
}

#[cfg(test)]
thread_local! {
    /// Note files read by [`read_note_file`] on this thread, for the scan tests.
    static NOTE_READS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The only place a scan reads a note's content.
fn read_note_file(path: &Path) -> io::Result<String> {
    #[cfg(test)]
    NOTE_READS.with(|reads| reads.borrow_mut().push(path.to_owned()));
    fs::read_to_string(path)
}

/// Points the staleness cache at the project's current `key` (emptying it when the key moved)
/// and follows renames for the entries not yet followed at that key. Marks the index dirty when
/// either changed it.
fn sync_cache_key(index: &mut VaultIndex, project: &Project, key: &Option<String>) {
    if index.cache.key != *key {
        index.cache.key.clone_from(key);
        index.cache.states.clear();
        index.cache.dirty = true;
    }
    if key.is_some() {
        let mut memo = Renames::new();
        for entry in index.notes.values_mut() {
            if !entry.anchors.is_empty() && entry.followed != *key {
                project.follow(entry, &mut memo);
                entry.followed.clone_from(key);
                index.cache.dirty = true;
            }
        }
    }
}

fn cached_note_state(
    cache: &mut index::Cache,
    project: &Project,
    rel: &str,
    entry: &Entry,
    key: &Option<String>,
) -> Staleness {
    let anchors = entry.anchors_key();
    if let Some(cached) = cache
        .states
        .get(rel)
        .filter(|cached| key.is_some() && cached.anchors == anchors)
    {
        return cached.state;
    }
    let state = project.note_state(entry);
    if key.is_some() {
        cache
            .states
            .insert(rel.to_owned(), index::Cached { anchors, state });
        cache.dirty = true;
    }
    state
}

/// Scoped rule, trap, accepted decision, open issue, how, then anything else.
fn type_rank(note: &Note) -> u8 {
    match note.note_type() {
        Some("rule") if note.scope().is_some() => 0,
        Some("trap") => 1,
        Some("decision" | "rule") => 2,
        Some("issue") => 3,
        Some("how") => 4,
        _ => 5,
    }
}

/// Whether an anchor covers `query` or sits under it, by path component; `Some(true)` when the
/// only match is a folder anchor covering the query. Renamed anchors match where they are now
/// and where they were.
fn matches(anchors: &[Anchor], query: &str) -> Option<bool> {
    let mut by_folder = None;
    for anchor in anchors {
        for path in [anchor.path.as_str(), anchor.current_path()] {
            if path == query || under(path, query) {
                return Some(false);
            }
            if anchor.folder && under(query, path) {
                by_folder = Some(true);
            }
        }
    }
    by_folder
}

/// `path` is inside `folder` (`folder` empty: the whole workspace).
fn under(path: &str, folder: &str) -> bool {
    folder.is_empty()
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Note files below `dir`, relative to `root`: markdown outside dot folders, `log/` and the
/// wiki's pages, and not `index.md` at the top.
fn list_notes(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let Some(rel) = rel.to_str().map(|rel| rel.replace('\\', "/")) else {
            continue;
        };
        if entry.file_name().to_string_lossy().starts_with('.')
            || matches!(
                rel.as_str(),
                "log"
                    | "index.md"
                    | "Guide.md"
                    | "Start.md"
                    | schema::TEMPLATES_FOLDER
                    | pages::WIKI_FOLDER
            )
        {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            list_notes(root, &path, out);
        } else if kind.is_file() && rel.ends_with(".md") {
            out.push(rel);
        }
    }
}

/// Note files below `log/`, relative to the vault root.
fn list_log_notes(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let Some(rel) = rel.to_str().map(|rel| rel.replace('\\', "/")) else {
            continue;
        };
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            list_log_notes(root, &path, out);
        } else if kind.is_file() && rel.ends_with(".md") {
            out.push(rel);
        }
    }
}

/// Writes `text` to `path` unless the file is already there.
fn write_new(path: &Path, text: &str) -> Result<()> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => Ok(file.write_all(text.as_bytes())?),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).with_context(|| format!("could not write {}", path.display())),
    }
}

/// Git in the project, read only: hooks, fsmonitor, colour and inherited repository variables
/// off.
pub(crate) fn project_git(workspace: &Path) -> Command {
    #[cfg(test)]
    let mut command = crate::test_git(workspace);
    #[cfg(not(test))]
    let mut command = roomia_platform::programs::git();
    command
        .current_dir(workspace)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
            "-c",
            "color.ui=false",
            "-c",
            "color.diff=false",
            "-c",
            "color.status=false",
        ]);
    remove_git_vars(&mut command);
    command
}

fn remove_git_vars(command: &mut Command) {
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        command.env_remove(key);
    }
}

/// Standard output of a command that succeeded.
pub(crate) fn output(command: &mut Command) -> Option<Vec<u8>> {
    let out = command.stderr(Stdio::null()).output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// Refuses a vault folder that is not a real directory.
fn ensure_folder(folder: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(folder)?.is_dir(),
        "invalid vault folder {}",
        folder.display()
    );
    Ok(())
}

/// Runs a command, failing with its error output.
fn run(command: &mut Command) -> Result<()> {
    let out = command
        .stdout(Stdio::null())
        .output()
        .context("could not run git")?;
    ensure!(
        out.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// A one-line command output without its final newline.
pub(crate) fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out)
        .trim_end_matches(['\n', '\r'])
        .to_owned()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests;

/// The scan's fast path (H10): a vault that did not change is not read again.
#[cfg(test)]
mod scan_cache_tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    struct Setup {
        _dir: tempfile::TempDir,
        vault: Vault,
    }

    impl Setup {
        /// A vault with `count` notes in `knowledge/`, all stamped an hour ago (settled).
        fn with_notes(count: usize) -> Self {
            let dir = tempfile::tempdir().expect("temporary folder");
            let workspace =
                roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room).expect("room folder");
            let vault = Vault::init(&room, &workspace).expect("vault init");
            let setup = Self { _dir: dir, vault };
            for n in 0..count {
                setup.write(&format!("note-{n}"), &format!("body of note {n}"));
                setup.age(&format!("note-{n}"));
            }
            setup
        }

        fn path(&self, name: &str) -> PathBuf {
            self.vault
                .root()
                .join("knowledge")
                .join(format!("{name}.md"))
        }

        fn write(&self, name: &str, body: &str) {
            fs::write(
                self.path(name),
                format!("---\nwriter: leader\n---\n{body}\n"),
            )
            .expect("write note");
        }

        /// Stamps the note an hour in the past, as if it had been left alone for a while.
        fn age(&self, name: &str) {
            self.stamp(name, SystemTime::now() - HOUR);
        }

        fn stamp(&self, name: &str, at: SystemTime) {
            fs::File::options()
                .write(true)
                .open(self.path(name))
                .and_then(|file| file.set_modified(at))
                .expect("set modification time");
        }

        /// `all_notes` and the names of the note files it read, each once: a scan that finds
        /// something to save runs twice (shared pass, then exclusive pass), and a fresh note
        /// is read by both.
        fn scan(&self) -> (Vec<Listed>, Vec<String>) {
            NOTE_READS.with(|reads| reads.borrow_mut().clear());
            let listed = self.vault.all_notes(false).expect("all notes");
            let mut read: Vec<String> = NOTE_READS.with(|reads| {
                reads
                    .borrow()
                    .iter()
                    .filter_map(|path| path.file_stem()?.to_str().map(str::to_owned))
                    .collect()
            });
            read.sort();
            read.dedup();
            (listed, read)
        }

        fn body(listed: &[Listed], name: &str) -> String {
            let path = format!("knowledge/{name}.md");
            let found = listed.iter().find(|l| l.path == path).expect("listed");
            found.note.body.trim().to_owned()
        }
    }

    fn notes_of(listed: &[Listed]) -> Vec<(String, Note)> {
        listed
            .iter()
            .map(|l| (l.path.clone(), l.note.clone()))
            .collect()
    }

    #[test]
    fn unchanged_vault_reads_no_note_on_later_scans() {
        let setup = Setup::with_notes(40);
        let (first, cold) = setup.scan();
        let (second, warm) = setup.scan();
        let (third, again) = setup.scan();
        println!(
            "note files read per scan: cold {}, then {}, then {}",
            cold.len(),
            warm.len(),
            again.len()
        );
        assert_eq!(cold.len(), 40, "the first scan reads every note");
        assert!(
            warm.is_empty(),
            "the second scan of an unchanged vault reads nothing"
        );
        assert!(again.is_empty());
        assert_eq!(notes_of(&first), notes_of(&second));
        assert_eq!(notes_of(&first), notes_of(&third));
    }

    #[test]
    fn idle_scan_does_not_rewrite_the_index() {
        let setup = Setup::with_notes(5);
        setup.scan();
        let index = &setup.vault.index_path;
        let saved = fs::read(index).expect("index saved by the first scan");
        let stamp = fs::metadata(index)
            .and_then(|m| m.modified())
            .expect("stamp");
        setup.scan();
        assert_eq!(fs::read(index).expect("index"), saved);
        assert_eq!(
            fs::metadata(index)
                .and_then(|m| m.modified())
                .expect("stamp"),
            stamp,
            "an unchanged vault saves nothing"
        );
    }

    #[test]
    fn edited_note_is_parsed_again_and_the_rest_are_not() {
        let setup = Setup::with_notes(10);
        setup.scan();
        assert!(setup.scan().1.is_empty());

        // A different size and a new stamp.
        setup.write("note-3", "an edited, longer body");
        let (listed, reads) = setup.scan();
        assert_eq!(reads, ["note-3"], "only the edited note is read");
        assert_eq!(Setup::body(&listed, "note-3"), "an edited, longer body");
        assert_eq!(Setup::body(&listed, "note-4"), "body of note 4");

        // The digest in the index follows the edit.
        let index = setup.vault.load_index();
        let digest = &index.notes["knowledge/note-3.md"].digest;
        let text = fs::read_to_string(setup.path("note-3")).expect("note");
        assert_eq!(digest, &hex(&Sha256::digest(text.as_bytes())));
    }

    #[test]
    fn same_size_edit_with_a_new_stamp_is_parsed_again() {
        let setup = Setup::with_notes(3);
        setup.scan();
        setup.write("note-1", "body of note 9");
        setup.stamp("note-1", SystemTime::now() - HOUR + Duration::from_secs(60));
        let (listed, reads) = setup.scan();
        assert_eq!(reads, ["note-1"]);
        assert_eq!(Setup::body(&listed, "note-1"), "body of note 9");
    }

    #[test]
    fn same_size_edit_in_the_same_tick_is_never_missed() {
        // The racy case: the file is written and read within the stamp's resolution, then
        // edited to the same size. Its stamp is too fresh to trust, so every scan reads it.
        let setup = Setup::with_notes(0);
        setup.write("fresh", "alpha");
        let (listed, reads) = setup.scan();
        assert_eq!(reads, ["fresh"]);
        assert_eq!(Setup::body(&listed, "fresh"), "alpha");
        let before = fs::metadata(setup.path("fresh")).expect("stat");
        setup.write("fresh", "bravo");
        let after = fs::metadata(setup.path("fresh")).expect("stat");
        assert_eq!(before.len(), after.len(), "same size");
        let (listed, reads) = setup.scan();
        assert_eq!(reads, ["fresh"], "a fresh file is read again");
        assert_eq!(Setup::body(&listed, "fresh"), "bravo");

        // Once the stamp has settled, the next scan caches it, and the one after reads nothing.
        setup.age("fresh");
        assert_eq!(setup.scan().1, ["fresh"]);
        assert!(setup.scan().1.is_empty());
    }

    #[test]
    fn stamp_in_the_future_is_not_trusted() {
        let setup = Setup::with_notes(2);
        setup.stamp("note-0", SystemTime::now() + HOUR);
        assert_eq!(setup.scan().1, ["note-0", "note-1"]);
        assert_eq!(
            setup.scan().1,
            ["note-0"],
            "only the future-stamped note keeps being read"
        );
    }

    #[test]
    fn old_index_without_newer_fields_loads_and_upgrades() {
        let setup = Setup::with_notes(3);
        // An index as an older roomia wrote it: no cache, no head, entries with a digest only.
        let old = r#"{"notes": {
            "knowledge/note-0.md": {"digest": "stale-digest"},
            "knowledge/gone.md": {}
        }}"#;
        fs::write(&setup.vault.index_path, old).expect("write old index");
        let loaded = setup.vault.load_index();
        assert_eq!(loaded.notes.len(), 2, "the old index still loads");
        assert_eq!(loaded.notes["knowledge/note-0.md"].digest, "stale-digest");

        let (listed, reads) = setup.scan();
        assert_eq!(listed.len(), 3);
        assert_eq!(
            reads.len(),
            3,
            "nothing in the old index is trusted blindly"
        );
        let index = setup.vault.load_index();
        assert!(!index.notes.contains_key("knowledge/gone.md"));
        let text = fs::read_to_string(setup.path("note-0")).expect("note");
        assert_eq!(
            index.notes["knowledge/note-0.md"].digest,
            hex(&Sha256::digest(text.as_bytes())),
            "the entry is rebuilt from the file"
        );
        assert!(setup.scan().1.is_empty(), "and the next scan reads nothing");
    }

    /// Timing for the plan's 5k-note figure: `cargo test -p roomia-core scan_5k -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "timing only"]
    fn scan_5k_notes_timing() {
        let setup = Setup::with_notes(5000);
        let time = |label: &str| {
            let start = std::time::Instant::now();
            let (listed, reads) = setup.scan();
            println!(
                "{label}: {} notes, {} files read, {:?}",
                listed.len(),
                reads.len(),
                start.elapsed()
            );
        };
        time("cold");
        time("warm");
        time("warm again");
    }

    #[test]
    fn removed_and_new_notes_show_up_and_the_index_follows() {
        let setup = Setup::with_notes(4);
        setup.scan();
        fs::remove_file(setup.path("note-2")).expect("remove");
        setup.write("added", "a new note");
        let (listed, reads) = setup.scan();
        assert_eq!(reads, ["added"], "only the new note is read");
        let paths: Vec<_> = listed.iter().map(|l| l.path.as_str()).collect();
        assert!(!paths.contains(&"knowledge/note-2.md"));
        assert!(paths.contains(&"knowledge/added.md"));
        let index = setup.vault.load_index();
        assert!(!index.notes.contains_key("knowledge/note-2.md"));
        assert!(index.notes.contains_key("knowledge/added.md"));
    }
}
