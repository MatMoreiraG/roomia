//! Scaffold: stub notes, maps, the Start page and agent pages built from the inventory.
//!
//! [`scaffold`] compares an [`inventory::Inventory`] with the notes in the vault. An item with
//! no note gets a stub (properties, a summary from the doc comment or `about`, generated
//! regions; `brief` for a file under [`BRIEF_MAX_LINES`] lines, else `stub`). Items are matched
//! to notes by `path`, `source`, `account`, `paths`, `aliases` or the note's file stem; a user
//! note on the same path counts, so it is never duplicated and never written. Existing notes
//! get only their generated regions and code-owned properties refreshed — prose is never
//! touched. A removed item's note gets `status: removed`; a renamed file's note is renamed and
//! the old name kept as an alias. Module notes get *Files*/*Sub-modules*, `Start.md` gets the
//! top modules, counts, the newest [`SESSIONS_CAP`] sessions, open problems, proposed decisions
//! and the queue, and each room account gets an agent page.
//!
//! One `roomia` commit per applied run, with the `Roomia-Kind: scaffold` trailer.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::Local;

use crate::{
    room::atomic_write,
    vault::{
        CODE_WRITER, Vault,
        inventory::{self, Inventory},
        note::{Frontmatter, Note, Value},
        output, project_git, schema, template, text,
    },
};

/// The newest session rows a *Sessions* region keeps, plus an "and N more" line.
pub const SESSIONS_CAP: usize = 20;
/// A file under this many lines gets a `brief` note instead of a `stub`.
pub const BRIEF_MAX_LINES: usize = 40;
/// The newest jobs an agent page lists.
const AGENT_JOBS_CAP: usize = 50;

const BEGIN: &str = "<!-- roomia:gen";
const END: &str = "<!-- roomia:end";

/// What one [`scaffold`] run did.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Notes created (stubs and agent pages).
    pub created: usize,
    /// Existing notes whose regions or properties changed.
    pub refreshed: usize,
    /// Notes marked `status: removed`.
    pub removed: usize,
    /// Notes moved to a renamed file's title, old name kept as an alias.
    pub renamed: usize,
    /// Items matched by a note code must not write (the person's or an agent's).
    pub suppressed: usize,
    /// Map pages written (`Start.md`, `exceptions.md`, disambiguation notes).
    pub maps: usize,
    /// Whether a commit was made in the vault.
    pub committed: bool,
}

/// Why the scaffold runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The explicit `roomia vault scaffold` command (retroactive fill): new stubs get the
    /// [`REBUILD_TAG`] tag.
    Command,
    /// A job landing (`rescaffold`): new stubs carry no tag.
    Landing,
}

/// The tag marking notes written by the explicit retroactive fill.
pub const REBUILD_TAG: &str = "rebuild";

/// Runs the scaffold. With `apply` false it only checks the vault exists.
pub fn scaffold(
    vault: &Vault,
    inventory: &Inventory,
    apply: bool,
    origin: Origin,
) -> Result<Report> {
    ensure!(vault.exists(), "the vault does not exist yet");
    let mut report = Report::default();
    if !apply {
        return Ok(report);
    }
    let mut notes = read_notes(vault.root())?;
    let items = build_items(inventory);
    let ctx = Scan::new(inventory, vault.root());
    let mut writes: BTreeMap<String, String> = BTreeMap::new();
    let mut deletes: Vec<String> = Vec::new();

    // Match items to notes; a note serves at most one item.
    let mut pairs = Vec::new();
    for (item_index, item) in items.iter().enumerate() {
        for (note_index, note) in notes.iter().enumerate() {
            let score = match_score(item, note);
            if score >= 3 {
                pairs.push((score, item_index, note_index));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut item_note: BTreeMap<usize, usize> = BTreeMap::new();
    let mut note_item: BTreeMap<usize, usize> = BTreeMap::new();
    for (_, item_index, note_index) in pairs {
        if item_note.contains_key(&item_index) || note_item.contains_key(&note_index) {
            continue;
        }
        item_note.insert(item_index, note_index);
        note_item.insert(note_index, item_index);
    }

    // Renames: an unmatched file item whose path a `git diff -M` maps from an unmatched note's
    // `path` takes that note over; the old name becomes an alias.
    let renames = detect_renames(vault.workspace(), &notes);
    let mut used_items: BTreeSet<usize> = item_note.keys().copied().collect();
    for note_index in 0..notes.len() {
        if note_item.contains_key(&note_index) {
            continue;
        }
        let old_path = notes[note_index].note.field("path").map(str::to_owned);
        let Some(old_path) = old_path else { continue };
        let Some(new_path) = renames.get(&old_path) else {
            continue;
        };
        let Some((item_index, item)) = items.iter().enumerate().find(|(index, item)| {
            !used_items.contains(index)
                && matches!(item.subject, Subject::File(_))
                && item.anchor_paths.iter().any(|path| path == new_path)
        }) else {
            continue;
        };
        if !code_owned(&notes[note_index]) {
            // A person or agent note anchored to the old path claims the item as-is; code
            // reads it but never writes into it.
            note_item.insert(note_index, item_index);
            item_note.insert(item_index, note_index);
            used_items.insert(item_index);
            continue;
        }
        let Some(new_rel) = rename_target(&notes, item, &writes) else {
            continue;
        };
        let old_stem = stem(&notes[note_index].rel).to_owned();
        let mut text = notes[note_index].text.clone();
        text = set_field(&text, "path", Value::Text(new_path.clone()));
        text = set_field(&text, "paths", Value::List(vec![new_path.clone()]));
        let mut aliases = notes[note_index]
            .note
            .list("aliases")
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if !old_stem.is_empty() && !aliases.contains(&old_stem) {
            aliases.push(old_stem);
        }
        for alias in &item.aliases {
            if !aliases.contains(alias) {
                aliases.push(alias.clone());
            }
        }
        text = set_field(&text, "aliases", Value::List(aliases));
        deletes.push(notes[note_index].rel.clone());
        writes.insert(new_rel.clone(), text);
        // The moved note keeps its prose; regions refresh below through the normal path.
        let moved_text = writes.get(&new_rel).cloned().unwrap_or_default();
        let moved = Note::parse(&moved_text);
        notes[note_index] = NoteFile {
            rel: new_rel,
            text: moved_text,
            note: moved,
        };
        note_item.insert(note_index, item_index);
        item_note.insert(item_index, note_index);
        used_items.insert(item_index);
        report.renamed += 1;
    }

    // Final note names: every link to a file note must use the name the note really has, so
    // fix them before any region is rendered. A matched note keeps its own name; an unmatched
    // item gets a free path (never one a note, a pending write or a map already holds).
    let mut ctx = ctx;
    let mut taken_rels: BTreeSet<String> = notes
        .iter()
        .map(|note| note.rel.clone())
        .chain(writes.keys().cloned())
        .collect();
    for bare in schema::disambiguate(
        &inventory
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
    )
    .ambiguous
    .keys()
    {
        taken_rels.insert(format!("{}/{bare}.md", schema::Kind::File.folder()));
    }
    let mut stub_rels: BTreeMap<usize, String> = BTreeMap::new();
    for (item_index, item) in items.iter().enumerate() {
        let Subject::File(file) = &item.subject else {
            continue;
        };
        let title = match item_note.get(&item_index) {
            Some(&note_index) => stem(&notes[note_index].rel).to_owned(),
            None => {
                let rel = unused_rel(&taken_rels, &item.rel);
                taken_rels.insert(rel.clone());
                let title = stem(&rel).to_owned();
                stub_rels.insert(item_index, rel);
                title
            }
        };
        ctx.file_titles.insert(file.path.clone(), title);
    }

    // Refresh matched notes code owns; count the rest as suppressed.
    for (item_index, item) in items.iter().enumerate() {
        let Some(&note_index) = item_note.get(&item_index) else {
            continue;
        };
        let note = &notes[note_index];
        if !code_owned(note) {
            report.suppressed += 1;
            continue;
        }
        if let Some(text) = refresh_note(note, item, &ctx) {
            writes.insert(note.rel.clone(), text);
            report.refreshed += 1;
        }
    }

    // Stubs for items no note claimed.
    let checked = head_commit(vault.workspace());
    for (item_index, item) in items.iter().enumerate() {
        if item_note.contains_key(&item_index) {
            continue;
        }
        let rel = stub_rels
            .remove(&item_index)
            .unwrap_or_else(|| free_rel(&notes, &writes, &item.rel));
        let text = render_stub(item, &ctx, &checked, origin);
        writes.insert(rel, text);
        report.created += 1;
    }

    // Removed items: code-owned notes of scaffold kinds whose subject is gone. Only kinds
    // whose schema has a `removed` status are marked (modules do not).
    for (note_index, note) in notes.iter().enumerate() {
        if note_item.contains_key(&note_index) || !removed_candidate(note) {
            continue;
        }
        let can_remove = note
            .note
            .kind()
            .is_some_and(|kind| kind.statuses().contains(&"removed"));
        if !can_remove {
            continue;
        }
        let mut text = note.text.clone();
        let mut changed = false;
        if note.note.status() != Some("removed") {
            text = set_field(&text, "status", Value::Text("removed".into()));
            changed = true;
        }
        if matches!(
            note.note.kind(),
            Some(schema::Kind::File | schema::Kind::Module)
        ) {
            let line = removal_line(vault.workspace(), note, &notes);
            if !text.contains("\nRemoved in [[") && !text.trim_end().ends_with("Removed.") {
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push('\n');
                text.push_str(&line);
                text.push('\n');
                changed = true;
            }
        }
        if changed {
            writes.insert(note.rel.clone(), text);
            report.removed += 1;
        }
    }

    // Maps: Start.md regions, exceptions.md, disambiguation notes.
    report.maps += write_maps(vault, inventory, &notes, &items, &ctx, &mut writes);

    if writes.is_empty() && deletes.is_empty() {
        return Ok(report);
    }
    for (rel, text) in &writes {
        let path = vault.root().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            atomic_write(&path, text.as_bytes())?;
        }
    }
    for rel in &deletes {
        let _ = fs::remove_file(vault.root().join(rel));
    }
    report.committed = commit_vault(vault)?;
    Ok(report)
}

// ---------------------------------------------------------------------------
// Items
// ---------------------------------------------------------------------------

enum Subject<'a> {
    File(&'a inventory::FileEntry),
    Module(&'a inventory::ModuleEntry),
    Command(&'a inventory::CommandEntry),
    Setting(&'a inventory::SettingTable),
    Screen(&'a inventory::ScreenEntry),
    Program,
    Agent(&'a inventory::AgentEntry),
}

struct Item<'a> {
    kind: schema::Kind,
    subject: Subject<'a>,
    title: String,
    /// Vault-relative path, e.g. `files/merge_queue.rs.md`.
    rel: String,
    summary: String,
    status: &'static str,
    /// `(key, value)` pairs written to the front matter, in order.
    properties: Vec<(String, Value)>,
    aliases: Vec<String>,
    /// Workspace paths the note anchors (`paths:`) and sessions match on.
    anchor_paths: Vec<String>,
    /// Extra match keys (sources, names).
    keys: Vec<String>,
}

fn build_items(inv: &Inventory) -> Vec<Item<'_>> {
    let tracked: Vec<&str> = inv.files.iter().map(|f| f.path.as_str()).collect();
    let names = schema::disambiguate(&tracked);
    let module_by_folder: BTreeMap<&str, &str> = inv
        .modules
        .iter()
        .map(|module| (module.path.as_str(), module.title.as_str()))
        .collect();
    let mut items = Vec::new();

    for file in &inv.files {
        let title = names
            .titles
            .get(&file.path)
            .cloned()
            .unwrap_or_else(|| schema::clean_title(file_name(&file.path)));
        let folder = parent_dir(&file.path);
        let module = module_by_folder
            .get(folder)
            .map(|title| (*title).to_owned())
            .or_else(|| file.crate_name.clone())
            .unwrap_or_else(|| "root".to_owned());
        let mut aliases = Vec::new();
        if let Some(module_path) = &file.module_path {
            aliases.push(module_path.clone());
        }
        let mut keys = vec![file.path.clone(), title.to_lowercase()];
        if let Some(module_path) = &file.module_path {
            keys.push(module_path.clone());
        }
        let summary = file
            .doc
            .as_deref()
            .map(|text| clip(text, 200))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{}: not described yet", file_name(&file.path)));
        let status = if file.lines < BRIEF_MAX_LINES {
            "brief"
        } else {
            "stub"
        };
        items.push(Item {
            kind: schema::Kind::File,
            subject: Subject::File(file),
            title,
            rel: String::new(),
            summary,
            status,
            properties: vec![
                ("path".into(), Value::Text(file.path.clone())),
                ("module".into(), Value::Text(format!("[[{module}]]"))),
                ("lines".into(), Value::Text(file.lines.to_string())),
                ("lang".into(), Value::Text(file.lang.clone())),
            ],
            aliases,
            anchor_paths: vec![file.path.clone()],
            keys,
        });
    }

    for module in &inv.modules {
        let path = if module.path.is_empty() {
            ".".to_owned()
        } else {
            module.path.clone()
        };
        let mut keys = vec![module.title.to_lowercase()];
        if !module.path.is_empty() {
            keys.push(module.path.clone());
        }
        items.push(Item {
            kind: schema::Kind::Module,
            subject: Subject::Module(module),
            title: module.title.clone(),
            rel: String::new(),
            summary: format!("{}: not described yet", module.title),
            status: "stub",
            properties: vec![
                ("path".into(), Value::Text(path)),
                (
                    "crate".into(),
                    Value::Text(module.crate_name.clone().unwrap_or_else(|| "none".into())),
                ),
            ],
            aliases: if !module.path.is_empty() {
                vec![module.path.clone()]
            } else {
                Default::default()
            },
            anchor_paths: if module.path.is_empty() {
                Vec::new()
            } else {
                vec![module.path.clone(), format!("{}/", module.path)]
            },
            keys,
        });
    }

    for command in &inv.commands {
        let title = schema::title_for(
            schema::Kind::Command,
            &schema::Source::Command(&command.name),
        );
        let mut properties = vec![
            ("surface".into(), Value::Text(command.surface.clone())),
            (
                "source".into(),
                Value::Text(command.source.clone().unwrap_or_default()),
            ),
        ];
        if let Some(equivalent) = &command.cli_equivalent {
            properties.push(("cli_equivalent".into(), Value::Text(equivalent.clone())));
        }
        let mut anchor_paths = Vec::new();
        if let Some(source) = &command.source {
            anchor_paths.push(source.split('#').next().unwrap_or(source).to_owned());
        }
        let mut keys = vec![title.to_lowercase(), command.name.to_lowercase()];
        if let Some(source) = &command.source {
            keys.push(source.clone());
        }
        items.push(Item {
            kind: schema::Kind::Command,
            subject: Subject::Command(command),
            title,
            rel: String::new(),
            summary: command
                .about
                .as_deref()
                .map(|text| clip(text, 200))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}: not described yet", command.name)),
            status: "stub",
            properties,
            aliases: vec![command.name.clone()],
            anchor_paths,
            keys,
        });
    }

    for table in &inv.settings {
        let title = schema::title_for(
            schema::Kind::Setting,
            &schema::Source::Setting {
                table: &table.table,
                file: &table.file,
            },
        );
        let summary = table
            .keys
            .iter()
            .find_map(|key| key.description.as_deref())
            .map(|text| clip(text, 200))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{title}: not described yet"));
        items.push(Item {
            kind: schema::Kind::Setting,
            subject: Subject::Setting(table),
            title: title.clone(),
            rel: String::new(),
            summary,
            status: "stub",
            properties: vec![
                ("file".into(), Value::Text(table.file.clone())),
                (
                    "keys".into(),
                    Value::List(table.keys.iter().map(|key| key.name.clone()).collect()),
                ),
            ],
            aliases: vec![table.table.clone()],
            anchor_paths: vec![table.source.clone()],
            keys: vec![
                title.to_lowercase(),
                table.file.clone(),
                table.table.clone(),
            ],
        });
    }

    for screen in &inv.screens {
        let title = schema::title_for(
            schema::Kind::Screen,
            &schema::Source::Screen {
                label: &screen.name,
                dialog: screen.kind == inventory::ScreenKind::Dialog,
            },
        );
        items.push(Item {
            kind: schema::Kind::Screen,
            subject: Subject::Screen(screen),
            title: title.clone(),
            rel: String::new(),
            summary: screen
                .doc
                .as_deref()
                .map(|text| clip(text, 200))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}: not described yet", screen.name)),
            status: "stub",
            properties: vec![("source".into(), Value::Text(screen.source.clone()))],
            aliases: Vec::new(),
            anchor_paths: vec![screen.source.clone()],
            keys: vec![title.to_lowercase(), screen.source.clone()],
        });
    }

    for program in &inv.programs {
        let title = schema::title_for(schema::Kind::Program, &schema::Source::Name(&program.name));
        items.push(Item {
            kind: schema::Kind::Program,
            subject: Subject::Program,
            title: title.clone(),
            rel: String::new(),
            summary: program
                .summary
                .as_deref()
                .map(|text| clip(text, 200))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}: not described yet", program.name)),
            status: "stub",
            properties: Vec::new(),
            aliases: Vec::new(),
            anchor_paths: Vec::new(),
            keys: vec![title.to_lowercase(), program.name.to_lowercase()],
        });
    }

    for agent in &inv.agents {
        let title = schema::title_for(schema::Kind::Agent, &schema::Source::Name(&agent.id));
        let mut properties = vec![
            ("adapter".into(), Value::Text(agent.adapter.clone())),
            ("account".into(), Value::Text(agent.id.clone())),
            ("status".into(), Value::Text("active".into())),
        ];
        if let Some(model) = &agent.model {
            properties.push(("model".into(), Value::Text(model.clone())));
        }
        items.push(Item {
            kind: schema::Kind::Agent,
            subject: Subject::Agent(agent),
            title,
            rel: String::new(),
            summary: format!("Agent account {}.", agent.id),
            status: "active",
            properties,
            aliases: agent
                .label
                .as_ref()
                .map(|label| vec![label.clone()])
                .unwrap_or_default(),
            anchor_paths: Vec::new(),
            keys: vec![agent.id.to_lowercase()],
        });
    }

    // Assign vault-relative paths, de-duplicating collisions with ` (2)` suffixes.
    let mut used = BTreeSet::new();
    for item in &mut items {
        let folder = item.kind.folder();
        for number in 1_u32.. {
            let candidate = if number == 1 {
                format!("{folder}/{}.md", item.title)
            } else {
                format!("{folder}/{} ({number}).md", item.title)
            };
            if used.insert(candidate.clone()) {
                item.rel = candidate;
                break;
            }
        }
    }
    items
}

// ---------------------------------------------------------------------------
// Notes on disk
// ---------------------------------------------------------------------------

struct NoteFile {
    /// Path inside the vault, `/`-separated.
    rel: String,
    text: String,
    note: Note,
}

fn read_notes(root: &Path) -> Result<Vec<NoteFile>> {
    let mut files = Vec::new();
    walk_markdown(root, &mut files);
    files.sort();
    let mut notes = Vec::new();
    for path in files {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        notes.push(NoteFile {
            rel: rel.to_string_lossy().replace('\\', "/"),
            note: Note::parse(&text),
            text,
        });
    }
    Ok(notes)
}

fn walk_markdown(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            walk_markdown(&path, out);
        } else if kind.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

/// Everything region and session lookups need, computed once per run.
struct Scan {
    /// Workspace path -> file note title.
    file_titles: BTreeMap<String, String>,
    /// Module folder -> module note title.
    module_titles: BTreeMap<String, String>,
    /// Job session notes, oldest first.
    sessions: Vec<SessionRow>,
}

impl Scan {
    fn new(inv: &Inventory, root: &Path) -> Self {
        let tracked: Vec<&str> = inv.files.iter().map(|f| f.path.as_str()).collect();
        let file_titles = schema::disambiguate(&tracked).titles;
        let module_titles = inv
            .modules
            .iter()
            .map(|module| (module.path.clone(), module.title.clone()))
            .collect();
        Self {
            file_titles,
            module_titles,
            sessions: collect_sessions(root),
        }
    }
}

/// One job session note, reduced to what maps and *Sessions* regions show.
#[derive(Clone, Debug)]
struct SessionRow {
    title: String,
    date: String,
    account: String,
    outcome: String,
    summary: String,
    started: String,
    /// Workspace paths the job changed, from the *Header* region's `Changed:` line.
    paths: Vec<String>,
}

fn collect_sessions(root: &Path) -> Vec<SessionRow> {
    let base = root.join(schema::Kind::Session.folder());
    let mut files = Vec::new();
    walk_markdown(&base, &mut files);
    let mut rows = Vec::new();
    for path in files {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let note = Note::parse(&text);
        if note.kind() != Some(schema::Kind::Session) || note.field("job").is_none() {
            continue;
        }
        let title = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        let date = title
            .rsplit_once(" (")
            .and_then(|(_, date)| date.strip_suffix(')'))
            .or_else(|| note.created())
            .unwrap_or_default()
            .to_owned();
        rows.push(SessionRow {
            title,
            date,
            account: note.field("account").unwrap_or_default().to_owned(),
            outcome: note.field("outcome").unwrap_or_default().to_owned(),
            summary: note.summary().unwrap_or_default().to_owned(),
            started: note.field("started").unwrap_or_default().to_owned(),
            paths: changed_paths(&text),
        });
    }
    rows.sort_by(|a, b| a.started.cmp(&b.started).then(a.title.cmp(&b.title)));
    rows
}

/// The workspace paths of the `- Changed: a, b` line in a session note's header.
fn changed_paths(text: &str) -> Vec<String> {
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("- Changed:") {
            return rest
                .split(", ")
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }
    Vec::new()
}

fn session_line(row: &SessionRow) -> String {
    let time = row.started.get(11..16).unwrap_or_default();
    let mut line = format!(
        "- {} {} [[{}]] {}: {}",
        row.date, time, row.title, row.account, row.outcome
    );
    let summary = clip(row.summary.trim(), 200);
    if !summary.is_empty() {
        line.push_str(". ");
        line.push_str(&summary);
    }
    line
}

/// The rows of `rows` (already newest-first) capped at `cap`, plus the "and N more" line.
fn capped_rows(rows: &[&SessionRow], cap: usize, about: &str) -> String {
    let mut lines: Vec<String> = rows
        .iter()
        .take(cap)
        .map(|&row| session_line(row))
        .collect();
    if rows.len() > cap {
        lines.push(format!(
            "- and {} more: `roomia vault log --about {about}`",
            rows.len() - cap
        ));
    }
    lines.join("\n")
}

fn sessions_for<'c>(item: &Item, ctx: &'c Scan) -> Vec<&'c SessionRow> {
    let mut matching: Vec<&SessionRow> = ctx
        .sessions
        .iter()
        .filter(|row| {
            row.paths.iter().any(|path| match &item.subject {
                Subject::File(file) => path == &file.path,
                Subject::Module(module) => {
                    !module.path.is_empty()
                        && (path == &module.path
                            || path.starts_with(format!("{}/", module.path).as_str()))
                }
                Subject::Command(command) => command
                    .source
                    .as_deref()
                    .and_then(|source| source.split('#').next())
                    .is_some_and(|source| path == source),
                Subject::Setting(table) => path == &table.source,
                Subject::Screen(screen) => path == &screen.source,
                Subject::Program | Subject::Agent(_) => false,
            })
        })
        .collect();
    matching.sort_by(|a, b| b.started.cmp(&a.started).then(b.title.cmp(&a.title)));
    matching
}

fn region_name(section: &str) -> String {
    section
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// `(region name, body)` for every generated section of the item's kind.
fn regions_for(item: &Item, ctx: &Scan) -> Vec<(String, String)> {
    let mut regions = Vec::new();
    for section in item.kind.sections().iter().filter(|s| s.generated) {
        let name = region_name(section.name);
        let body = match &item.subject {
            Subject::File(file) => match name.as_str() {
                "defines" => file
                    .defines
                    .iter()
                    .map(|entry| {
                        let kind = format!("{:?}", entry.kind).to_lowercase();
                        match &entry.doc {
                            Some(doc) => {
                                format!("- `{}` ({kind}) — {}", entry.name, clip(doc, 160))
                            }
                            None => format!("- `{}` ({kind})", entry.name),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                "imports" => file
                    .imports
                    .iter()
                    .map(|entry| {
                        let mut line = format!("- `{}`", entry.path);
                        if let Some(target) = &entry.target_file
                            && let Some(title) = ctx.file_titles.get(target)
                        {
                            line.push_str(&format!(" → [[{title}]]"));
                        }
                        if entry.reexport {
                            line.push_str(" (re-export)");
                        }
                        if entry.glob {
                            line.push_str(" (glob)");
                        }
                        if let Some(alias) = &entry.alias {
                            line.push_str(&format!(" as {alias}"));
                        }
                        line
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                "imported-by" => file
                    .imported_by
                    .iter()
                    .map(|entry| {
                        let title = ctx
                            .file_titles
                            .get(&entry.from_file)
                            .cloned()
                            .unwrap_or_else(|| file_name(&entry.from_file).to_owned());
                        let mut line = format!("- [[{title}]] (`{}`)", entry.path);
                        if entry.reexport {
                            line.push_str(" (re-export)");
                        }
                        line
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                "sessions" => {
                    let rows = sessions_for(item, ctx);
                    capped_rows(&rows, SESSIONS_CAP, &item.title)
                }
                _ => String::new(),
            },
            Subject::Module(module) => match name.as_str() {
                "files" => module
                    .files
                    .iter()
                    .map(|path| {
                        ctx.file_titles
                            .get(path)
                            .map(|title| format!("- [[{title}]]"))
                            .unwrap_or_else(|| format!("- `{path}`"))
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                "sub-modules" => module
                    .submodules
                    .iter()
                    .map(|path| {
                        ctx.module_titles
                            .get(path)
                            .map(|title| format!("- [[{title}]]"))
                            .unwrap_or_else(|| format!("- `{path}`"))
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            },
            Subject::Command(command) => match name.as_str() {
                "options" => command
                    .options
                    .iter()
                    .map(|option| match &option.help {
                        Some(help) => format!("- `{}` — {}", option.name, clip(help, 160)),
                        None => format!("- `{}`", option.name),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                "sessions" => {
                    let rows = sessions_for(item, ctx);
                    capped_rows(&rows, SESSIONS_CAP, &item.title)
                }
                _ => String::new(),
            },
            Subject::Setting(table) => match name.as_str() {
                "keys" => table
                    .keys
                    .iter()
                    .map(|key| {
                        let mut line = format!("- `{}` = {}", key.name, key.default_value);
                        if let Some(description) = &key.description {
                            line.push_str(&format!(" — {}", clip(description, 160)));
                        }
                        line
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            },
            Subject::Agent(agent) => match name.as_str() {
                "jobs" => {
                    let mut mine: Vec<&SessionRow> = ctx
                        .sessions
                        .iter()
                        .filter(|row| row.account == agent.id)
                        .collect();
                    mine.sort_by(|a, b| b.started.cmp(&a.started).then(b.title.cmp(&a.title)));
                    capped_rows(&mine, AGENT_JOBS_CAP, &item.title)
                }
                "lessons" => String::new(),
                _ => String::new(),
            },
            Subject::Screen(_) | Subject::Program => String::new(),
        };
        regions.push((name, body));
    }
    regions
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn stem(rel: &str) -> &str {
    Path::new(rel)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
}

fn in_folder(rel: &str, folder: &str) -> bool {
    rel.strip_prefix(folder)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// How strongly `note` claims `item`: 0 none, 2 a bare stem match outside the kind's folder, 3
/// an alias, 4 a `paths`/`sources` anchor, 5 the kind's key property or the stem in place.
fn match_score(item: &Item, note: &NoteFile) -> u8 {
    // A note of another kind never claims the item; only the same kind or an untyped (the
    // person's) note can. This keeps e.g. session notes from matching agent pages.
    if let Some(kind) = note.note.kind()
        && kind != item.kind
    {
        return 0;
    }
    // A note with a `type` code does not know (`job`, `map`, ...) belongs to something else
    // even when it carries a `path:`/`paths:` of a file (job logs do). Only untyped notes,
    // the person's own, can claim an item without being of its kind.
    if note.note.kind().is_none() && note.note.note_type().is_some_and(|t| !t.trim().is_empty()) {
        return 0;
    }
    let mut score = 0u8;
    let bump = |score: &mut u8, value: u8| *score = (*score).max(value);

    // The kind's key property (`path`, `source`, `account`, `file`).
    let (field, want, weight): (&str, &str, u8) = match &item.subject {
        Subject::File(file) => ("path", file.path.as_str(), 5),
        Subject::Module(module) => (
            "path",
            if module.path.is_empty() {
                "."
            } else {
                module.path.as_str()
            },
            5,
        ),
        Subject::Command(command) => (
            "source",
            command.source.as_deref().unwrap_or(command.name.as_str()),
            5,
        ),
        Subject::Setting(table) => ("file", table.file.as_str(), 2),
        Subject::Screen(screen) => ("source", screen.source.as_str(), 5),
        Subject::Program => ("", "", 0),
        Subject::Agent(agent) => ("account", agent.id.as_str(), 5),
    };
    if !field.is_empty() {
        if note.note.field(field) == Some(want) {
            bump(&mut score, weight);
        }
        if note
            .note
            .paths()
            .into_iter()
            .chain(note.note.list("sources"))
            .any(|anchor| anchor_key(anchor) == anchor_key(want))
        {
            bump(&mut score, 4);
        }
        if note
            .note
            .list("aliases")
            .iter()
            .any(|alias| alias.trim().eq_ignore_ascii_case(want))
        {
            bump(&mut score, 3);
        }
    }

    // The item's anchor paths against the note's `paths:`/`sources:`.
    for anchor in &item.anchor_paths {
        let want = anchor_key(anchor);
        let hit = note
            .note
            .paths()
            .into_iter()
            .chain(note.note.list("sources"))
            .any(|have| anchor_key(have) == want);
        if hit {
            bump(&mut score, 4);
        }
    }

    // Other match keys (command names, source paths, setting tables) against fields and aliases.
    for key in &item.keys {
        if note
            .note
            .list("aliases")
            .iter()
            .any(|alias| alias.trim().eq_ignore_ascii_case(key))
        {
            bump(&mut score, 3);
        }
        if ["path", "source", "account", "file"]
            .iter()
            .any(|field| note.note.field(field) == Some(key.as_str()))
        {
            bump(&mut score, 4);
        }
    }

    // The file stem: strong inside the kind's folder, weak elsewhere.
    let note_stem = stem(&note.rel);
    if !note_stem.is_empty() && note_stem.eq_ignore_ascii_case(&item.title) {
        let folder = item.kind.folder();
        bump(
            &mut score,
            if folder.is_empty() || in_folder(&note.rel, folder) {
                5
            } else {
                2
            },
        );
    }
    if note
        .note
        .aliases()
        .iter()
        .any(|alias| alias.trim().eq_ignore_ascii_case(&item.title))
    {
        bump(&mut score, 3);
    }
    score
}

/// `file`, `folder/` or `file#needle` reduced to the plain path for comparison.
fn anchor_key(anchor: &str) -> String {
    anchor
        .split('#')
        .next()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_owned()
}

/// Whether code may refresh this note's regions and properties: only `writer: roomia` notes.
/// Anything else — the person's notes, an agent's, a legacy note — suppresses the item instead.
fn code_owned(note: &NoteFile) -> bool {
    crate::vault::is_code_writer(note.note.writer())
}

/// Kinds the scaffold manages end to end; their unmatched roomia notes are marked `removed`.
fn scaffold_kind(kind: Option<schema::Kind>) -> bool {
    matches!(
        kind,
        Some(
            schema::Kind::File
                | schema::Kind::Module
                | schema::Kind::Command
                | schema::Kind::Setting
                | schema::Kind::Screen
                | schema::Kind::Program
                | schema::Kind::Agent
        )
    )
}

fn removed_candidate(note: &NoteFile) -> bool {
    code_owned(note) && scaffold_kind(note.note.kind()) && note.note.status() != Some("removed")
}

// ---------------------------------------------------------------------------
// Renames
// ---------------------------------------------------------------------------

/// Old workspace path -> new path, from `git diff -M` against each removed-candidate note's
/// `checked` commit (the project state its anchors were verified at).
fn detect_renames(workspace: &Path, notes: &[NoteFile]) -> BTreeMap<String, String> {
    let mut bases = BTreeSet::new();
    for note in notes.iter().filter(|note| removed_candidate(note)) {
        if let Some(checked) = note.note.checked()
            && checked.len() >= 4
            && checked.bytes().all(|b| b.is_ascii_hexdigit())
        {
            bases.insert(checked.to_owned());
        }
    }
    let mut renames = BTreeMap::new();
    for base in bases {
        let Some(commit) = output(
            project_git(workspace)
                .args(["rev-parse", "--verify", "--quiet"])
                .arg(format!("{base}^{{commit}}")),
        )
        .map(|out| text(&out)) else {
            continue;
        };
        for (from, to) in git_renames(workspace, &commit) {
            renames.insert(from, to);
        }
    }
    renames
}

/// `R<score>` pairs of `git diff --name-status -z -M <base>` (base vs the worktree).
fn git_renames(workspace: &Path, base: &str) -> Vec<(String, String)> {
    let Some(out) = output(
        project_git(workspace)
            .args([
                "diff",
                "--name-status",
                "-z",
                "-M",
                "--no-ext-diff",
                "--ignore-submodules=dirty",
                "--relative",
            ])
            .arg(base)
            .args(["--", "."]),
    ) else {
        return Vec::new();
    };
    let tokens: Vec<String> = out
        .split(|byte| *byte == 0)
        .filter(|token| !token.is_empty())
        .map(|token| String::from_utf8_lossy(token).into_owned())
        .collect();
    let mut renames = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index].as_bytes().first() == Some(&b'R') {
            if let (Some(from), Some(to)) = (tokens.get(index + 1), tokens.get(index + 2)) {
                renames.push((from.clone(), to.clone()));
            }
            index += 3;
        } else {
            index += 2;
        }
    }
    renames
}

/// The vault path a renamed file's note moves to, when free.
fn rename_target(
    notes: &[NoteFile],
    item: &Item,
    writes: &BTreeMap<String, String>,
) -> Option<String> {
    let taken: BTreeSet<&str> = notes
        .iter()
        .map(|note| note.rel.as_str())
        .chain(writes.keys().map(String::as_str))
        .collect();
    let folder = item.kind.folder();
    for number in 1_u32.. {
        let title = if number == 1 {
            item.title.clone()
        } else {
            format!("{} ({number})", item.title)
        };
        let rel = format!("{folder}/{title}.md");
        if !taken.contains(rel.as_str()) {
            return Some(rel);
        }
    }
    None
}

fn removal_line(workspace: &Path, note: &NoteFile, notes: &[NoteFile]) -> String {
    // The commit that deleted the file, then the session note that recorded it.
    if let Some(path) = note.note.field("path")
        && let Some(sha) = output(
            project_git(workspace)
                .args(["log", "--diff-filter=D", "-1", "--format=%H", "--"])
                .arg(path),
        )
        .map(|out| text(&out))
        && !sha.is_empty()
    {
        for other in notes {
            if other.note.kind() == Some(schema::Kind::Session)
                && other.text.contains(sha.as_str())
                && let Some(stem) = Path::new(&other.rel).file_stem().and_then(|s| s.to_str())
            {
                return format!("Removed in [[{stem}]].");
            }
        }
        return format!("Removed in commit `{sha}`.");
    }
    "Removed.".to_owned()
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

fn free_rel(notes: &[NoteFile], writes: &BTreeMap<String, String>, wanted: &str) -> String {
    let taken: BTreeSet<String> = notes
        .iter()
        .map(|note| note.rel.clone())
        .chain(writes.keys().cloned())
        .collect();
    unused_rel(&taken, wanted)
}

/// `wanted`, or the first ` (2)`, ` (3)`... variant of it that is not in `taken`.
fn unused_rel(taken: &BTreeSet<String>, wanted: &str) -> String {
    if !taken.contains(wanted) {
        return wanted.to_owned();
    }
    let (stem, folder) = wanted
        .rsplit_once('/')
        .map(|(dir, file)| (file.trim_end_matches(".md"), dir))
        .unwrap_or((wanted, ""));
    for number in 2_u32.. {
        let rel = if folder.is_empty() {
            format!("{stem} ({number}).md")
        } else {
            format!("{folder}/{stem} ({number}).md")
        };
        if !taken.contains(&rel) {
            return rel;
        }
    }
    wanted.to_owned()
}

/// The full text of a new stub (or agent page) note.
fn render_stub(item: &Item, ctx: &Scan, checked: &str, origin: Origin) -> String {
    let created = Local::now().format("%Y-%m-%d").to_string();
    let mut front = Frontmatter::default();
    front.set("type", Value::Text(item.kind.name().into()));
    front.set("summary", Value::Text(item.summary.clone()));
    front.set("aliases", Value::List(item.aliases.clone()));
    front.set("writer", Value::Text(CODE_WRITER.into()));
    if origin == Origin::Command {
        front.set("tags", Value::List(vec![REBUILD_TAG.into()]));
    }
    front.set("authors", Value::List(Vec::new()));
    front.set("created", Value::Text(created));
    front.set("checked", Value::Text(checked.to_owned()));
    if item.kind.statuses().contains(&item.status) {
        front.set("status", Value::Text(item.status.into()));
    }
    if item.kind.ownership() == schema::Ownership::Collective {
        front.set("verified_by", Value::List(Vec::new()));
    }
    for (key, value) in &item.properties {
        front.set(key, value.clone());
    }
    if !item.anchor_paths.is_empty() {
        front.set("paths", Value::List(item.anchor_paths.clone()));
    }

    let mut body = format!("{}\n", item.summary);
    let regions = regions_for(item, ctx);
    for section in item.kind.sections() {
        body.push_str(&format!("\n## {}\n\n", section.name));
        if section.generated {
            let name = region_name(section.name);
            let content = regions
                .iter()
                .find(|(region, _)| *region == name)
                .map(|(_, body)| body.as_str())
                .unwrap_or_default();
            body.push_str(&region_block(&name, content));
        }
    }
    if let Subject::Agent(agent) = &item.subject {
        let prose = format!(
            "The `{}` account (`{}`) in this room.\n",
            agent.adapter, agent.id
        );
        body = body.replacen(
            "## What it is\n\n",
            &format!("## What it is\n\n{prose}\n"),
            1,
        );
    }
    Note {
        frontmatter: Some(front),
        body,
    }
    .render()
}

/// The text of a matched note with its code-owned properties and regions refreshed, or `None`
/// when nothing would change.
fn refresh_note(note: &NoteFile, item: &Item, ctx: &Scan) -> Option<String> {
    let mut text = note.text.clone();

    for (key, value) in &item.properties {
        text = set_field(&text, key, value.clone());
    }
    if !item.anchor_paths.is_empty() {
        text = set_field(&text, "paths", Value::List(item.anchor_paths.clone()));
    }
    let mut aliases = note
        .note
        .list("aliases")
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for alias in &item.aliases {
        if !aliases.contains(alias) {
            aliases.push(alias.clone());
        }
    }
    text = set_field(&text, "aliases", Value::List(aliases));
    if note
        .note
        .summary()
        .is_none_or(|summary| summary.trim().is_empty())
    {
        text = set_field(&text, "summary", Value::Text(item.summary.clone()));
    }

    // Status: a `removed` note whose item is back is reactivated; stubs may become `brief`.
    let wanted_status = match note.note.status() {
        Some("removed") => Some(item.status),
        Some("stub" | "brief") => Some(item.status),
        _ => None,
    };
    if let Some(status) = wanted_status
        && note.note.status() != Some(status)
        && item.kind.statuses().contains(&status)
    {
        text = set_field(&text, "status", Value::Text(status.into()));
    }
    if note.note.status() == Some("removed") {
        text = strip_removal(&text);
    }

    for (name, body) in regions_for(item, ctx) {
        let heading = item
            .kind
            .sections()
            .iter()
            .find(|section| section.generated && region_name(section.name) == name)
            .map(|section| section.name);
        text = upsert_region(&text, heading, &name, &body);
    }

    (text != note.text).then_some(text)
}

/// Drops the trailing `Removed ...` paragraph a scaffold run appended.
fn strip_removal(text: &str) -> String {
    let trimmed = text.trim_end_matches('\n');
    let mut lines: Vec<&str> = trimmed.lines().collect();
    while lines.last().is_some_and(|line| line.starts_with("Removed")) {
        lines.pop();
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn head_commit(workspace: &Path) -> String {
    output(project_git(workspace).args(["rev-parse", "--verify", "--quiet", "HEAD"]))
        .map(|out| text(&out))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Maps: Start.md, exceptions.md, disambiguation notes
// ---------------------------------------------------------------------------

fn write_maps(
    vault: &Vault,
    inv: &Inventory,
    notes: &[NoteFile],
    items: &[Item],
    ctx: &Scan,
    writes: &mut BTreeMap<String, String>,
) -> usize {
    let mut maps = 0;

    // Start.md: regions with the top modules, coverage counts, latest sessions, open problems,
    // proposed decisions and the queue.
    let start_rel = "Start.md".to_owned();
    let start = notes.iter().find(|note| note.rel == start_rel);
    if start.is_none_or(code_owned) {
        let mut text = start.map(|note| note.text.clone()).unwrap_or_else(|| {
            "---\ntype: map\nsummary: Entry page of the vault.\nwriter: roomia\n---\n# Start\n\n\
                 Read [[Guide]] first: it says how the vault is laid out and how to write in it.\n"
                .to_owned()
        });
        let crate_paths: BTreeSet<&str> = inv
            .modules
            .iter()
            .filter(|module| module.is_crate)
            .map(|module| module.path.as_str())
            .collect();
        let top = inv
            .modules
            .iter()
            .filter(|module| {
                module.is_crate
                    || parent_dir(&module.path).is_empty()
                    || crate_paths.contains(parent_dir(&module.path))
            })
            .map(|module| format!("- [[{}]]", module.title))
            .collect::<Vec<_>>()
            .join("\n");
        let mut counts = String::new();
        for kind in [
            schema::Kind::File,
            schema::Kind::Module,
            schema::Kind::Command,
            schema::Kind::Setting,
            schema::Kind::Screen,
            schema::Kind::Program,
            schema::Kind::Agent,
        ] {
            let expected = items.iter().filter(|item| item.kind == kind).count();
            if expected == 0 {
                continue;
            }
            let on_disk = notes
                .iter()
                .filter(|note| note.note.kind() == Some(kind))
                .count();
            // Stubs written in this same run count, so a second run prints the same numbers.
            let new_stubs = writes
                .iter()
                .filter(|(rel, _)| !notes.iter().any(|note| &note.rel == *rel))
                .filter(|(_, text)| Note::parse(text).kind() == Some(kind))
                .count();
            let have = on_disk + new_stubs;
            counts.push_str(&format!(
                "- {}: {expected} expected, {have} noted\n",
                kind.name()
            ));
        }
        let sessions = ctx
            .sessions
            .iter()
            .rev()
            .take(SESSIONS_CAP)
            .map(session_line)
            .collect::<Vec<_>>()
            .join("\n");
        let titled = |kind: schema::Kind, status: &str| {
            notes
                .iter()
                .filter(|note| note.note.kind() == Some(kind) && note.note.status() == Some(status))
                .map(|note| {
                    format!(
                        "- [[{}]] — {}",
                        stem(&note.rel),
                        clip(note.note.summary().unwrap_or_default(), 120)
                    )
                })
                .take(SESSIONS_CAP)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let queue = vault
            .root()
            .parent()
            .and_then(|room| fs::read_to_string(room.join("vault-queue.json")).ok())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| value.as_array().map(|items| items.len()))
            .map(|count| format!("- {count} notes queued."))
            .unwrap_or_else(|| "- Nothing queued.".to_owned());
        let sections = [
            ("Top modules", "modules", top),
            ("Coverage", "counts", counts.trim_end().to_owned()),
            ("Latest sessions", "sessions", sessions),
            (
                "Open problems",
                "problems",
                titled(schema::Kind::Problem, "open"),
            ),
            (
                "Proposed decisions",
                "decisions",
                titled(schema::Kind::Decision, "proposed"),
            ),
            ("Queue", "queue", queue),
        ];
        let before = text.clone();
        // A page made with the vault lists code folders only once they hold a note.
        if region_exists(&text, "folders") {
            let holds = |folder: &str| {
                (notes.iter().map(|note| note.rel.as_str()))
                    .chain(writes.keys().map(String::as_str))
                    .any(|rel| rel.split_once('/').is_some_and(|(top, _)| top == folder))
            };
            text = set_region(&text, "folders", &template::start_folders(holds));
        }
        for (heading, name, body) in sections {
            text = upsert_region(&text, Some(heading), name, &body);
        }
        if text != before {
            writes.insert(start_rel, text);
            maps += 1;
        }
    }

    // exceptions.md: created once, then the person's.
    let exceptions_rel = "exceptions.md".to_owned();
    if !notes.iter().any(|note| note.rel == exceptions_rel) {
        writes.insert(
            exceptions_rel,
            "---\ntype: map\nsummary: Linker exceptions, edited by hand.\nwriter: roomia\n---\n\
             # Exceptions\n\nOne exception per line: a name the linker leaves alone, with the reason.\n"
                .to_owned(),
        );
        maps += 1;
    }

    // Disambiguation notes: a bare file name shared by several tracked files lists each note.
    let tracked: Vec<&str> = inv.files.iter().map(|f| f.path.as_str()).collect();
    for (bare, _) in schema::disambiguate(&tracked).ambiguous {
        // The final names of the notes, which may differ from the computed titles.
        let mut titles: Vec<&str> = inv
            .files
            .iter()
            .filter(|file| schema::clean_title(file_name(&file.path)) == bare)
            .filter_map(|file| ctx.file_titles.get(&file.path).map(String::as_str))
            .collect();
        titles.sort_unstable();
        titles.dedup();
        let rel = format!("{}/{}.md", schema::Kind::File.folder(), bare);
        let mut body = format!("# {bare}\n\nFiles named `{bare}`:\n");
        for title in titles {
            body.push_str(&format!("- [[{title}]]\n"));
        }
        let text =
            format!("---\ntype: map\nsummary: Files named {bare}.\nwriter: roomia\n---\n{body}");
        match notes.iter().find(|note| note.rel == rel) {
            None => {
                writes.insert(rel, text);
                maps += 1;
            }
            Some(note) if code_owned(note) && note.text != text => {
                writes.insert(rel, text);
                maps += 1;
            }
            _ => {}
        }
    }
    maps
}

// ---------------------------------------------------------------------------
// Commit
// ---------------------------------------------------------------------------

fn vault_git(root: &Path) -> std::process::Command {
    let mut command = roomia_platform::programs::git();
    command
        .current_dir(root)
        .stdin(std::process::Stdio::null())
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
        ]);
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
    command
}

/// `git add -A` then one `roomia` commit with the scaffold trailer, when anything is staged.
fn commit_vault(vault: &Vault) -> Result<bool> {
    let root = vault.root();
    if !root.join(".git").exists() {
        return Ok(false);
    }
    let out = vault_git(root)
        .args(["add", "--all", "--", "."])
        .output()
        .context("could not run git in the vault")?;
    ensure!(
        out.status.success(),
        "git add failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let staged = vault_git(root)
        .args(["diff", "--cached", "--quiet"])
        .status()?;
    if staged.success() {
        return Ok(false);
    }
    let out = vault_git(root)
        .args([
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            "Scaffold vault notes",
            "-m",
            "Roomia-Kind: scaffold",
            "--allow-empty",
        ])
        .output()?;
    ensure!(
        out.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(true)
}

// ---------------------------------------------------------------------------
// Small markdown helpers (compatible with vault::generated, which is crate-private)
// ---------------------------------------------------------------------------

fn region_block(name: &str, body: &str) -> String {
    let nl = "\n";
    let mut out = format!("{BEGIN} {name} -->{nl}");
    let body = body.trim_end_matches(['\r', '\n']);
    if !body.is_empty() {
        out.push_str(&body.replace("\r\n", "\n"));
        out.push_str(nl);
    }
    out.push_str(&format!("{END} {name} -->{nl}"));
    out
}

/// Byte offset where the body starts: just after the closing `---` of the front matter.
fn body_start(text: &str) -> usize {
    let mut offset = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        offset += line.len();
        if index == 0 {
            if line.trim_end() != "---" {
                return 0;
            }
        } else if line.trim_end() == "---" {
            return offset;
        }
    }
    0
}

fn detect_newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// Replaces the body of the first well-formed region `name`, or inserts the region before a
/// `## Related` heading (or at the end) when absent. Idempotent.
fn set_region(text: &str, name: &str, body: &str) -> String {
    let nl = detect_newline(text);
    let start = body_start(text);
    let block = region_block(name, body);
    let begin = format!("{BEGIN} {name} -->");
    let end = format!("{END} {name} -->");

    let mut offset = start;
    let mut open: Option<usize> = None;
    for line in text[start..].split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']).trim();
        if open.is_none() && trimmed == begin {
            open = Some(line_start);
            continue;
        }
        if open.is_some() && trimmed == end {
            let span = open.take().unwrap()..offset;
            let mut out = String::with_capacity(text.len() + block.len());
            out.push_str(&text[..span.start]);
            out.push_str(&block);
            out.push_str(&text[span.end..]);
            return out;
        }
    }
    insert_block(text, start, &block, nl)
}

/// Inserts `block` before the first level-1/2 `Related` heading after `body_start`, else at EOF.
fn insert_block(text: &str, body_start_offset: usize, block: &str, nl: &str) -> String {
    let double_nl = format!("{nl}{nl}");
    let mut offset = body_start_offset;
    for line in text[body_start_offset..].split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']).trim_start();
        let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
        if (1..=2).contains(&hashes) && trimmed[hashes..].trim_end_matches('#').trim() == "Related"
        {
            let mut out = String::with_capacity(text.len() + block.len() + nl.len() * 3);
            let before = &text[..line_start];
            out.push_str(before);
            if !before.ends_with(nl) {
                out.push_str(nl);
            }
            if before.len() > body_start_offset && !before.ends_with(double_nl.as_str()) {
                out.push_str(nl);
            }
            out.push_str(block);
            out.push_str(nl);
            out.push_str(&text[line_start..]);
            return out;
        }
    }
    let mut out = String::with_capacity(text.len() + block.len() + nl.len() * 2);
    out.push_str(text);
    if !text.is_empty() {
        if !text.ends_with(nl) {
            out.push_str(nl);
            out.push_str(nl);
        } else if text.len() > body_start_offset && !text.ends_with(double_nl.as_str()) {
            out.push_str(nl);
        }
    }
    out.push_str(block);
    out
}

/// Sets the region `name`, adding its `## heading` first when the section is missing entirely.
fn upsert_region(text: &str, heading: Option<&str>, name: &str, body: &str) -> String {
    if region_exists(text, name) {
        return set_region(text, name, body);
    }
    let nl = detect_newline(text);
    let block = region_block(name, body);
    if let Some(heading) = heading {
        let needle = format!("## {heading}");
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            offset += line.len();
            if line.trim_end().trim_end_matches('#').trim() == needle {
                let mut out = String::with_capacity(text.len() + block.len() + nl.len() * 2);
                out.push_str(&text[..offset]);
                out.push_str(nl);
                out.push_str(&block);
                out.push_str(nl);
                out.push_str(&text[offset..]);
                return out;
            }
        }
        let section = format!("## {heading}{nl}{nl}{block}");
        return insert_block(text, body_start(text), &section, nl);
    }
    insert_block(text, body_start(text), &block, nl)
}

fn region_exists(text: &str, name: &str) -> bool {
    let begin = format!("{BEGIN} {name} -->");
    text.lines().any(|line| line.trim() == begin)
}

/// The `key: value` line for a frontmatter field, quoted the way `Frontmatter` writes it.
fn field_line(key: &str, value: &Value) -> String {
    let mut front = Frontmatter::default();
    front.set(key, value.clone());
    front
        .render()
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

/// Replaces or appends `key` inside the front matter, leaving the rest of the note verbatim.
fn set_field(text: &str, key: &str, value: Value) -> String {
    let line = field_line(key, &value);
    let start = body_start(text);
    if start == 0 {
        return format!("---\n{line}\n---\n{text}");
    }
    let open_end = text.find('\n').map(|i| i + 1).unwrap_or(0);
    let mut out = String::with_capacity(text.len() + line.len() + 8);
    out.push_str(&text[..open_end]);
    let block = &text[open_end..start];
    let mut lines: Vec<&str> = block.lines().collect();
    let fence = lines.pop().unwrap_or("---");
    let mut replaced = false;
    for existing in lines {
        let is_field = !existing.starts_with(char::is_whitespace)
            && existing
                .split_once(':')
                .is_some_and(|(name, _)| name.trim() == key);
        if is_field {
            if !replaced {
                out.push_str(&line);
                replaced = true;
            }
        } else {
            out.push_str(existing);
        }
        out.push('\n');
    }
    if !replaced {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(fence);
    out.push('\n');
    out.push_str(&text[start..]);
    out
}

fn clip(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::inventory::Options as InventoryOptions;

    fn git(workspace: &Path, args: &[&str]) {
        let out = project_git(workspace)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        workspace: PathBuf,
        room: PathBuf,
        vault: Vault,
    }

    fn fixture(files: &[(&str, &str)]) -> Fixture {
        let dir = tempfile::tempdir().expect("temporary folder");
        let workspace = dir.path().join("ws");
        fs::create_dir_all(&workspace).expect("workspace");
        for (rel, text) in files {
            let path = workspace.join(rel);
            fs::create_dir_all(path.parent().unwrap()).expect("parent");
            fs::write(path, text).expect("write fixture");
        }
        git(&workspace, &["init", "--quiet", "--initial-branch=main"]);
        git(&workspace, &["add", "--all", "--", "."]);
        git(&workspace, &["commit", "--quiet", "-m", "init"]);
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room");
        let vault = Vault::init(&room, &workspace).expect("vault init");
        Fixture {
            _dir: dir,
            workspace,
            room,
            vault,
        }
    }

    fn inventory_of(fx: &Fixture) -> Inventory {
        crate::vault::inventory::collect(
            &fx.workspace,
            &InventoryOptions {
                room: Some(fx.room.clone()),
                ..InventoryOptions::default()
            },
        )
        .expect("inventory")
    }

    fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut files = Vec::new();
        walk_markdown(root, &mut files);
        files
            .into_iter()
            .filter_map(|path| {
                let rel = path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
                fs::read(&path).ok().map(|bytes| (rel, bytes))
            })
            .collect()
    }

    #[test]
    fn scaffolding_twice_gives_no_diff() {
        let fx = fixture(&[
            ("src/lib.rs", "//! The fixture crate.\n\npub mod alpha;\n"),
            ("src/alpha.rs", "//! Alpha items.\n\npub struct Alpha;\n"),
            ("README.md", "# Fixture\n"),
        ]);
        let inv = inventory_of(&fx);
        let first = scaffold(&fx.vault, &inv, true, Origin::Landing).expect("first scaffold");
        assert!(first.created > 0, "{first:?}");
        let before = snapshot(fx.vault.root());
        assert!(
            before.contains_key("files/lib.rs.md"),
            "{:?}",
            before.keys().collect::<Vec<_>>()
        );
        let second = scaffold(&fx.vault, &inv, true, Origin::Landing).expect("second scaffold");
        let after = snapshot(fx.vault.root());
        let changed: Vec<_> = after
            .iter()
            .filter(|(k, v)| before.get(*k) != Some(*v))
            .map(|(k, _)| k.clone())
            .chain(before.keys().filter(|k| !after.contains_key(*k)).cloned())
            .collect();
        assert!(changed.is_empty(), "second scaffold changed: {changed:?}");
        assert!(!second.committed, "{second:?}");
    }

    #[test]
    fn a_rename_keeps_the_old_alias() {
        let fx = fixture(&[
            ("src/lib.rs", "//! The fixture crate.\n"),
            ("src/old.rs", "//! Old name.\n\npub fn old() {}\n"),
        ]);
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("first scaffold");
        assert!(fx.vault.root().join("files/old.rs.md").is_file());

        git(&fx.workspace, &["mv", "src/old.rs", "src/new.rs"]);
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("second scaffold");

        let new_note = fx.vault.root().join("files/new.rs.md");
        assert!(
            new_note.is_file(),
            "{:?}",
            snapshot(fx.vault.root()).keys().collect::<Vec<_>>()
        );
        assert!(!fx.vault.root().join("files/old.rs.md").exists());
        let text = fs::read_to_string(&new_note).expect("read renamed note");
        let note = Note::parse(&text);
        assert_eq!(note.field("path"), Some("src/new.rs"));
        assert!(
            note.aliases().contains(&"old.rs"),
            "aliases: {:?}",
            note.aliases()
        );
        assert_ne!(note.status(), Some("removed"));
    }

    #[test]
    fn module_maps_link_non_source_files_that_resolve() {
        let fx = fixture(&[
            ("src/lib.rs", "//! The fixture crate.\n\npub mod alpha;\n"),
            ("src/alpha.rs", "//! Alpha items.\n\npub struct Alpha;\n"),
            ("src/notes.md", "# Notes\n"),
            ("src/data.json", "{}\n"),
        ]);
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("scaffold");
        let files = snapshot(fx.vault.root());
        let linked = files.values().any(|bytes| {
            let text = String::from_utf8_lossy(bytes);
            text.contains("[[notes.md]]") && text.contains("[[data.json]]")
        });
        assert!(
            linked,
            "no module map links both files: {:?}",
            files.keys().collect::<Vec<_>>()
        );
        let report = fx.vault.lint().expect("lint");
        assert!(
            report.broken_links.is_empty(),
            "broken links: {:?}",
            report.broken_links
        );
    }

    #[test]
    fn a_user_note_on_the_same_path_suppresses_the_stub() {
        let fx = fixture(&[
            ("src/lib.rs", "//! The fixture crate.\n"),
            ("src/util.rs", "//! Utilities.\n\npub fn util() {}\n"),
        ]);
        // The person's own note anchored at the same file, written before the scaffold.
        let user = fx.vault.root().join("user/my-util-note.md");
        fs::create_dir_all(user.parent().unwrap()).expect("user folder");
        let user_text = "---\npaths:\n  - src/util.rs\n---\nMy notes on util.\n";
        fs::write(&user, user_text).expect("user note");

        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("scaffold");

        assert!(!fx.vault.root().join("files/util.rs.md").exists());
        assert!(fx.vault.root().join("files/lib.rs.md").is_file());
        assert_eq!(fs::read_to_string(&user).unwrap(), user_text);
    }

    #[test]
    fn command_stubs_carry_the_rebuild_tag_and_landing_stubs_do_not() {
        let fx = fixture(&[("src/lib.rs", "//! The fixture crate.\n")]);
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Command).expect("scaffold");
        let text = fs::read_to_string(fx.vault.root().join("files/lib.rs.md")).unwrap();
        let note = Note::parse(&text);
        assert_eq!(note.writer(), Some(CODE_WRITER), "{text}");
        assert_eq!(note.list("tags"), vec!["rebuild"], "{text}");
        let report = fx.vault.lint().expect("lint");
        assert!(
            report.missing_properties.is_empty()
                && report.bad_status.is_empty()
                && report.missing_sections.is_empty()
                && report.broken_links.is_empty()
                && report.secrets.is_empty(),
            "{report:?}"
        );

        let fx = fixture(&[("src/lib.rs", "//! The fixture crate.\n")]);
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("scaffold");
        let text = fs::read_to_string(fx.vault.root().join("files/lib.rs.md")).unwrap();
        let note = Note::parse(&text);
        assert_eq!(note.writer(), Some(CODE_WRITER), "{text}");
        assert!(note.list("tags").is_empty(), "{text}");
        let report = fx.vault.lint().expect("lint");
        assert!(
            report.missing_properties.is_empty()
                && report.bad_status.is_empty()
                && report.missing_sections.is_empty()
                && report.broken_links.is_empty()
                && report.secrets.is_empty(),
            "{report:?}"
        );
        // A second run still refreshes the stub: it stays code-owned.
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("rescaffold");
        let again = fs::read_to_string(fx.vault.root().join("files/lib.rs.md")).unwrap();
        assert_eq!(Note::parse(&again).writer(), Some(CODE_WRITER));
    }

    #[test]
    fn every_file_gets_its_own_note_and_links_use_final_names() {
        let fx = fixture(&[
            ("a/merge.rs", "//! A merge.\n"),
            ("b/merge.rs", "//! B merge.\n"),
            ("c/lone.rs", "//! Lone.\n\nuse crate::merge;\n"),
            ("NOTES.md", "# Notes\n"),
            ("crates/NOTES.md", "# Crate notes\n"),
        ]);
        // A job log carries `path:` of a file but is not a file note: it must not claim it.
        let log = fx.vault.root().join("log/jobs/2026-12/abc12.md");
        fs::create_dir_all(log.parent().unwrap()).expect("log folder");
        fs::write(
            &log,
            "---\ntype: job\nwriter: roomia\npaths: [a/merge.rs]\npath: a/merge.rs\n---\nA job.\n",
        )
        .expect("job log");
        // A stale note already sits on the name the second merge.rs would take.
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("scaffold");
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("rescaffold");

        let root = fx.vault.root();
        let mut stems = BTreeSet::new();
        for file in &inv.files {
            let found: Vec<_> = snapshot(root)
                .into_iter()
                .filter(|(rel, bytes)| {
                    rel.starts_with("files/")
                        && String::from_utf8_lossy(bytes)
                            .contains(&format!("path: {}\n", file.path))
                })
                .collect();
            assert_eq!(
                found.len(),
                1,
                "{}: {:?}",
                file.path,
                found.iter().map(|f| &f.0).collect::<Vec<_>>()
            );
            assert!(
                stems.insert(found[0].0.clone()),
                "duplicate name {}",
                found[0].0
            );
        }
        let report = fx.vault.lint().expect("lint");
        assert!(report.broken_links.is_empty(), "{:?}", report.broken_links);
    }

    #[test]
    fn links_follow_a_note_that_kept_an_older_name() {
        let fx = fixture(&[
            ("a/merge.rs", "//! A merge.\n"),
            ("b/merge.rs", "//! B merge.\n"),
            ("c/user.rs", "//! User.\n\nuse crate::merge;\n"),
        ]);
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("scaffold");
        // Rename a note on disk; its `path:` still claims the file.
        let from = fx.vault.root().join("files/merge.rs (a).md");
        assert!(
            from.is_file(),
            "{:?}",
            snapshot(fx.vault.root()).keys().collect::<Vec<_>>()
        );
        fs::rename(&from, fx.vault.root().join("files/Old name.md")).expect("rename note");
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("rescaffold");
        let report = fx.vault.lint().expect("lint");
        assert!(report.broken_links.is_empty(), "{:?}", report.broken_links);
        assert!(!fx.vault.root().join("files/merge.rs (a).md").exists());
    }

    #[test]
    fn small_files_become_briefs_and_maps_are_written() {
        let fx = fixture(&[
            ("src/lib.rs", "//! Tiny.\n"),
            (
                "src/big.rs",
                &format!("//! Big.\n\n{}", "pub fn f() {{}}\n".repeat(60)),
            ),
        ]);
        let inv = inventory_of(&fx);
        scaffold(&fx.vault, &inv, true, Origin::Landing).expect("scaffold");
        let small = fs::read_to_string(fx.vault.root().join("files/lib.rs.md")).unwrap();
        assert!(small.contains("status: brief"), "{small}");
        let big = fs::read_to_string(fx.vault.root().join("files/big.rs.md")).unwrap();
        assert!(big.contains("status: stub"), "{big}");
        let mods: Vec<_> = fs::read_dir(fx.vault.root().join("modules"))
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(
            fx.vault.root().join("modules/ws › src.md").is_file(),
            "modules: {mods:?}"
        );
        let start = fs::read_to_string(fx.vault.root().join("Start.md")).unwrap();
        assert!(start.contains("roomia:gen modules"), "{start}");
        assert!(start.contains("roomia:gen counts"));
        assert!(start.contains("`modules/` has"), "{start}");
        assert!(fx.vault.root().join("exceptions.md").is_file());
    }
}
