//! The gardener: batches, packets, reply parser and validation (§6.2 steps 3-7, §6.4).
//!
//! **Queue.** `<room>/vault-queue.json` holds one entry per note waiting for prose, most urgent
//! first. Priorities, from first to last: marked wrong by the person ([`PRIORITY_MARKED`]),
//! contradicted by a job, stale, routed facts, stub. A note is queued once and keeps its most
//! urgent entry. Routing (`route.rs`) adds facts, corrections and candidate stubs;
//! `Vault::after_landing` adds the person's marks, stale notes and the stubs a landing made.
//!
//! **Batches** ([`Vault::garden_plan`]). Every collective note (file, module, command, setting,
//! screen, program, concept) that is a `stub` or queued gets a place in one batch. Files batch by
//! source folder, at most [`BATCH_LINES`] source lines and [`BATCH_NOTES`] notes, the folder's
//! module note last. A file over [`OUTLINE_MIN_LINES`] lines is its own batch and is sent as an
//! outline. Commands batch by top-level subcommand (MCP tools together), settings by file,
//! screens and programs by kind, concepts [`CONCEPT_BATCH_NOTES`] at a time. Queued batches come
//! first. `only` keeps the notes whose source is under a workspace path.
//!
//! **Packet** ([`Vault::garden_packet`]). The prompt of a read-only job: the rules and a Guide
//! excerpt, the reply format, then per note its sections and length bounds, the current note,
//! `git log -5 --format='%h %s'` of its source and the source itself (an outline for large
//! files; `git diff checked..HEAD` instead for a refresh, sent in chunks of at most
//! [`DIFF_LINES`] lines, one call each and applied in order).
//!
//! **Reply** ([`parse_reply`]): `=== note: TITLE ===` blocks with a `summary:` line and `## `
//! sections, and for concepts `=== verdict: TITLE | not a concept ===` or
//! `=== verdict: TITLE | alias-of: OTHER ===`.
//!
//! **Validation** ([`validate`]): the title is in the batch; the required sections are present and
//! not empty; the summary is one line of at most 120 characters and not just the name; the prose
//! is within [`word_bounds`] and no section is over [`SECTION_WORDS`] words; every inline-code
//! identifier exists (`coverage::fact_check_with`, with `git grep -F -q` as fallback); no secret.
//! A passing note replaces the stub prose (regions kept) and becomes `written`, `checked: HEAD`,
//! `verified_by: []`, `authors += account`, then goes to the linker. A failing note stays as it
//! was, with the reasons in a `<!-- garden: ... -->` comment; the caller retries the failed notes
//! once on another agent.
//!
//! **Budget.** Each run is a line in `<room>/vault-garden.jsonl` with its tokens; the day's sum is
//! held against `[vault] garden_daily_tokens` ([`spent_on`], [`estimate_tokens`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, Local};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    CODE_WRITER, Vault, atomic_write,
    coverage::{FactKind, fact_check_with, scan_secrets},
    generated::{begin_marker, end_marker},
    inventory::{FileEntry, Inventory, OUTLINE_MIN_LINES},
    lint::list_markdown,
    note::{Note, SUMMARY_CHARS, Value},
    output, project_git,
    route::{QUEUE_FILE, QueueEntry, enqueue},
    schema::{Kind, Ownership, USER_FOLDER},
    template::GUIDE,
    text as git_text,
    write::write_numbered,
};

pub(crate) use super::route::{PRIORITY_MARKED, PRIORITY_STALE, PRIORITY_STUB};

/// The `routes` kind garden jobs ask for: only agents listing `routes = ["vault"]` in
/// routing.toml are picked, so the room chooses its gardeners.
pub const ROUTE_KIND: &str = "vault";
/// Standalone reasons persisted on garden jobs, including explicit retries and reviews.
pub const BATCH_REASON_PREFIX: &str = "standalone: vault garden batch ";
pub const REVIEW_REASON_PREFIX: &str = "standalone: vault garden review of ";
/// One line per garden run, in the room folder.
pub const LOG_FILE: &str = "vault-garden.jsonl";
/// The most source lines one batch carries.
pub const BATCH_LINES: usize = 3_000;
/// The most notes one batch asks for.
pub const BATCH_NOTES: usize = 8;
/// The most concepts one batch asks for.
pub const CONCEPT_BATCH_NOTES: usize = 10;
/// The most lines the outline of a large file takes.
pub const OUTLINE_LINES: usize = 2_000;
/// A refresh sends its diff since `checked` in chunks of at most this many lines each.
pub const DIFF_LINES: usize = 300;
/// The most words one section may have.
pub const SECTION_WORDS: usize = 200;
/// `[vault] garden_daily_tokens` when unset: 0, no daily garden spend.
pub const DEFAULT_DAILY_TOKENS: u64 = 0;
/// Queued notes of one source folder that start a batch for it on the next scheduling pass.
pub const AUTO_BATCH_NOTES: usize = 8;
/// What a gardener writes per note, for the estimate before a call.
const OUTPUT_TOKENS_PER_NOTE: u64 = 700;
/// Files under this many lines get the tighter file word bounds.
const SMALL_FILE_LINES: usize = 300;
/// Lines of `NOTES.md` a concept carries into its packet.
const CONCEPT_NOTES_LINES: usize = 40;
/// Handlers a command carries into its packet, and the lines of each.
const HANDLERS: usize = 3;
const HANDLER_LINES: usize = 150;

/// When the person's marks were last queued, in the room folder, so a mark is queued once and
/// not again at every landing after a batch took it off.
const MARKS_FILE: &str = "vault-marks.json";

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct MarksSeen {
    until: Option<DateTime<FixedOffset>>,
}

/// The time up to which the person's marks are already queued; `None` before the first landing.
pub(crate) fn marks_seen(room: &Path) -> Option<DateTime<FixedOffset>> {
    let bytes = fs::read(room.join(MARKS_FILE)).ok()?;
    serde_json::from_slice::<MarksSeen>(&bytes).ok()?.until
}

pub(crate) fn set_marks_seen(room: &Path, until: DateTime<FixedOffset>) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(&MarksSeen { until: Some(until) })?;
    bytes.push(b'\n');
    atomic_write(&room.join(MARKS_FILE), &bytes)
}

/// The newest mark the person or the leader left on a note (`- AT WHO: marked wrong…`, as
/// `roomia note mark` writes it), with its line. A job's correction (`WHO (job ID): marked…`)
/// is not the person's: routing already queued it as a contradiction.
pub(crate) fn person_mark(text: &str) -> Option<(DateTime<FixedOffset>, &str)> {
    text.lines()
        .filter_map(|line| {
            let (at, rest) = line.strip_prefix("- ")?.split_once(' ')?;
            let (who, said) = rest.split_once(": ")?;
            let marked = said.strip_prefix("marked ").is_some_and(|status| {
                status.starts_with("wrong") || status.starts_with("outdated")
            });
            (marked && !who.contains("(job ")).then_some(())?;
            Some((DateTime::parse_from_rfc3339(at).ok()?, said))
        })
        .max_by_key(|(at, _)| *at)
}

/// The queue in `room`, most urgent first; empty when the file is missing or blank.
pub(crate) fn read_queue(room: &Path) -> Result<Vec<QueueEntry>> {
    let path = room.join(QUEUE_FILE);
    match fs::read(&path) {
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(Vec::new()),
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("could not read {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn write_queue(room: &Path, queue: &[QueueEntry]) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(queue)?;
    bytes.push(b'\n');
    atomic_write(&room.join(QUEUE_FILE), &bytes)
}

/// Adds `entries` to the queue in `room` and drops entries whose note is no longer in `vault`
/// (renamed or deleted since). Writes the file only when it changed. Returns how many of
/// `entries` were new or moved up. The caller holds the vault lock.
pub(crate) fn queue_notes(room: &Path, vault: &Path, entries: Vec<QueueEntry>) -> Result<usize> {
    let mut queue = read_queue(room)?;
    let before = queue.clone();
    let mut raised = 0;
    for entry in entries {
        let current = queue
            .iter()
            .find(|queued| queued.path == entry.path)
            .map(|queued| queued.priority);
        if current.is_none_or(|priority| entry.priority < priority) {
            raised += 1;
        }
        enqueue(&mut queue, entry);
    }
    queue.retain(|entry| vault.join(&entry.path).is_file());
    if queue != before {
        write_queue(room, &queue)?;
    }
    Ok(raised)
}

/// Takes `done` off the queue in `room`. The caller holds the vault lock.
fn unqueue(room: &Path, done: &BTreeSet<&str>) -> Result<()> {
    let mut queue = read_queue(room)?;
    let before = queue.len();
    queue.retain(|entry| !done.contains(entry.path.as_str()));
    if queue.len() != before {
        write_queue(room, &queue)?;
    }
    Ok(())
}

/// A queue entry made by code, not by a job's report.
pub(crate) fn entry(
    path: &str,
    priority: u8,
    reason: String,
    job: Option<&str>,
    at: &str,
) -> QueueEntry {
    QueueEntry {
        path: path.to_owned(),
        priority,
        reason,
        job: job.map(str::to_owned),
        at: at.to_owned(),
        extra: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Validation numbers
// ---------------------------------------------------------------------------------------------

/// The words a note's prose may have (generated regions and `Related` left out): file 60-500
/// (60-250 for files under 300 lines), module 80-500, command, setting, screen and program
/// 40-300, concept 80-600. `None` for kinds the gardener does not write.
pub fn word_bounds(kind: Kind, lines: usize) -> Option<(usize, usize)> {
    match kind {
        Kind::File if lines < SMALL_FILE_LINES => Some((60, 250)),
        Kind::File => Some((60, 500)),
        Kind::Module => Some((80, 500)),
        Kind::Command | Kind::Setting | Kind::Screen | Kind::Program => Some((40, 300)),
        Kind::Concept => Some((80, 600)),
        _ => None,
    }
}

/// The prose sections a gardener's note must fill; the kind's other prose sections may be
/// left out when they make no sense for the thing.
pub fn required_sections(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::File => &["Where it lives", "What it does", "How it works"],
        Kind::Module => &["What it is", "How it is organised"],
        Kind::Command => &["What it is", "What it is for here", "How to use"],
        Kind::Setting => &["What it controls", "How to change it"],
        Kind::Screen => &["What it shows", "How to use it"],
        Kind::Program => &["What it is", "How roomia uses it"],
        Kind::Concept => &["What it is", "What it is for here", "How it works"],
        _ => &[],
    }
}

/// Whether the gardener writes notes of this kind.
pub fn gardened(kind: Kind) -> bool {
    kind.ownership() == Ownership::Collective && word_bounds(kind, 0).is_some()
}

/// The group prefix of CLI command batches (`commands roomia vault`).
const CLI_COMMANDS: &str = "commands roomia ";

/// The section left out of the word count: it holds links, which roomia adds.
const RELATED: &str = "Related";

// ---------------------------------------------------------------------------------------------
// Batches
// ---------------------------------------------------------------------------------------------

/// One note a batch asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchItem {
    /// The note's path inside the vault.
    pub note: String,
    /// The note's name, which the reply's `=== note: TITLE ===` must repeat.
    pub title: String,
    pub kind: Kind,
    /// The workspace file the note is about, when it has one.
    pub source: Option<String>,
    /// Source lines this note adds to its batch.
    pub lines: usize,
    /// The source goes as an outline (a file over [`OUTLINE_MIN_LINES`] lines).
    pub outline: bool,
    /// Queue priority, or [`PRIORITY_STUB`] + 1 for a stub nobody queued.
    pub priority: u8,
    /// Why the note was queued; `None` for a plain stub.
    pub reason: Option<String>,
    /// The note is `written` and asks for a refresh, not a first text.
    pub refresh: bool,
}

/// Notes sent to one gardener in one job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// `GROUP` or `GROUP #N` when the group needs several batches.
    pub id: String,
    /// The source folder, `commands roomia vault`, `settings FILE`, `screens`, `programs` or
    /// `concepts`.
    pub group: String,
    pub items: Vec<BatchItem>,
}

impl Batch {
    /// Source lines of the batch.
    pub fn lines(&self) -> usize {
        self.items.iter().map(|item| item.lines).sum()
    }

    /// The same batch with only the notes in `notes` (for a retry).
    pub fn only(&self, notes: &[String]) -> Self {
        Self {
            id: format!("{} (retry)", self.id.trim_end_matches(" (retry)")),
            group: self.group.clone(),
            items: self
                .items
                .iter()
                .filter(|item| notes.contains(&item.note))
                .cloned()
                .collect(),
        }
    }

    /// The batch item whose title the reply wrote, matched without case and, for disambiguated
    /// names (`vault › garden.rs`, `audit.rs (vault)`), also by the bare name.
    pub fn item(&self, title: &str) -> Option<&BatchItem> {
        let wanted = fold_title(title);
        self.items
            .iter()
            .find(|item| fold_title(&item.title) == wanted)
            .or_else(|| {
                let mut short = self.items.iter().filter(|item| {
                    let last = item
                        .title
                        .rsplit(super::schema::PATH_SEPARATOR)
                        .next()
                        .unwrap_or(&item.title);
                    let bare = last.split(" (").next().unwrap_or(last);
                    fold_title(last) == wanted || fold_title(bare) == wanted
                });
                let first = short.next();
                // A short name two notes share matches neither.
                short.next().is_none().then_some(first).flatten()
            })
    }
}

pub(super) fn fold_title(title: &str) -> String {
    title
        .trim()
        .trim_matches(['`', '*', '"', '\''])
        .trim()
        .to_lowercase()
}

/// `path` is `prefix` or below it.
fn under(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_matches('/');
    prefix.is_empty() || path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// The anchor's path, without `#needle`.
fn anchor_path(anchor: &str) -> &str {
    anchor.split_once('#').map_or(anchor, |(path, _)| path)
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or(".", |(dir, _)| dir)
}

fn stem(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.strip_suffix(".md").unwrap_or(name)
}

/// Where a note goes, before batches are cut.
struct Placed {
    group: String,
    /// Groups of the same order are cut together; module notes sort last in their group.
    last: bool,
    max_notes: usize,
    item: BatchItem,
}

/// Cuts the notes waiting for prose into batches (see the module docs). `notes` are
/// `(vault path, note)`; `queue` is `vault-queue.json`; `only` is a workspace path.
pub(crate) fn plan_batches(
    inventory: &Inventory,
    notes: &[(String, Note)],
    queue: &[QueueEntry],
    only: Option<&str>,
) -> Vec<Batch> {
    let queued: BTreeMap<&str, &QueueEntry> = queue
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let only = only.map(str::trim).filter(|only| !only.is_empty());
    let mut placed = Vec::new();
    for (rel, note) in notes {
        if let Some(found) = place(
            inventory,
            rel,
            note,
            queued.get(rel.as_str()).copied(),
            only,
        ) {
            placed.push(found);
        }
    }

    let mut groups: BTreeMap<String, Vec<Placed>> = BTreeMap::new();
    for found in placed {
        groups.entry(found.group.clone()).or_default().push(found);
    }
    let mut batches = Vec::new();
    // Top-level commands with few subcommands share a batch, so `roomia cost` is not a job.
    let mut pack: Vec<(String, Vec<BatchItem>)> = Vec::new();
    let flush = |pack: &mut Vec<(String, Vec<BatchItem>)>, batches: &mut Vec<Batch>| {
        if pack.is_empty() {
            return;
        }
        let names: Vec<&str> = pack
            .iter()
            .map(|(group, _)| group.trim_start_matches(CLI_COMMANDS))
            .collect();
        let group = format!("{CLI_COMMANDS}{}", names.join(", "));
        let items = pack.drain(..).flat_map(|(_, items)| items).collect();
        batches.push(Batch {
            id: group.clone(),
            group,
            items,
        });
    };
    for (group, mut members) in groups {
        members.sort_by(|a, b| {
            a.last
                .cmp(&b.last)
                .then_with(|| a.item.source.cmp(&b.item.source))
                .then_with(|| a.item.note.cmp(&b.item.note))
        });
        let max_notes = members
            .iter()
            .map(|m| m.max_notes)
            .min()
            .unwrap_or(BATCH_NOTES);
        let mut cut: Vec<Vec<BatchItem>> = Vec::new();
        for member in members {
            let item = member.item;
            let fits = cut.last().is_some_and(|items| {
                let lines: usize = items.iter().map(|item| item.lines).sum();
                items.len() < max_notes && (lines + item.lines <= BATCH_LINES || item.lines == 0)
            });
            if fits {
                cut.last_mut().expect("a batch").push(item);
            } else {
                cut.push(vec![item]);
            }
        }
        let count = cut.len();
        if count == 1 && group.starts_with(CLI_COMMANDS) {
            let items = cut.pop().expect("one batch");
            let packed: usize = pack.iter().map(|(_, items)| items.len()).sum();
            if packed + items.len() > max_notes {
                flush(&mut pack, &mut batches);
            }
            pack.push((group, items));
            continue;
        }
        for (index, items) in cut.into_iter().enumerate() {
            let id = if count == 1 {
                group.clone()
            } else {
                format!("{group} #{}", index + 1)
            };
            batches.push(Batch {
                id,
                group: group.clone(),
                items,
            });
        }
    }
    flush(&mut pack, &mut batches);
    let urgency = |batch: &Batch| batch.items.iter().map(|item| item.priority).min();
    batches.sort_by(|a, b| urgency(a).cmp(&urgency(b)).then_with(|| a.id.cmp(&b.id)));
    batches
}

/// The batch place of one note, or `None` when the gardener has nothing to do for it.
fn place(
    inventory: &Inventory,
    rel: &str,
    note: &Note,
    queued: Option<&QueueEntry>,
    only: Option<&str>,
) -> Option<Placed> {
    let kind = note.kind()?;
    if !gardened(kind)
        || note.belongs_to_user()
        || rel.starts_with(&format!("{USER_FOLDER}/"))
        || !rel.starts_with(&format!("{}/", kind.folder()))
    {
        return None;
    }
    let status = note.status();
    let refresh = match (status, queued) {
        (Some("removed"), _) => return None,
        (Some("stub"), _) => false,
        (_, Some(_)) => true,
        _ => return None,
    };
    let title = stem(rel).to_owned();
    let first_path = || {
        note.paths()
            .first()
            .map(|anchor| anchor_path(anchor).to_owned())
    };
    let (group, source, lines, outline, last, max_notes) = match kind {
        Kind::File => {
            let path = note.field("path").map(str::to_owned).or_else(first_path)?;
            let file = inventory.files.iter().find(|file| file.path == path)?;
            let outline = file.lines > OUTLINE_MIN_LINES;
            let group = if outline {
                path.clone()
            } else {
                parent_dir(&path).to_owned()
            };
            let lines = file.lines.min(OUTLINE_LINES);
            (group, Some(path), lines, outline, false, BATCH_NOTES)
        }
        Kind::Module => {
            let path = note.field("path").map(str::to_owned).or_else(first_path)?;
            let path = path.trim_end_matches('/').to_owned();
            let group = if path.is_empty() {
                ".".to_owned()
            } else {
                path.clone()
            };
            (group, Some(path), 0, false, true, BATCH_NOTES)
        }
        Kind::Command => {
            let source = note.field("source").map(|s| anchor_path(s).to_owned());
            let group = if note.field("surface") == Some("mcp") {
                "commands mcp".to_owned()
            } else {
                let top = title.split_whitespace().nth(1).unwrap_or(&title);
                format!("{CLI_COMMANDS}{top}")
            };
            (group, source, 0, false, false, BATCH_NOTES)
        }
        Kind::Setting => {
            let file = note.field("file").unwrap_or("settings").to_owned();
            let source = first_path();
            (
                format!("settings {file}"),
                source,
                0,
                false,
                false,
                BATCH_NOTES,
            )
        }
        Kind::Screen => {
            let source = note.field("source").map(|s| anchor_path(s).to_owned());
            let lines = source
                .as_deref()
                .and_then(|path| inventory.files.iter().find(|file| file.path == path))
                .map_or(0, |file| file.lines.min(OUTLINE_LINES));
            (
                "screens".to_owned(),
                source,
                lines,
                lines >= OUTLINE_MIN_LINES,
                false,
                BATCH_NOTES,
            )
        }
        Kind::Program => {
            let source = first_path();
            ("programs".to_owned(), source, 0, false, false, BATCH_NOTES)
        }
        Kind::Concept => {
            let source = note
                .list("sources")
                .first()
                .map(|anchor| anchor_path(anchor).to_owned())
                .or_else(first_path);
            (
                "concepts".to_owned(),
                source,
                0,
                false,
                false,
                CONCEPT_BATCH_NOTES,
            )
        }
        _ => return None,
    };
    if let Some(only) = only {
        let mut anchors: Vec<String> = source.iter().cloned().collect();
        if kind == Kind::Concept {
            anchors.extend(
                note.list("sources")
                    .iter()
                    .map(|s| anchor_path(s).to_owned()),
            );
        }
        if !anchors.iter().any(|anchor| under(anchor, only)) {
            return None;
        }
    }
    Some(Placed {
        group,
        last,
        max_notes,
        item: BatchItem {
            note: rel.to_owned(),
            title,
            kind,
            source,
            lines,
            outline,
            priority: queued.map_or(PRIORITY_STUB + 1, |entry| entry.priority),
            reason: queued.map(|entry| entry.reason.clone()),
            refresh,
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Packet
// ---------------------------------------------------------------------------------------------

/// The rules every packet starts with.
const RULES: &str = "\
You write notes for this project's wiki, the room vault. This is a read-only job: do not edit, \
create or delete any file. A program reads your whole reply, so reply with the notes only, in \
the format below, with nothing before the first `===` line.

Rules:
- Write for someone new to this code: what the thing is, why it exists here, how it works and \
what is risky to change. Short plain sentences. Say only what the source below shows.
- Name files, functions, types, commands and settings exactly as in the code, in `backticks`. \
Every name in backticks is checked against the code, and a name that does not exist rejects \
the note. Do not guess names; leave a name out rather than invent one.
- Do not write [[links]]; roomia adds them. Do not write the generated sections (Defines, \
Imports, Imported by, Sessions, Files, Sub-modules, Options, Keys); code fills them.
- The summary is one line of at most 120 characters that says what the thing does, not just \
its name.
- Limits are checked and a note over a limit is thrown away whole. No section may have more \
than 200 words. The total for the note is given under each note (a file note under 300 lines: \
60-250 words; any other file note: 60-500; module: 80-500; command, setting, screen, program: \
40-300; concept: 80-600). Aim for two thirds of the maximum and count before you reply.
- Use only the section names listed under the note, spelled as listed, each at most once, and \
write every section marked (required). A file note has Where it lives, What it does and How it \
works. A module note has What it is and How it is organised; it has no How it works. Example \
for a file note: `## Where it lives`, `## What it does`, `## How it works`; for a module note: \
`## What it is`, `## How it is organised`. If a section would pass 200 words, cut detail, do \
not add a section.
- Never copy long literals into a note: no colour tables, hex or hash values, long strings, \
URLs with ids, byte arrays or constants with long names. Say what they are for in words. A \
long run of letters and digits near a word like key or token is taken for a secret and the \
note is rejected.
- No secrets, tokens, passwords or personal data.";

/// The reply format, shown in every packet.
const FORMAT: &str = "\
Reply format, one block per note, titles exactly as given:

=== note: TITLE ===
summary: one line saying what it does
## Section name
text
## Another section name
text

For a concept that is not really a concept of this project, or another name for a note that \
already exists, reply with a verdict instead of the note:

=== verdict: TITLE | not a concept ===
=== verdict: TITLE | alias-of: OTHER NOTE NAME ===";

/// The parts of the Guide a gardener needs: names, sections, links.
fn guide_excerpt() -> String {
    let body = GUIDE.split_once("\n---\n").map_or(GUIDE, |(_, body)| body);
    body.split("\n\n")
        .filter(|paragraph| {
            paragraph.starts_with("Names come from code")
                || paragraph.starts_with("Every note starts with properties")
                || paragraph.starts_with("Sizes and sections")
                || paragraph.starts_with("Every mention of a thing")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `text` in a fence longer than any backtick run inside it.
fn fenced(lang: &str, text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((longest + 1).max(3));
    let text = text.trim_end_matches(['\n', '\r']);
    format!("{fence}{lang}\n{text}\n{fence}\n")
}

fn language(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("rs") => "rust",
        Some("toml") => "toml",
        Some("md") => "markdown",
        Some("ts" | "tsx") => "typescript",
        Some("js") => "javascript",
        Some("json") => "json",
        Some("sh") => "sh",
        Some("py") => "python",
        _ => "",
    }
}

/// One item of an outline.
struct OutlineLine<'a> {
    name: &'a str,
    signature: &'a str,
    doc: Option<&'a str>,
    start: usize,
    end: usize,
}

/// The outline of a large file: its `//!` doc, each item with its line range, signature and
/// first doc line, then the bodies of the items other files import, at most
/// [`OUTLINE_LINES`] lines in all.
pub fn outline_text(file: &FileEntry, source: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(doc) = &file.doc {
        lines.extend(doc.lines().map(|line| format!("//! {line}")));
        lines.push(String::new());
    }
    lines.push(format!("Items ({} lines in the file):", file.lines));
    let items: Vec<OutlineLine<'_>> = if file.outline.is_empty() {
        file.defines
            .iter()
            .map(|item| OutlineLine {
                name: &item.name,
                signature: &item.signature,
                doc: item.doc.as_deref(),
                start: item.start_line,
                end: item.end_line,
            })
            .collect()
    } else {
        file.outline
            .iter()
            .map(|item| OutlineLine {
                name: &item.name,
                signature: &item.signature,
                doc: item.doc.as_deref(),
                start: item.start_line,
                end: item.end_line,
            })
            .collect()
    };
    for item in &items {
        let doc = item
            .doc
            .and_then(|doc| doc.lines().next())
            .map(|first| format!(" — {first}"))
            .unwrap_or_default();
        lines.push(format!(
            "L{}-{} {}{doc}",
            item.start,
            item.end,
            item.signature.trim()
        ));
    }
    let imported: BTreeSet<&str> = file
        .imported_by
        .iter()
        .filter_map(|edge| edge.path.rsplit("::").next())
        .collect();
    let source_lines: Vec<&str> = source.lines().collect();
    let mut shown = BTreeSet::new();
    for &OutlineLine {
        name, start, end, ..
    } in &items
    {
        if !imported.contains(name) || !shown.insert(name) || start == 0 || end < start {
            continue;
        }
        let body: Vec<&str> = source_lines
            .iter()
            .skip(start - 1)
            .take(end - start + 1)
            .copied()
            .collect();
        if lines.len() + body.len() + 2 > OUTLINE_LINES {
            lines.push(format!(
                "(the body of `{name}` and later ones left out: outline limit)"
            ));
            break;
        }
        lines.push(String::new());
        lines.push(format!(
            "Body of `{name}` (L{start}-{end}), used by other files:"
        ));
        lines.extend(body.into_iter().map(str::to_owned));
    }
    lines.truncate(OUTLINE_LINES);
    lines.join("\n")
}

/// Cuts a refresh `diff` into chunks of at most [`DIFF_LINES`] lines each, ending a chunk at a
/// hunk or file boundary when one falls within reach. A diff within the cap is one chunk, kept
/// byte for byte. Empty for an empty diff.
pub fn diff_chunks(diff: &str) -> Vec<String> {
    if diff.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = diff.lines().collect();
    if lines.len() <= DIFF_LINES {
        return vec![diff.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let hard_end = (start + DIFF_LINES).min(lines.len());
        let end = if hard_end == lines.len() {
            lines.len()
        } else {
            // Prefer the last hunk or file boundary in the back half, so a chunk is never cut
            // down to just the lines before the first hunk.
            let back_half = start + DIFF_LINES / 2;
            (back_half + 1..=hard_end)
                .rev()
                .find(|&index| {
                    lines[index].starts_with("@@ ") || lines[index].starts_with("diff --git ")
                })
                .unwrap_or(hard_end)
        };
        chunks.push(lines[start..end].join("\n"));
        start = end;
    }
    chunks
}

impl Vault {
    /// Every note in the vault as `(vault path, text)`, templates, Guide and Start left out.
    pub(super) fn note_texts(&self) -> Vec<(String, String)> {
        let mut files: Vec<PathBuf> = Vec::new();
        list_markdown(&self.root, &self.root, &mut files);
        let mut notes: Vec<(String, String)> = files
            .into_iter()
            .filter_map(|file| {
                let rel = file.strip_prefix(&self.root).ok()?;
                let rel = rel
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                Some((rel, fs::read_to_string(&file).ok()?))
            })
            .collect();
        notes.sort();
        notes
    }

    fn room_dir(&self) -> &Path {
        self.root.parent().unwrap_or(&self.root)
    }

    /// The batches the vault's stubs and queue make now (see the module docs).
    pub fn garden_plan(&self, inventory: &Inventory, only: Option<&str>) -> Result<Vec<Batch>> {
        let notes: Vec<(String, Note)> = self
            .note_texts()
            .into_iter()
            .map(|(rel, text)| (rel, Note::parse(&text)))
            .collect();
        let queue = read_queue(self.room_dir())?;
        Ok(plan_batches(inventory, &notes, &queue, only))
    }

    fn workspace_text(&self, path: &str) -> Option<String> {
        if path.split('/').any(|part| part == ".." || part.is_empty()) {
            return None;
        }
        fs::read_to_string(self.workspace.join(path)).ok()
    }

    fn recent_commits(&self, path: &str) -> String {
        output(project_git(&self.workspace).args(["log", "-5", "--format=%h %s", "--", path]))
            .map(|out| git_text(&out))
            .unwrap_or_default()
    }

    /// `git diff checked..HEAD -- path` without the [`DIFF_LINES`] cap; `None` when empty.
    fn refresh_diff_full(&self, checked: &str, path: &str) -> Option<String> {
        let range = format!("{checked}..HEAD");
        let diff = git_text(&output(
            project_git(&self.workspace).args(["diff", &range, "--", path]),
        )?);
        (!diff.trim().is_empty()).then_some(diff)
    }

    /// The diff of a refresh item since it was checked, cut into calls of at most
    /// [`DIFF_LINES`] lines each ([`diff_chunks`]). Empty when the note is not a refresh of a
    /// kind the packet sends a diff for (`file`, `setting`, `screen`, `program`), has no
    /// `checked` commit or has no diff; one chunk keeps the old single-call path.
    pub fn refresh_chunks(&self, item: &BatchItem) -> Result<Vec<String>> {
        if !item.refresh
            || !matches!(
                item.kind,
                Kind::File | Kind::Setting | Kind::Screen | Kind::Program
            )
        {
            return Ok(Vec::new());
        }
        let Some(source) = item.source.as_deref() else {
            return Ok(Vec::new());
        };
        let text = fs::read_to_string(self.root.join(&item.note))
            .with_context(|| format!("could not read the note {}", item.note))?;
        let note = Note::parse(&text);
        let Some(checked) = note.checked() else {
            return Ok(Vec::new());
        };
        Ok(self
            .refresh_diff_full(checked, source)
            .map(|diff| diff_chunks(&diff))
            .unwrap_or_default())
    }

    /// The packet of one call of a chunked refresh: the head, the note as `text` and the given
    /// diff chunk, numbered `index` of `total` (1-based).
    fn chunk_packet(
        &self,
        item: &BatchItem,
        inventory: &Inventory,
        text: &str,
        chunk: &str,
        index: usize,
        total: usize,
    ) -> Result<String> {
        let mut out = packet_head();
        out.push_str(&notes_line(1));
        out.push('\n');
        let packet =
            self.item_packet_with_note(1, item, inventory, text, Some((chunk, index, total)))?;
        out.push_str(&packet);
        Ok(out)
    }

    /// The prompt of one garden job (see the module docs). A refresh whose diff goes in
    /// several chunks ([`Self::refresh_chunks`]) gets one packet per chunk, in order, as
    /// [`Self::garden_refresh`] sends them; later chunks show the note as it was before the
    /// refresh, not as each reply leaves it.
    pub fn garden_packet(&self, batch: &Batch, inventory: &Inventory) -> Result<String> {
        if let [item] = batch.items.as_slice()
            && item.refresh
        {
            let chunks = self.refresh_chunks(item)?;
            if chunks.len() > 1 {
                let text = fs::read_to_string(self.root.join(&item.note))
                    .with_context(|| format!("could not read the note {}", item.note))?;
                let total = chunks.len();
                let mut out = String::new();
                for (index, chunk) in chunks.iter().enumerate() {
                    out.push_str(&self.chunk_packet(
                        item,
                        inventory,
                        &text,
                        chunk,
                        index + 1,
                        total,
                    )?);
                }
                return Ok(out);
            }
        }
        let mut out = packet_head();
        out.push_str(&notes_line(batch.items.len()));
        for (index, item) in batch.items.iter().enumerate() {
            out.push('\n');
            out.push_str(&self.item_packet(index + 1, item, inventory)?);
        }
        Ok(out)
    }

    /// What each batch of `batches` would cost, for [`garden_summary`]: the packet
    /// [`Vault::garden_packet`] builds, measured once per note — and once per diff chunk of
    /// a refresh sent in chunks, so the estimate counts every call. Reads notes, sources and
    /// `git log` like the packet does; calls no agent. Blocking.
    pub fn garden_costs(&self, batches: &[Batch], inventory: &Inventory) -> Result<Vec<BatchCost>> {
        let head = packet_head().len();
        batches
            .iter()
            .map(|batch| {
                let mut calls = Vec::with_capacity(batch.items.len());
                let items = batch
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| -> Result<usize> {
                        let chunks = self.refresh_chunks(item)?;
                        if chunks.len() > 1 {
                            // One call per chunk, each a whole packet; `chars` holds them
                            // all, so keep everything but the one head and notes line the
                            // estimate adds for the batch, and count every call.
                            let text = fs::read_to_string(self.root.join(&item.note))
                                .with_context(|| {
                                    format!("could not read the note {}", item.note)
                                })?;
                            let total = chunks.len();
                            let mut chars = 0;
                            for (index, chunk) in chunks.iter().enumerate() {
                                chars += self
                                    .chunk_packet(item, inventory, &text, chunk, index + 1, total)?
                                    .len();
                            }
                            calls.push(total);
                            return Ok(chars - head - notes_line(1).len());
                        }
                        calls.push(1);
                        Ok(1 + self.item_packet(index + 1, item, inventory)?.len())
                    })
                    .collect::<Result<Vec<usize>>>()?;
                Ok(BatchCost { head, items, calls })
            })
            .collect()
    }

    fn item_packet(
        &self,
        number: usize,
        item: &BatchItem,
        inventory: &Inventory,
    ) -> Result<String> {
        let text = fs::read_to_string(self.root.join(&item.note))
            .with_context(|| format!("could not read the note {}", item.note))?;
        self.item_packet_with_note(number, item, inventory, &text, None)
    }

    /// [`Self::item_packet`] against `text` instead of the note on disk, with a refresh diff
    /// chunk from [`Self::chunk_packet`] instead of the whole diff.
    fn item_packet_with_note(
        &self,
        number: usize,
        item: &BatchItem,
        inventory: &Inventory,
        text: &str,
        chunk: Option<(&str, usize, usize)>,
    ) -> Result<String> {
        let note = Note::parse(text);
        let mut out = format!(
            "### {number}. {}\nA {} note; the reply's title is `{}`.\n",
            item.title,
            item.kind.name(),
            item.title
        );
        let required = required_sections(item.kind);
        let sections: Vec<String> = item
            .kind
            .sections()
            .iter()
            .filter(|section| !section.generated)
            .map(|section| {
                if required.contains(&section.name) {
                    format!("{} (required)", section.name)
                } else {
                    section.name.to_owned()
                }
            })
            .collect();
        let _ = writeln!(out, "Sections: {}.", sections.join(", "));
        if let Some((min, max)) = word_bounds(item.kind, item.lines) {
            let _ = writeln!(
                out,
                "Length: {min}-{max} words in all (Related not counted), at most {SECTION_WORDS} per section. Use exactly these section names and no others."
            );
        }
        if let Some(reason) = &item.reason {
            let _ = writeln!(out, "Why now: {reason}.");
        }
        if item.refresh {
            out.push_str("This note is already written: keep what is still true, fix what the changes below made wrong, and fold in the From sessions lines.\n");
        }
        if let Some(current) = packet_note(item.kind, &note.body, item.refresh) {
            out.push_str("Current note:\n");
            out.push_str(&fenced("markdown", &current));
        }

        let Some(source) = item.source.as_deref() else {
            if item.kind == Kind::Concept {
                out.push_str(&self.concept_context(&item.title, &note, inventory));
            }
            return Ok(out);
        };
        let commits = self.recent_commits(source);
        if !commits.trim().is_empty() {
            let _ = writeln!(out, "Recent commits of `{source}` (newest first):");
            out.push_str(&fenced("text", &commits));
        }
        match item.kind {
            Kind::Module => out.push_str(&module_context(source, inventory)),
            Kind::Command => out.push_str(&self.command_context(&item.title, source, inventory)),
            Kind::Setting => out.push_str(&setting_context(&item.title, inventory)),
            Kind::Concept => out.push_str(&self.concept_context(&item.title, &note, inventory)),
            _ => {}
        }
        if matches!(item.kind, Kind::Module | Kind::Command | Kind::Concept) {
            return Ok(out);
        }
        // The diff to show: the given chunk, or for a refresh without one the first of its
        // chunks (a diff over [`DIFF_LINES`] goes one chunk per call, so this packet is call 1).
        let diff = match chunk {
            Some((chunk, index, total)) => Some((chunk.to_owned(), Some((index, total)))),
            None => item
                .refresh
                .then(|| note.checked())
                .flatten()
                .and_then(|checked| self.refresh_diff_full(checked, source))
                .map(|diff| diff_chunks(&diff))
                .and_then(|chunks| match chunks.len() {
                    0 => None,
                    1 => chunks.into_iter().next().map(|one| (one, None)),
                    _ => {
                        let total = chunks.len();
                        chunks
                            .into_iter()
                            .next()
                            .map(|first| (first, Some((1, total))))
                    }
                }),
        };
        if let Some((diff, part)) = diff {
            match part {
                Some((index, total)) => {
                    let _ = writeln!(
                        out,
                        "Changes to `{source}` since the note was checked (part {index} of {total}):"
                    );
                }
                None => {
                    let _ = writeln!(out, "Changes to `{source}` since the note was checked:");
                }
            }
            out.push_str(&fenced("diff", &diff));
            return Ok(out);
        }
        let Some(text) = self.workspace_text(source) else {
            return Ok(out);
        };
        let file = inventory.files.iter().find(|file| file.path == source);
        match file {
            Some(file) if item.outline => {
                let _ = writeln!(
                    out,
                    "Outline of `{source}` ({} lines; too long to send whole):",
                    file.lines
                );
                out.push_str(&fenced("text", &outline_text(file, &text)));
            }
            _ => {
                let lines = text.lines().count();
                let _ = writeln!(out, "Source `{source}` ({lines} lines):");
                let shown: String = if lines > OUTLINE_LINES {
                    text.lines()
                        .take(OUTLINE_LINES)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    text
                };
                out.push_str(&fenced(language(source), &shown));
            }
        }
        Ok(out)
    }

    /// A command's help, options and up to [`HANDLERS`] functions named after its last word.
    fn command_context(&self, title: &str, source: &str, inventory: &Inventory) -> String {
        let mut out = String::new();
        let command = inventory.commands.iter().find(|command| {
            command.name == title || command.name.starts_with(&format!("{title} "))
        });
        if let Some(command) = command {
            let _ = writeln!(
                out,
                "Help: {}",
                command.about.as_deref().unwrap_or("(none)")
            );
            for option in &command.options {
                let _ = writeln!(
                    out,
                    "- `{}`: {}",
                    option.name,
                    option.help.as_deref().unwrap_or("")
                );
            }
        }
        let last = title
            .split_whitespace()
            .last()
            .unwrap_or(title)
            .replace('-', "_");
        let crate_dir = parent_dir(source);
        let mut found = 0;
        for file in inventory
            .files
            .iter()
            .filter(|file| under(&file.path, crate_dir))
        {
            let items = file
                .defines
                .iter()
                .map(|item| (&item.name, item.start_line, item.end_line))
                .chain(
                    file.outline
                        .iter()
                        .map(|item| (&item.name, item.start_line, item.end_line)),
                );
            for (name, start, end) in items {
                if *name != last || start == 0 || end < start || found >= HANDLERS {
                    continue;
                }
                let Some(text) = self.workspace_text(&file.path) else {
                    continue;
                };
                let body: Vec<&str> = text
                    .lines()
                    .skip(start - 1)
                    .take((end - start + 1).min(HANDLER_LINES))
                    .collect();
                let _ = writeln!(out, "Handler `{name}` in `{}` (L{start}-{end}):", file.path);
                out.push_str(&fenced(language(&file.path), &body.join("\n")));
                found += 1;
            }
        }
        out
    }

    /// The `NOTES.md` lines that name a concept or one of its aliases.
    fn concept_context(&self, title: &str, note: &Note, inventory: &Inventory) -> String {
        let mut terms: Vec<String> = vec![title.to_lowercase()];
        terms.extend(note.aliases().iter().map(|alias| alias.to_lowercase()));
        terms.retain(|term| term.len() >= 3);
        let mut out = String::new();
        let mut taken = 0;
        for file in inventory
            .files
            .iter()
            .filter(|file| file.path.rsplit('/').next() == Some("NOTES.md"))
        {
            let Some(text) = self.workspace_text(&file.path) else {
                continue;
            };
            let hits: Vec<&str> = text
                .lines()
                .filter(|line| {
                    let line = line.to_lowercase();
                    terms.iter().any(|term| line.contains(term.as_str()))
                })
                .take(CONCEPT_NOTES_LINES - taken)
                .collect();
            if hits.is_empty() {
                continue;
            }
            taken += hits.len();
            let _ = writeln!(out, "Lines of `{}` that name it:", file.path);
            out.push_str(&fenced("markdown", &hits.join("\n")));
            if taken >= CONCEPT_NOTES_LINES {
                break;
            }
        }
        out
    }
}

/// The current note as a gardener needs it: generated lists left out but *Imported by* and
/// other regions such as *From sessions*; `None` for a stub with nothing but its summary.
fn packet_note(kind: Kind, body: &str, refresh: bool) -> Option<String> {
    let mut out = String::new();
    let mut said = false;
    if let Some(first) = body.lines().map(str::trim).find(|line| !line.is_empty())
        && !first.starts_with("## ")
    {
        let _ = writeln!(out, "{first}");
    }
    for (heading, text) in body_segments(body) {
        let generated = kind
            .sections()
            .iter()
            .any(|s| s.generated && s.name.eq_ignore_ascii_case(&heading));
        if generated && !heading.eq_ignore_ascii_case("Imported by") {
            continue;
        }
        let shown: String = text
            .trim_matches('\n')
            .lines()
            .filter(|line| !line.trim_start().starts_with("<!-- roomia:"))
            .collect::<Vec<_>>()
            .join("\n");
        if shown.trim().is_empty() {
            continue;
        }
        said |= !generated;
        let _ = write!(out, "\n## {heading}\n{}\n", shown.trim_end());
    }
    (said || refresh).then_some(out)
}

/// A module's files with their size and doc line, and its sub-modules.
fn module_context(path: &str, inventory: &Inventory) -> String {
    let mut out = String::new();
    let Some(module) = inventory.modules.iter().find(|module| module.path == path) else {
        return out;
    };
    let _ = writeln!(out, "Files of `{path}`:");
    for file in &module.files {
        let entry = inventory.files.iter().find(|entry| &entry.path == file);
        let lines = entry.map_or(0, |entry| entry.lines);
        let doc = entry
            .and_then(|entry| entry.doc.as_deref())
            .and_then(|doc| doc.lines().next())
            .unwrap_or("");
        let _ = writeln!(out, "- `{file}` ({lines} lines) {doc}");
    }
    if !module.submodules.is_empty() {
        let _ = writeln!(out, "Sub-modules: {}", module.submodules.join(", "));
    }
    out
}

/// The keys of a setting table with their defaults and comments.
fn setting_context(title: &str, inventory: &Inventory) -> String {
    let mut out = String::new();
    for table in inventory.settings.iter().filter(|table| {
        title == format!("{} ({})", table.table, table.file)
            || title.starts_with(&format!("{} ", table.table))
    }) {
        let _ = writeln!(
            out,
            "Keys of `[{}]` in `{}` (read by `{}`):",
            table.table, table.file, table.source
        );
        for key in &table.keys {
            let _ = writeln!(
                out,
                "- `{}` = {}{}",
                key.name,
                key.default_value,
                key.description
                    .as_deref()
                    .map(|text| format!(": {text}"))
                    .unwrap_or_default()
            );
        }
    }
    out
}

/// Tokens a packet is expected to cost: about four characters per input token, and
/// [`OUTPUT_TOKENS_PER_NOTE`] written per note.
pub fn estimate_tokens(packet: &str, notes: usize) -> u64 {
    estimate_from_len(packet.len(), notes)
}

fn estimate_from_len(packet_len: usize, notes: usize) -> u64 {
    (packet_len as u64).div_ceil(4) + OUTPUT_TOKENS_PER_NOTE * notes as u64
}

/// The packet's start, before the notes: rules, Guide excerpt and reply format.
fn packet_head() -> String {
    format!(
        "{RULES}\n\nHow the vault is written:\n{}\n\n{FORMAT}\n",
        guide_excerpt()
    )
}

/// The line between the head and the notes of a packet of `notes` notes.
fn notes_line(notes: usize) -> String {
    format!("\nNotes to write ({notes}):\n")
}

// ---------------------------------------------------------------------------------------------
// Plan summary (the Memory tab's "Refresh notes with AI" card)
// ---------------------------------------------------------------------------------------------

/// The packet size of one batch, measured by [`Vault::garden_costs`], so the estimate for the
/// first `k` notes of it needs no new packet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchCost {
    /// Characters of the packet's head ([`Vault::garden_packet`] before its notes line).
    pub head: usize,
    /// Characters each note adds, in batch order (its blank line included; for a refresh sent
    /// in chunks, every chunk's packet less the one head and notes line counted once).
    pub items: Vec<usize>,
    /// Note-writing calls each note makes: 1, or one per diff chunk of a chunked refresh.
    pub calls: Vec<usize>,
}

impl BatchCost {
    /// What [`estimate_tokens`] gives for the packet of the batch's first `notes` notes, the
    /// packet [`Batch::only`] of those notes builds. 0 for no notes: no call is made.
    pub fn estimate(&self, notes: usize) -> u64 {
        let notes = notes.min(self.items.len());
        if notes == 0 {
            return 0;
        }
        let len = self.head + notes_line(notes).len() + self.items[..notes].iter().sum::<usize>();
        let calls: usize = (0..notes)
            .map(|index| self.calls.get(index).copied().unwrap_or(1))
            .sum();
        estimate_from_len(len, calls)
    }

    /// [`Self::estimate`] for the batch's notes at `picked` (indexes into `items`), the packet
    /// [`Batch::only`] of those notes builds. 0 for none.
    pub fn estimate_of(&self, picked: &[usize]) -> u64 {
        let picked: Vec<usize> = picked
            .iter()
            .copied()
            .filter(|&index| index < self.items.len())
            .collect();
        if picked.is_empty() {
            return 0;
        }
        let len = self.head
            + notes_line(picked.len()).len()
            + picked.iter().map(|&index| self.items[index]).sum::<usize>();
        let calls: usize = picked
            .iter()
            .map(|&index| self.calls.get(index).copied().unwrap_or(1))
            .sum();
        estimate_from_len(len, calls)
    }
}

// ---------------------------------------------------------------------------------------------
// Order (refresh and review take notes in it)
// ---------------------------------------------------------------------------------------------

/// Where a note stands in the order refresh ([`take_notes`]) and review
/// ([`Vault::review_plan`]) take notes in; see [`order_notes`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoteAge {
    /// The note's path inside the vault.
    pub note: String,
    /// Group 1: its anchored source changed after the note was last written or reviewed, or
    /// the note is under `[vault] critical_paths`.
    pub first: bool,
    /// Unix seconds of the last write or the last review, whichever is later; 0 when neither
    /// is known (the oldest).
    pub touched: i64,
}

/// The age of `note`: `written` is the last commit of the note in the vault, `reviewed` its
/// last review, `changed` the last commit of its `source` in the project (all Unix seconds).
/// `critical` are `[vault] critical_paths`: a vault path prefix, or a folder of the source.
pub fn note_age(
    note: &str,
    source: Option<&str>,
    written: Option<i64>,
    reviewed: Option<i64>,
    changed: Option<i64>,
    critical: &[String],
) -> NoteAge {
    let touched = written.max(reviewed).unwrap_or(0);
    let critical = critical.iter().any(|path| {
        let path = path.trim_end_matches('/');
        !path.is_empty() && (under(note, path) || source.is_some_and(|source| under(source, path)))
    });
    NoteAge {
        note: note.to_owned(),
        first: critical || changed.is_some_and(|changed| changed > touched),
        touched,
    }
}

/// The order both refresh and review take notes in, as indexes into `ages`: group 1 (source
/// changed since the last write or review, or critical) before group 2 (all others), the oldest
/// first inside each group; notes of the same group and age keep their order in `ages`. A count
/// N takes the first N of this list.
pub fn order_notes(ages: &[NoteAge]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..ages.len()).collect();
    // `sort_by_key` is stable: ties keep their order.
    order.sort_by_key(|&index| (!ages[index].first, ages[index].touched));
    order
}

/// The notes of `batches` in [`order_notes`] order as `(batch, item)` indexes. A note `ages`
/// does not name counts as group 2, newest, so it comes last in plan order.
pub fn plan_order(batches: &[Batch], ages: &[NoteAge]) -> Vec<(usize, usize)> {
    let known: BTreeMap<&str, &NoteAge> = ages.iter().map(|age| (age.note.as_str(), age)).collect();
    let mut places = Vec::new();
    let mut aligned = Vec::new();
    for (batch_index, batch) in batches.iter().enumerate() {
        for (item_index, item) in batch.items.iter().enumerate() {
            places.push((batch_index, item_index));
            aligned.push(known.get(item.note.as_str()).map_or_else(
                || NoteAge {
                    note: item.note.clone(),
                    first: false,
                    touched: i64::MAX,
                },
                |age| (*age).clone(),
            ));
        }
    }
    order_notes(&aligned)
        .into_iter()
        .map(|index| places[index])
        .collect()
}

/// The last commit time of each path in a `git log --format=%x01%ct --name-only` output (newest
/// commit first, so a path's first sighting is its last change).
fn parse_last_commits(log: &str) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    let mut at = None;
    for line in log.lines() {
        if let Some(time) = line.strip_prefix('\u{1}') {
            at = time.trim().parse::<i64>().ok();
        } else if let Some(at) = at
            && !line.trim().is_empty()
        {
            out.entry(line.to_owned()).or_insert(at);
        }
    }
    out
}

/// Source paths passed to `git log` as pathspecs; more and the whole history is read.
const LOG_PATHSPECS: usize = 500;

impl Vault {
    /// The [`NoteAge`] of each `(vault path, source)` in `notes`, in the same order: one `git
    /// log` in the vault, one in the project and `vault-reviews.jsonl`. Calls no agent.
    pub fn note_ages(&self, notes: &[(String, Option<String>)]) -> Vec<NoteAge> {
        let times = self.note_times(notes);
        notes
            .iter()
            .map(|(note, source)| times.age(note, source.as_deref()))
            .collect()
    }

    /// The commit and review times [`Vault::note_ages`] reads.
    fn note_times(&self, notes: &[(String, Option<String>)]) -> NoteTimes {
        let written =
            output(
                self.vault_git()
                    .args(["log", "--relative", "--format=%x01%ct", "--name-only"]),
            )
            .map(|out| parse_last_commits(&String::from_utf8_lossy(&out)))
            .unwrap_or_default();
        let sources: BTreeSet<&str> = notes
            .iter()
            .filter_map(|(_, source)| source.as_deref())
            .collect();
        let mut project = project_git(&self.workspace);
        project.args(["log", "--relative", "--format=%x01%ct", "--name-only"]);
        if sources.len() <= LOG_PATHSPECS {
            project.arg("--").args(&sources);
        }
        let changed = if sources.is_empty() {
            BTreeMap::new()
        } else {
            output(&mut project)
                .map(|out| parse_last_commits(&String::from_utf8_lossy(&out)))
                .unwrap_or_default()
        };
        NoteTimes {
            written,
            changed,
            reviewed: last_reviews(self.room_dir()),
            critical: self.critical_paths(),
        }
    }

    /// The ages of every note of `batches`, for [`take_notes`] and [`GardenPlan::order`].
    pub fn plan_ages(&self, batches: &[Batch]) -> Vec<NoteAge> {
        let notes: Vec<(String, Option<String>)> = batches
            .iter()
            .flat_map(|batch| &batch.items)
            .map(|item| (item.note.clone(), item.source.clone()))
            .collect();
        self.note_ages(&notes)
    }
}

/// Last commit of each vault note and project file, last review of each note, and `[vault]
/// critical_paths`.
struct NoteTimes {
    written: BTreeMap<String, i64>,
    changed: BTreeMap<String, i64>,
    reviewed: BTreeMap<String, i64>,
    critical: Vec<String>,
}

impl NoteTimes {
    fn changed(&self, source: Option<&str>) -> Option<i64> {
        self.changed.get(source?).copied()
    }

    fn age(&self, note: &str, source: Option<&str>) -> NoteAge {
        note_age(
            note,
            source,
            self.written.get(note).copied(),
            self.reviewed.get(note).copied(),
            self.changed(source),
            &self.critical,
        )
    }
}

/// The time of each reviewed note's last review in `room` (Unix seconds; 0 for a line without
/// time).
fn last_reviews(room: &Path) -> BTreeMap<String, i64> {
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    for review in super::metrics::reviews(room) {
        let at = review.at.map_or(0, |at| at.timestamp());
        let slot = out.entry(review.note).or_insert(at);
        *slot = (*slot).max(at);
    }
    out
}

/// Everything the refresh card needs, computed once off the UI thread; [`garden_summary`] then
/// answers for any count without reading a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenPlan {
    /// One per batch of [`Vault::garden_plan`], in plan order.
    pub costs: Vec<BatchCost>,
    /// Tokens the garden spent today (`spent_on`).
    pub spent: u64,
    /// `[vault] garden_daily_tokens`.
    pub limit: u64,
    /// Enabled agents listing `routes = ["vault"]`.
    pub agents: Vec<String>,
    /// The notes as `(batch, item)` in the order a count takes them ([`plan_order`]); empty is
    /// plan order.
    pub order: Vec<(usize, usize)>,
}

/// The plan for the first `count` notes, as [`garden_summary`] reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenSummary {
    /// Notes that would be written: `count`, capped at the plan's notes.
    pub notes: usize,
    /// Calls (batches, the last one perhaps partial).
    pub batches: usize,
    /// Estimated tokens of those calls (first attempts; retries are not counted).
    pub tokens: u64,
    /// Today's budget left after these tokens; 0 when over.
    pub budget_left: u64,
    /// The estimate is above today's budget left.
    pub over_budget: bool,
    pub agents: Vec<String>,
}

impl GardenPlan {
    /// Notes the plan holds (every stub and queued note).
    pub fn notes(&self) -> usize {
        self.costs.iter().map(|cost| cost.items.len()).sum()
    }

    /// Today's budget not spent yet.
    pub fn left_today(&self) -> u64 {
        self.limit.saturating_sub(self.spent)
    }

    /// The notes as `(batch, item)` in the order a count takes them: [`Self::order`] when it
    /// names every note, plan order otherwise.
    pub fn ordered(&self) -> Vec<(usize, usize)> {
        if self.order.len() == self.notes() {
            return self.order.clone();
        }
        self.costs
            .iter()
            .enumerate()
            .flat_map(|(batch, cost)| (0..cost.items.len()).map(move |item| (batch, item)))
            .collect()
    }

    /// The largest count whose estimate fits today's budget left, never above [`Self::notes`].
    pub fn fitting_count(&self) -> usize {
        let left = self.left_today();
        let order = self.ordered();
        // Each note adds to the estimate, so the counts that fit are a prefix: search it.
        let (mut low, mut high) = (0, order.len());
        while low < high {
            let middle = (low + high).div_ceil(2);
            if order_tokens(&self.costs, &order[..middle]) <= left {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        low
    }
}

/// Tokens of the calls the notes at `picked` make: one call per batch they fall in.
fn order_tokens(costs: &[BatchCost], picked: &[(usize, usize)]) -> u64 {
    picked_by_batch(picked)
        .iter()
        .filter_map(|(batch, items)| Some(costs.get(*batch)?.estimate_of(items)))
        .sum()
}

/// `picked` grouped by batch, item indexes ascending.
fn picked_by_batch(picked: &[(usize, usize)]) -> BTreeMap<usize, Vec<usize>> {
    let mut out: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &(batch, item) in picked {
        out.entry(batch).or_default().push(item);
    }
    for items in out.values_mut() {
        items.sort_unstable();
    }
    out
}

/// The summary of refreshing the first `count` notes of `plan` in [`GardenPlan::ordered`]
/// order, one call per batch they fall in. Pure: reads and prints nothing.
pub fn garden_summary(plan: &GardenPlan, count: usize) -> GardenSummary {
    let order = plan.ordered();
    let picked = &order[..count.min(order.len())];
    let tokens = order_tokens(&plan.costs, picked);
    let left = plan.left_today();
    GardenSummary {
        notes: picked.len(),
        batches: picked_by_batch(picked).len(),
        tokens,
        budget_left: left.saturating_sub(tokens),
        over_budget: tokens > left,
        agents: plan.agents.clone(),
    }
}

/// The enabled agents listing `routes = ["vault"]` in the room's routing.toml, the ones a
/// garden call may route to.
pub fn gardeners(settings: &crate::route::Settings) -> Vec<String> {
    settings
        .agents()
        .filter(|agent| {
            settings.routes(agent).iter().any(|kind| kind == ROUTE_KIND)
                && settings
                    .ranking(agent)
                    .is_some_and(|(_, enabled, _)| enabled)
        })
        .map(str::to_owned)
        .collect()
}

/// Batches that start by themselves: for each source folder with [`AUTO_BATCH_NOTES`] or more
/// queued file or module notes, the folder's first batch holding a queued note. At most
/// `parallel` (`garden.max_parallel`) and `free_chairs` batches start, and their `estimate`s fit
/// in `tokens_left` of the day's budget ([`DEFAULT_DAILY_TOKENS`] unless set). Stubs nobody
/// queued do not count.
pub fn auto_batches(
    batches: &[Batch],
    parallel: usize,
    free_chairs: usize,
    tokens_left: u64,
    estimate: &dyn Fn(&Batch) -> u64,
) -> Vec<Batch> {
    // Queued file and module notes per source folder, over all batches of that folder.
    let mut queued: BTreeMap<&str, usize> = BTreeMap::new();
    for batch in batches {
        for item in &batch.items {
            if matches!(item.kind, Kind::File | Kind::Module) && item.priority <= PRIORITY_STUB {
                *queued.entry(batch.group.as_str()).or_default() += 1;
            }
        }
    }
    let mut seats = parallel.min(free_chairs);
    let mut left = tokens_left;
    let mut started = Vec::new();
    for (group, count) in queued {
        if count < AUTO_BATCH_NOTES || seats == 0 {
            continue;
        }
        let Some(batch) = batches.iter().find(|batch| {
            batch.group == group
                && batch
                    .items
                    .iter()
                    .any(|item| item.priority <= PRIORITY_STUB)
        }) else {
            continue;
        };
        let cost = estimate(batch);
        if cost > left {
            continue;
        }
        left -= cost;
        seats -= 1;
        started.push(batch.clone());
    }
    started
}

/// The first `count` notes of `batches` in [`order_notes`] order (by `ages`; with no ages, plan
/// order), so exactly `count` notes are sent (fewer when the plan holds fewer). Each batch keeps
/// the taken notes in its own order and its id ([`Batch::only`] when part of it is taken); the
/// batches come in the order of their first taken note.
pub fn take_notes(batches: &[Batch], ages: &[NoteAge], count: usize) -> Vec<Batch> {
    let order = plan_order(batches, ages);
    let picked = &order[..count.min(order.len())];
    let mut firsts: Vec<usize> = Vec::new();
    for &(batch, _) in picked {
        if !firsts.contains(&batch) {
            firsts.push(batch);
        }
    }
    let by_batch = picked_by_batch(picked);
    firsts
        .into_iter()
        .map(|index| {
            let batch = &batches[index];
            let items = &by_batch[&index];
            if items.len() == batch.items.len() {
                return batch.clone();
            }
            let notes: Vec<String> = items
                .iter()
                .map(|&item| batch.items[item].note.clone())
                .collect();
            let mut part = batch.only(&notes);
            part.id = batch.id.clone();
            part
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Reply parser
// ---------------------------------------------------------------------------------------------

/// One `=== note: TITLE ===` block of a reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplyNote {
    pub title: String,
    /// The `summary:` line.
    pub summary: Option<String>,
    /// Text after the summary and before the first section (a summary over one line).
    pub lead: String,
    /// `(heading, text)` in reply order.
    pub sections: Vec<(String, String)>,
}

/// What a concept batch may answer instead of a note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    NotAConcept,
    /// The term is another name of this note.
    AliasOf(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyVerdict {
    pub title: String,
    pub verdict: Verdict,
}

/// A parsed gardener reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reply {
    pub notes: Vec<ReplyNote>,
    pub verdicts: Vec<ReplyVerdict>,
    /// `===` lines the parser could not read.
    pub unreadable: Vec<String>,
}

fn is_fence(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("```") || line.starts_with("~~~")
}

/// The inside of a `=== ... ===` line.
fn block_header(line: &str) -> Option<&str> {
    let line = line.trim();
    let inner = line.strip_prefix("===")?.strip_suffix("===")?;
    let inner = inner.trim_matches('=').trim();
    (!inner.is_empty()).then_some(inner)
}

/// `rest` after `prefix`, without case.
fn strip_prefix_nocase<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn clean_name(text: &str) -> String {
    text.trim()
        .trim_matches(['`', '*', '"', '\'', '[', ']'])
        .trim()
        .to_owned()
}

fn parse_verdict(inner: &str) -> Option<ReplyVerdict> {
    let (title, verdict) = inner.split_once('|')?;
    let verdict = verdict.trim();
    let verdict = if let Some(target) = strip_prefix_nocase(verdict, "alias-of:")
        .or_else(|| strip_prefix_nocase(verdict, "alias of:"))
    {
        let target = clean_name(target);
        (!target.is_empty()).then_some(Verdict::AliasOf(target))?
    } else if verdict
        .trim_end_matches('.')
        .eq_ignore_ascii_case("not a concept")
    {
        Verdict::NotAConcept
    } else {
        return None;
    };
    let title = clean_name(title);
    (!title.is_empty()).then_some(ReplyVerdict { title, verdict })
}

/// A `## ` heading line, outside code; `###` and deeper are text.
fn section_heading(line: &str) -> Option<String> {
    let rest = line.strip_prefix("## ")?;
    let name = rest
        .trim()
        .trim_end_matches('#')
        .trim()
        .trim_matches(['*', '_'])
        .trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// A `summary:` line, tolerating bold and a bullet.
fn summary_line(line: &str) -> Option<String> {
    let line = line.trim().trim_start_matches(['-', '*', ' ']).trim_start();
    let rest = strip_prefix_nocase(line, "summary:")
        .or_else(|| strip_prefix_nocase(line, "summary**:"))
        .or_else(|| strip_prefix_nocase(line, "summary:**"))?;
    Some(rest.trim().trim_matches('*').trim().to_owned())
}

/// Text with a dangling closing fence (a reply wrapped in one fence) dropped, trimmed.
fn finish_text(text: &str) -> String {
    let fences = text.lines().filter(|line| is_fence(line)).count();
    let mut text = text.trim_end().to_owned();
    if fences % 2 == 1
        && let Some(last) = text.lines().last()
        && is_fence(last)
    {
        let cut = text.len() - last.len();
        text.truncate(cut);
    }
    text.trim().to_owned()
}

/// Reads a gardener reply (see the module docs). Text outside blocks is ignored; a block runs
/// to the next `===` line or the end.
pub fn parse_reply(reply: &str) -> Reply {
    let mut parsed = Reply::default();
    let mut current: Option<ReplyNote> = None;
    let mut section: Option<(String, String)> = None;
    let mut fenced = false;
    let close = |current: &mut Option<ReplyNote>,
                 section: &mut Option<(String, String)>,
                 notes: &mut Vec<ReplyNote>| {
        if let Some(mut note) = current.take() {
            if let Some((name, text)) = section.take() {
                note.sections.push((name, finish_text(&text)));
            }
            note.lead = finish_text(&note.lead);
            notes.push(note);
        }
        *section = None;
    };
    for line in reply.lines() {
        if !fenced && let Some(inner) = block_header(line) {
            close(&mut current, &mut section, &mut parsed.notes);
            if let Some(title) = strip_prefix_nocase(inner, "note:") {
                current = Some(ReplyNote {
                    title: clean_name(title),
                    ..ReplyNote::default()
                });
            } else if let Some(rest) = strip_prefix_nocase(inner, "verdict:") {
                match parse_verdict(rest) {
                    Some(verdict) => parsed.verdicts.push(verdict),
                    None => parsed.unreadable.push(line.trim().to_owned()),
                }
            } else if !inner.eq_ignore_ascii_case("end") {
                parsed.unreadable.push(line.trim().to_owned());
            }
            continue;
        }
        let Some(note) = current.as_mut() else {
            continue;
        };
        if is_fence(line) {
            fenced = !fenced;
        }
        if !fenced
            && !is_fence(line)
            && let Some(name) = section_heading(line)
        {
            if let Some((name, text)) = section.take() {
                note.sections.push((name, finish_text(&text)));
            }
            section = Some((name, String::new()));
            continue;
        }
        match section.as_mut() {
            Some((_, text)) => {
                text.push_str(line);
                text.push('\n');
            }
            None if note.summary.is_none() && note.lead.trim().is_empty() => {
                if let Some(summary) = summary_line(line) {
                    note.summary = Some(summary);
                } else if !line.trim().is_empty() {
                    note.lead.push_str(line);
                    note.lead.push('\n');
                }
            }
            None => {
                note.lead.push_str(line);
                note.lead.push('\n');
            }
        }
    }
    close(&mut current, &mut section, &mut parsed.notes);
    parsed
}

// ---------------------------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------------------------

/// Words of prose outside fenced code.
fn count_words(text: &str) -> usize {
    let mut fenced = false;
    let mut words = 0;
    for line in text.lines() {
        if is_fence(line) {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            words += line
                .split_whitespace()
                .filter(|word| word.chars().any(char::is_alphanumeric))
                .count();
        }
    }
    words
}

fn normalized(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The reasons a reply note cannot be filed for `item`; empty when it passes. `probe` answers
/// whether a name the inventory does not know is still in the workspace (`git grep -F -q`).
pub fn validate(
    item: &BatchItem,
    note: &ReplyNote,
    inventory: &Inventory,
    probe: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut reasons = Vec::new();
    match note.summary.as_deref().map(str::trim) {
        None | Some("") => reasons.push("no summary line".to_owned()),
        Some(summary) => {
            let chars = summary.chars().count();
            if chars > SUMMARY_CHARS {
                reasons.push(format!(
                    "the summary is {chars} characters (at most {SUMMARY_CHARS})"
                ));
            }
            let name = normalized(&item.title);
            let short = normalized(item.title.rsplit('.').next_back().unwrap_or(&item.title));
            let said = normalized(summary);
            if said == name || said == short || summary.ends_with("not described yet") {
                reasons.push("the summary only repeats the name".to_owned());
            } else if count_words(summary) < 3 {
                reasons.push("the summary is too short to say what it does".to_owned());
            }
        }
    }
    if !note.lead.trim().is_empty() {
        reasons.push("the summary is more than one line".to_owned());
    }

    let schema = item.kind.sections();
    let mut seen = BTreeSet::new();
    let mut words = 0;
    for (name, text) in &note.sections {
        let Some(section) = schema.iter().find(|s| s.name.eq_ignore_ascii_case(name)) else {
            reasons.push(format!("unknown section {name}"));
            continue;
        };
        if section.generated {
            reasons.push(format!("writes the generated section {}", section.name));
            continue;
        }
        if !seen.insert(section.name) {
            reasons.push(format!("section {} twice", section.name));
            continue;
        }
        if section.name == RELATED {
            continue;
        }
        let count = count_words(text);
        if count > SECTION_WORDS {
            reasons.push(format!(
                "section {} has {count} words (at most {SECTION_WORDS})",
                section.name
            ));
        }
        words += count;
    }
    for required in required_sections(item.kind) {
        match note
            .sections
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(required))
        {
            None => reasons.push(format!("missing section {required}")),
            Some((_, text)) if text.trim().is_empty() => {
                reasons.push(format!("empty section {required}"))
            }
            Some(_) => {}
        }
    }
    if let Some((min, max)) = word_bounds(item.kind, item.lines)
        && !(min..=max).contains(&words)
    {
        reasons.push(format!("{words} words (expected {min}-{max})"));
    }

    let prose = prose_text(note);
    for issue in fact_check_with(&prose, inventory, probe) {
        reasons.push(match issue.kind {
            FactKind::MissingIdentifier => format!("mentions missing `{}`", issue.token),
            FactKind::MissingSection => format!("mentions missing section `{}`", issue.token),
        });
    }
    let secrets: BTreeSet<&str> = scan_secrets(&prose)
        .iter()
        .map(|finding| finding.kind.name())
        .collect();
    for kind in secrets {
        reasons.push(format!("contains a likely secret ({kind})"));
    }
    reasons
}

/// The summary and sections of a reply note as one markdown text.
fn prose_text(note: &ReplyNote) -> String {
    let mut text = format!("{}\n", note.summary.as_deref().unwrap_or(""));
    if !note.lead.is_empty() {
        let _ = writeln!(text, "{}", note.lead);
    }
    for (name, body) in &note.sections {
        let _ = write!(text, "\n## {name}\n\n{body}\n");
    }
    text
}

// ---------------------------------------------------------------------------------------------
// Ingest
// ---------------------------------------------------------------------------------------------

/// The region name scaffold gives a generated section (`Imported by` → `imported-by`).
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

/// `(heading, text after it)` for every `## ` section of `body`, outside fenced code.
fn body_segments(body: &str) -> Vec<(String, String)> {
    let mut segments: Vec<(String, String)> = Vec::new();
    let mut fenced = false;
    for line in body.split_inclusive('\n') {
        if is_fence(line) {
            fenced = !fenced;
        }
        if !fenced && let Some(name) = line.trim_end().strip_prefix("## ") {
            segments.push((name.trim().to_owned(), String::new()));
            continue;
        }
        if let Some((_, text)) = segments.last_mut() {
            text.push_str(line);
        }
    }
    segments
}

/// The text of a note once the reply's prose is filed: properties stamped, prose sections from
/// the reply (an absent `Related` keeps the old one), generated regions and other sections with
/// regions (such as *From sessions*) kept, and other old sections (such as *Comments*) at the
/// end.
fn written_text(
    old: &str,
    kind: Kind,
    reply: &ReplyNote,
    account: &str,
    head: Option<&str>,
) -> String {
    let parsed = Note::parse(old);
    let mut front = parsed.frontmatter.clone().unwrap_or_default();
    let summary = reply.summary.as_deref().unwrap_or("").trim().to_owned();
    front.set("summary", Value::Text(summary.clone()));
    front.set("status", Value::Text("written".to_owned()));
    if let Some(head) = head {
        front.set("checked", Value::Text(head.to_owned()));
    }
    front.set("verified_by", Value::List(Vec::new()));
    let mut authors: Vec<String> = front
        .list("authors")
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !authors.iter().any(|author| author == account) {
        authors.push(account.to_owned());
    }
    front.set("authors", Value::List(authors));

    let old_segments = body_segments(&parsed.body);
    let old_segment = |name: &str| {
        old_segments
            .iter()
            .find(|(heading, _)| heading.eq_ignore_ascii_case(name))
            .map(|(_, text)| text.trim_matches('\n').to_owned())
    };
    let schema = kind.sections();
    let known = |heading: &str| schema.iter().any(|s| s.name.eq_ignore_ascii_case(heading));
    let with_regions: Vec<&(String, String)> = old_segments
        .iter()
        .filter(|(heading, text)| !known(heading) && text.contains("<!-- roomia:gen"))
        .collect();
    let others: Vec<&(String, String)> = old_segments
        .iter()
        .filter(|(heading, text)| !known(heading) && !text.contains("<!-- roomia:gen"))
        .collect();

    let mut body = format!("{summary}\n");
    let push = |body: &mut String, heading: &str, text: &str| {
        let text = text.trim_matches('\n');
        if text.is_empty() {
            let _ = write!(body, "\n## {heading}\n\n");
        } else {
            let _ = write!(body, "\n## {heading}\n\n{text}\n");
        }
    };
    for section in schema {
        if section.name == RELATED {
            for (heading, text) in &with_regions {
                push(&mut body, heading, text);
            }
        }
        let text = if section.generated {
            old_segment(section.name).unwrap_or_else(|| {
                let name = region_name(section.name);
                format!("{}\n{}", begin_marker(&name), end_marker(&name))
            })
        } else {
            reply
                .sections
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(section.name))
                .map(|(_, text)| text.clone())
                .filter(|text| !text.trim().is_empty())
                .or_else(|| {
                    (section.name == RELATED)
                        .then(|| old_segment(RELATED))
                        .flatten()
                })
                .unwrap_or_default()
        };
        push(&mut body, section.name, &text);
    }
    if !schema.iter().any(|s| s.name == RELATED) {
        for (heading, text) in &with_regions {
            push(&mut body, heading, text);
        }
    }
    for (heading, text) in &others {
        push(&mut body, heading, text);
    }
    Note {
        frontmatter: Some(front),
        body,
    }
    .render()
}

const REJECTED_PREFIX: &str = "<!-- garden: ";

/// The note with one `<!-- garden: ... -->` line after its summary holding why the last reply
/// was not filed (a previous one is replaced).
fn rejected_text(old: &str, reasons: &[String], date: &str, account: &str) -> String {
    let parsed = Note::parse(old);
    let reasons = reasons.join("; ").replace("--", "-");
    let comment = format!("{REJECTED_PREFIX}not filed {date} ({account}): {reasons} -->\n");
    let mut body = String::new();
    let mut placed = false;
    for line in parsed.body.split_inclusive('\n') {
        if line.trim_start().starts_with(REJECTED_PREFIX) {
            continue;
        }
        body.push_str(line);
        if !placed && !line.trim().is_empty() {
            if !line.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&comment);
            placed = true;
        }
    }
    if !placed {
        body.push_str(&comment);
    }
    Note {
        frontmatter: parsed.frontmatter,
        body,
    }
    .render()
}

/// Who wrote a reply.
#[derive(Clone, Copy, Debug)]
pub struct GardenAuthor<'a> {
    /// The account, as `authors` and the commit author record it.
    pub account: &'a str,
    pub job: Option<&'a str>,
}

/// What one call of a chunked refresh returned: the reply and who wrote it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenReply {
    pub text: String,
    pub account: String,
    pub job: Option<String>,
}

/// A note that was not filed, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rejection {
    pub note: String,
    pub reasons: Vec<String>,
}

/// What [`Vault::garden_ingest`] did with a reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
    /// Notes filed as `written`, by vault path.
    pub filed: Vec<String>,
    /// Notes left as they were.
    pub rejected: Vec<Rejection>,
    /// Concept stubs moved to the trash by a verdict.
    pub removed: Vec<String>,
    /// `(stub, note)` pairs: the stub's name became an alias of the note.
    pub aliased: Vec<(String, String)>,
    /// Reply blocks whose title is in no batch item.
    pub stray: Vec<String>,
    /// Steps after the commit that failed (linking, the queue).
    pub warnings: Vec<String>,
}

impl Ingested {
    /// The notes a retry should ask for again.
    pub fn failed(&self) -> Vec<String> {
        self.rejected
            .iter()
            .map(|rejection| rejection.note.clone())
            .collect()
    }
}

/// What one reply does to one batch item.
enum Outcome {
    File,
    Reject(Vec<String>),
    Remove,
    Alias(String),
}

/// Decides every batch item's outcome from a parsed reply; the reply's texts are checked with
/// `inventory` and `probe`. `notes` are the vault's `(path, text)` for alias targets.
fn judge_reply(
    batch: &Batch,
    reply: &Reply,
    inventory: &Inventory,
    probe: &dyn Fn(&str) -> bool,
    notes: &[(String, String)],
) -> (Vec<(BatchItem, Outcome)>, Vec<String>) {
    let mut stray = Vec::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut outcomes: BTreeMap<String, Outcome> = BTreeMap::new();
    for note in &reply.notes {
        let Some(item) = batch.item(&note.title) else {
            stray.push(note.title.clone());
            continue;
        };
        if !taken.insert(item.note.clone()) {
            continue;
        }
        let reasons = validate(item, note, inventory, probe);
        let outcome = if reasons.is_empty() {
            Outcome::File
        } else {
            Outcome::Reject(reasons)
        };
        outcomes.insert(item.note.clone(), outcome);
    }
    for verdict in &reply.verdicts {
        let Some(item) = batch.item(&verdict.title) else {
            stray.push(verdict.title.clone());
            continue;
        };
        if !taken.insert(item.note.clone()) {
            continue;
        }
        let outcome = if item.kind != Kind::Concept {
            Outcome::Reject(vec!["a verdict is only for concept notes".to_owned()])
        } else {
            match &verdict.verdict {
                Verdict::NotAConcept => Outcome::Remove,
                Verdict::AliasOf(target) => match find_note(notes, target, &item.note) {
                    Some(path) => Outcome::Alias(path),
                    None => Outcome::Reject(vec![format!("alias-of names no note: {target}")]),
                },
            }
        };
        outcomes.insert(item.note.clone(), outcome);
    }
    let judged = batch
        .items
        .iter()
        .map(|item| {
            let outcome = outcomes
                .remove(&item.note)
                .unwrap_or_else(|| Outcome::Reject(vec!["missing from the reply".to_owned()]));
            (item.clone(), outcome)
        })
        .collect();
    (judged, stray)
}

/// The vault path of the code-written note named `name` (its file name or an alias), not
/// `except`.
fn find_note(notes: &[(String, String)], name: &str, except: &str) -> Option<String> {
    let wanted = fold_title(name);
    let mut found = notes.iter().filter(|(rel, text)| {
        if rel == except || rel.starts_with(&format!("{USER_FOLDER}/")) {
            return false;
        }
        let note = Note::parse(text);
        !note.belongs_to_user()
            && (fold_title(stem(rel)) == wanted
                || note
                    .aliases()
                    .iter()
                    .any(|alias| fold_title(alias) == wanted))
    });
    let first = found.next()?;
    found.next().is_none().then(|| first.0.clone())
}

/// `alias` and the stub's own aliases added to the note's `aliases`.
fn add_aliases(text: &str, aliases: &[&str]) -> String {
    let mut note = Note::parse(text);
    let front = note.frontmatter.get_or_insert_with(Default::default);
    let mut list: Vec<String> = front
        .list("aliases")
        .into_iter()
        .map(str::to_owned)
        .collect();
    for alias in aliases {
        if !list.iter().any(|known| known.eq_ignore_ascii_case(alias)) {
            list.push((*alias).to_owned());
        }
    }
    front.set("aliases", Value::List(list));
    note.render()
}

impl Vault {
    /// `git grep -F -q NAME` in the workspace: the fallback for names the inventory misses.
    fn in_workspace(&self, name: &str) -> bool {
        project_git(&self.workspace)
            .args(["grep", "-F", "-q", "--", name])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Files a gardener's reply for `batch` (see the module docs) and commits it as the author's
    /// account with the `Roomia-Kind: garden` trailer, then links the filed notes and takes
    /// them off the queue.
    pub fn garden_ingest(
        &self,
        batch: &Batch,
        reply: &str,
        by: &GardenAuthor<'_>,
        inventory: &Inventory,
    ) -> Result<Ingested> {
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let parsed = parse_reply(reply);
        let notes = self.note_texts();
        let probe = |name: &str| self.in_workspace(name);
        let (judged, stray) = judge_reply(batch, &parsed, inventory, &probe, &notes);
        let head = self.project_head();
        let date = Local::now().format("%Y-%m-%d").to_string();
        let mut done = Ingested {
            stray,
            ..Ingested::default()
        };
        let mut paths: Vec<String> = Vec::new();
        let mut linked: Vec<String> = Vec::new();
        for (item, outcome) in judged {
            let file = self.root.join(&item.note);
            let Ok(old) = fs::read_to_string(&file) else {
                done.rejected.push(Rejection {
                    note: item.note.clone(),
                    reasons: vec!["the note is gone".to_owned()],
                });
                continue;
            };
            match outcome {
                Outcome::File => {
                    let reply_note = parsed
                        .notes
                        .iter()
                        .find(|note| batch.item(&note.title).is_some_and(|i| i.note == item.note))
                        .expect("a filed note has its reply");
                    let text = super::coverage::redact_secrets(&written_text(
                        &old,
                        item.kind,
                        reply_note,
                        by.account,
                        head.as_deref(),
                    ));
                    atomic_write(&file, text.as_bytes())?;
                    paths.push(item.note.clone());
                    linked.push(item.note.clone());
                    done.filed.push(item.note.clone());
                }
                Outcome::Reject(reasons) => {
                    let text = rejected_text(&old, &reasons, &date, by.account);
                    if text != old {
                        atomic_write(&file, text.as_bytes())?;
                        paths.push(item.note.clone());
                    }
                    done.rejected.push(Rejection {
                        note: item.note.clone(),
                        reasons,
                    });
                }
                Outcome::Remove | Outcome::Alias(_) => {
                    if let Outcome::Alias(target) = &outcome {
                        let target_file = self.root.join(target);
                        let target_text = fs::read_to_string(&target_file)
                            .with_context(|| format!("could not read {target}"))?;
                        let stub = Note::parse(&old);
                        let mut aliases = vec![item.title.as_str()];
                        aliases.extend(stub.aliases());
                        atomic_write(&target_file, add_aliases(&target_text, &aliases).as_bytes())?;
                        paths.push(target.clone());
                        linked.push(target.clone());
                        done.aliased.push((item.note.clone(), target.clone()));
                    }
                    let trash = self.root.join(".trash");
                    fs::create_dir_all(&trash)?;
                    let name = write_numbered(&trash, stem(&item.note), old.as_bytes())?;
                    fs::remove_file(&file)?;
                    paths.push(item.note.clone());
                    paths.push(format!(".trash/{name}"));
                    done.removed.push(item.note.clone());
                }
            }
        }
        if !paths.is_empty() {
            paths.sort();
            paths.dedup();
            let author =
                if done.filed.is_empty() && done.aliased.is_empty() && done.removed.is_empty() {
                    CODE_WRITER
                } else {
                    by.account
                };
            let mut message = format!("Garden {}", batch.id);
            if let Some(job) = by.job {
                let _ = write!(message, " (job {job})");
            }
            self.commit_paths_kind(
                author,
                &message,
                &paths.iter().map(String::as_str).collect::<Vec<_>>(),
                Some("garden"),
            )?;
        }
        if !linked.is_empty()
            && let Err(error) = self.link_locked(Some(&linked), true)
        {
            done.warnings.push(format!("linking failed: {error:#}"));
        }
        let finished: BTreeSet<&str> = done
            .filed
            .iter()
            .chain(&done.removed)
            .map(String::as_str)
            .collect();
        if let Err(error) = unqueue(self.room_dir(), &finished) {
            done.warnings
                .push(format!("the queue was not updated: {error:#}"));
        }
        Ok(done)
    }

    /// Refreshes the one `batch` item when its diff is larger than [`DIFF_LINES`] (see
    /// [`Self::refresh_chunks`]): one read-only call per chunk, each within the limit, applied
    /// to the note in order, then written and committed once. `call` gets the packet of each
    /// chunk and returns its reply and author. A reply that fails validation leaves the note as
    /// it was, with the reasons, and is reported in [`Ingested::rejected`].
    pub fn garden_refresh(
        &self,
        batch: &Batch,
        inventory: &Inventory,
        call: &mut dyn FnMut(&str) -> Result<GardenReply>,
    ) -> Result<Ingested> {
        let item = batch
            .items
            .first()
            .context("a refresh batch asks for no note")?;
        let chunks = self.refresh_chunks(item)?;
        if chunks.is_empty() {
            return Ok(Ingested::default());
        }
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let file = self.root.join(&item.note);
        let old = fs::read_to_string(&file)
            .with_context(|| format!("could not read the note {}", item.note))?;
        let total = chunks.len();
        let mut text = old;
        let mut account = String::new();
        let mut job: Option<String> = None;
        let date = Local::now().format("%Y-%m-%d").to_string();
        let mut done = Ingested::default();
        for (index, chunk) in chunks.iter().enumerate() {
            let packet = self.chunk_packet(item, inventory, &text, chunk, index + 1, total)?;
            let reply = call(&packet)?;
            account = reply.account;
            job = reply.job;
            let parsed = parse_reply(&reply.text);
            let probe = |name: &str| self.in_workspace(name);
            let (judged, _stray) = judge_reply(batch, &parsed, inventory, &probe, &[]);
            let outcome = judged
                .into_iter()
                .next()
                .map(|(_, outcome)| outcome)
                .unwrap_or(Outcome::Reject(vec!["missing from the reply".to_owned()]));
            let reasons = match outcome {
                Outcome::File => None,
                Outcome::Reject(reasons) => Some(reasons),
                Outcome::Remove | Outcome::Alias(_) => {
                    Some(vec!["a verdict is only for concept notes".to_owned()])
                }
            };
            if let Some(reasons) = reasons {
                let rejected = rejected_text(&text, &reasons, &date, &account);
                atomic_write(&file, rejected.as_bytes())?;
                self.commit_paths_kind(
                    &account,
                    &format!("Garden {}", batch.id),
                    &[item.note.as_str()],
                    Some("garden"),
                )?;
                done.rejected.push(Rejection {
                    note: item.note.clone(),
                    reasons,
                });
                return Ok(done);
            }
            let reply_note = parsed
                .notes
                .iter()
                .find(|note| batch.item(&note.title).is_some_and(|i| i.note == item.note))
                .expect("a filed note has its reply");
            let head = if index + 1 == total {
                self.project_head()
            } else {
                None
            };
            text = super::coverage::redact_secrets(&written_text(
                &text,
                item.kind,
                reply_note,
                &account,
                head.as_deref(),
            ));
        }
        atomic_write(&file, text.as_bytes())?;
        let mut message = format!("Garden {}", batch.id);
        if let Some(job) = job.as_deref() {
            let _ = write!(message, " (job {job})");
        }
        self.commit_paths_kind(&account, &message, &[item.note.as_str()], Some("garden"))?;
        let linked = vec![item.note.clone()];
        done.filed.push(item.note.clone());
        if let Err(error) = self.link_locked(Some(&linked), true) {
            done.warnings.push(format!("linking failed: {error:#}"));
        }
        let finished: BTreeSet<&str> = done.filed.iter().map(String::as_str).collect();
        if let Err(error) = unqueue(self.room_dir(), &finished) {
            done.warnings
                .push(format!("the queue was not updated: {error:#}"));
        }
        Ok(done)
    }
}

// ---------------------------------------------------------------------------------------------
// Reviews (§8.3)
// ---------------------------------------------------------------------------------------------

/// A review score at or above this sets `verified_by`.
pub const REVIEW_VERIFIED: f64 = 7.0;
/// A review score below this puts the note back on the queue with the reviewer's sentence.
pub const REVIEW_REQUEUE: f64 = 5.0;
/// Notes outside `critical_paths` are reviewed one in this many.
pub const REVIEW_SAMPLE: u32 = 10;

/// The notes of `filed` (a batch's filed notes) to review: every note under a critical path
/// (a vault path prefix or the `source` folder a note covers) and a fixed one in
/// [`REVIEW_SAMPLE`] of the rest, chosen by the note path so a rerun picks the same ones.
fn pick_review_targets(filed: &[String], critical: &[String]) -> Vec<String> {
    filed
        .iter()
        .filter(|note| {
            critical
                .iter()
                .any(|path| under(note, path.trim_end_matches('/')))
                || note.bytes().fold(0u32, |hash, byte| {
                    hash.wrapping_mul(31).wrapping_add(u32::from(byte))
                }) % REVIEW_SAMPLE
                    == 0
        })
        .cloned()
        .collect()
}

/// What a reviewer is told; the note follows.
const REVIEW_RULES: &str = "You review one vault note against the source it describes. Read the note and the files \
it names. Reply with exactly these lines and nothing else:\ncorrect: N\nclear: N\ncomplete: N\nsentence: ONE \
SENTENCE naming the biggest problem (or what is good)\nEach N is 0 to 10: correct (the note matches the code), \
clear (a newcomer follows it), complete (nothing important is missing).";

impl Vault {
    /// The notes of `filed` to review: those under `[vault] critical_paths` and a fixed sample
    /// of the rest (see [`REVIEW_SAMPLE`]).
    pub fn review_targets(&self, filed: &[String]) -> Vec<String> {
        pick_review_targets(filed, &self.critical_paths())
    }

    /// The prompt of one review job for `note`.
    pub fn review_packet(&self, note: &str) -> Result<String> {
        let text = fs::read_to_string(self.root.join(note))
            .with_context(|| format!("could not read {note}"))?;
        Ok(review_packet_text(note, &text))
    }
}

fn review_packet_text(note: &str, text: &str) -> String {
    format!("{REVIEW_RULES}\n\n=== {note} ===\n{text}\n")
}

/// A parsed review reply.
#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    /// Mean of correct, clear and complete.
    pub score: f64,
    pub sentence: String,
}

/// Reads `correct: N`, `clear: N`, `complete: N` (0-10) and a `sentence: TEXT` line. `None`
/// when a score is missing or over 10.
pub fn parse_review(reply: &str) -> Option<Review> {
    let mut scores: [Option<f64>; 3] = [None; 3];
    let mut sentence = String::new();
    for line in reply.lines() {
        let line = line.trim().trim_start_matches(['-', '*', ' ']);
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().trim_matches('*').to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "correct" | "clear" | "complete" => {
                let number: f64 = value
                    .split(['/', ' '])
                    .next()?
                    .trim_matches('*')
                    .parse()
                    .ok()?;
                if !(0.0..=10.0).contains(&number) {
                    return None;
                }
                let slot = ["correct", "clear", "complete"]
                    .iter()
                    .position(|name| *name == key)?;
                scores[slot] = Some(number);
            }
            "sentence" if sentence.is_empty() => sentence = value.to_owned(),
            _ => {}
        }
    }
    let [Some(a), Some(b), Some(c)] = scores else {
        return None;
    };
    Some(Review {
        score: (a + b + c) / 3.0,
        sentence,
    })
}

/// `text` with `reviewer` added to `verified_by`.
fn verified_text(text: &str, reviewer: &str) -> String {
    let mut note = Note::parse(text);
    let mut front = note.frontmatter.clone().unwrap_or_default();
    let mut list: Vec<String> = front
        .list("verified_by")
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !list.iter().any(|name| name == reviewer) {
        list.push(reviewer.to_owned());
    }
    front.set("verified_by", Value::List(list));
    note.frontmatter = Some(front);
    note.render()
}

/// Who reviewed a note and who wrote it.
#[derive(Clone, Copy, Debug)]
pub struct ReviewAuthor<'a> {
    /// The reviewer's account: goes to `verified_by` and the commit author.
    pub reviewer: &'a str,
    /// The gardener's account and model, for `vault-reviews.jsonl`.
    pub author: &'a str,
    pub model: &'a str,
    pub job: Option<&'a str>,
    /// Tokens the review call spent, logged with the score; 0 when unknown.
    pub tokens: u64,
}

/// What [`Vault::garden_review`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct Reviewed {
    pub score: f64,
    /// The score was [`REVIEW_VERIFIED`] or more and `verified_by` was set.
    pub verified: bool,
    /// The score was under [`REVIEW_REQUEUE`] and the note went back on the queue.
    pub requeued: bool,
}

impl Vault {
    /// Files a reviewer's reply for `note`: logs the score with author and model in
    /// `vault-reviews.jsonl`, sets `verified_by` for 7 or more (committed as the reviewer), and
    /// re-queues the note with the reviewer's sentence for under 5. `None` when the reply has no
    /// readable scores; nothing is written then.
    pub fn garden_review(
        &self,
        note: &str,
        reply: &str,
        by: &ReviewAuthor<'_>,
    ) -> Result<Option<Reviewed>> {
        let Some(review) = parse_review(reply) else {
            return Ok(None);
        };
        let _lock = self.lock()?;
        let file = self.root.join(note);
        let old = fs::read_to_string(&file).with_context(|| format!("could not read {note}"))?;
        let verified = review.score >= REVIEW_VERIFIED;
        if verified {
            let text = verified_text(&old, by.reviewer);
            if text != old {
                atomic_write(&file, text.as_bytes())?;
                let mut message = format!("Review {note}");
                if let Some(job) = by.job {
                    let _ = write!(message, " (job {job})");
                }
                self.commit_paths_kind(by.reviewer, &message, &[note], Some("garden"))?;
            }
        }
        // Logged after the `verified_by` commit, so the review is not older than the note.
        super::metrics::record_review(
            self.room_dir(),
            &super::metrics::ReviewRecord {
                note: note.to_owned(),
                author: by.author.to_owned(),
                model: by.model.to_owned(),
                score: review.score,
                sentence: review.sentence.clone(),
                at: Some(Local::now().fixed_offset()),
                tokens: by.tokens,
            },
        )?;
        let requeued = review.score < REVIEW_REQUEUE;
        if requeued {
            let at = Local::now().to_rfc3339();
            let reason = format!("review {:.1}/10: {}", review.score, review.sentence);
            queue_notes(
                self.room_dir(),
                &self.root,
                vec![entry(note, PRIORITY_STALE, reason, by.job, &at)],
            )?;
        }
        Ok(Some(Reviewed {
            score: review.score,
            verified,
            requeued,
        }))
    }
}

// ---------------------------------------------------------------------------------------------
// Review of pending notes (the Memory tab's "Review pending notes" card, `roomia vault review`)
// ---------------------------------------------------------------------------------------------

/// What a reviewer writes per note (four score lines), for the estimate before a call.
pub const REVIEW_OUTPUT_TOKENS: u64 = 150;
/// The standalone reason of a pending-note review job.
pub const PENDING_REVIEW_REASON_PREFIX: &str = "standalone: vault review of ";

/// Tokens one review call is expected to cost: [`Vault::review_packet`] at about four
/// characters per token, plus [`REVIEW_OUTPUT_TOKENS`].
pub fn review_estimate(packet_len: usize) -> u64 {
    (packet_len as u64).div_ceil(4) + REVIEW_OUTPUT_TOKENS
}

/// Where a written note stands with the reviewers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReviewState {
    /// Reviewed, and neither the note nor its source changed since.
    Current,
    /// No review in `vault-reviews.jsonl`.
    #[default]
    Never,
    /// The note or its anchored source changed after the last review.
    Changed,
}

impl ReviewState {
    /// Pending: never reviewed or changed since the last review.
    pub fn pending(self) -> bool {
        self != Self::Current
    }
}

/// The state of a note last committed at `written`, last reviewed at `reviewed` (`None`: never),
/// whose source last changed at `changed` (Unix seconds).
pub fn review_state(
    written: Option<i64>,
    reviewed: Option<i64>,
    changed: Option<i64>,
) -> ReviewState {
    match reviewed {
        None => ReviewState::Never,
        Some(at) if written.is_some_and(|written| written > at) => ReviewState::Changed,
        Some(at) if changed.is_some_and(|changed| changed > at) => ReviewState::Changed,
        Some(_) => ReviewState::Current,
    }
}

/// One note waiting for a review.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingReview {
    /// The note's path inside the vault.
    pub note: String,
    pub state: ReviewState,
    /// The account that last wrote it (`authors`, else `writer`), for `vault-reviews.jsonl`.
    pub author: String,
    /// [`review_estimate`] of its packet.
    pub tokens: u64,
}

/// An agent the room can call to review, for the card's reviewer pick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewAgent {
    pub agent: String,
    /// `models` in routing.toml, or the agent's cached catalog when unlisted; empty when unknown.
    pub models: Vec<String>,
    /// The model to pass, set only for the local agent.
    pub model: Option<String>,
    /// Lists the `heavy` tier.
    pub heavy: bool,
    /// `weight` in routing.toml.
    pub weight: i64,
    /// Routing would call it now (quota not spent, caps not reached).
    pub quota_left: bool,
    /// The account the leader session runs on; never preselected ([`cheap_reviewer`]).
    pub leader: bool,
}

/// Sorts `agents` by heavy-tier eligibility and then by weight, both descending. Tied agents keep
/// their order.
pub fn rank_reviewers(agents: &mut [ReviewAgent]) {
    agents.sort_by(|a, b| b.heavy.cmp(&a.heavy).then(b.weight.cmp(&a.weight)));
}

/// The default reviewer of `agents` (ranked by [`rank_reviewers`]): the strongest with quota
/// left.
pub fn default_reviewer(agents: &[ReviewAgent]) -> Option<usize> {
    agents.iter().position(|agent| agent.quota_left)
}

/// The cheap default reviewer of `agents`: an agent with quota left that is not the leader's
/// account, preferring one without the `heavy` tier, then the highest weight. `None` when only
/// the leader's account (or nothing) has quota left, so the person must choose.
pub fn cheap_reviewer(agents: &[ReviewAgent]) -> Option<usize> {
    agents
        .iter()
        .enumerate()
        .filter(|(_, agent)| agent.quota_left && !agent.leader)
        .min_by_key(|(index, agent)| (agent.heavy, std::cmp::Reverse(agent.weight), *index))
        .map(|(index, _)| index)
}

/// The enabled, installed agents of `room` and the extra accounts it can call (such as
/// `claude2`) as [`ReviewAgent`]s, strongest first. An account routing.toml does not list is
/// ranked as its service's built-in agent. Quotas are read from disk only (no probe, no agent
/// call); the local model is never counted as having quota left, since checking it starts its
/// helper.
pub fn review_agents(room: &crate::room::Room) -> Result<Vec<ReviewAgent>> {
    use crate::{accounts, instances, route, view::Mode};
    let settings = route::Settings::load(room.path())?;
    let workspace = room.workspace();
    let mut installed = instances::all(room, &settings)?;
    for account in accounts::all() {
        if installed
            .iter()
            .any(|instance| instance.name() == account.name)
        {
            continue;
        }
        // An account this room cannot call, such as one not linked to it, is left out.
        if let Ok(instance) = instances::Instance::resolve(room, &settings, &account.name) {
            installed.push(instance);
        }
    }
    installed.retain(|instance| instance.installed_in_mode(&workspace, Mode::ReadOnly));
    installed.sort_by_cached_key(instances::preference_rank);
    let budgets = crate::quota::Budgets::load(Some(room.path()));
    // The routing.toml entry that ranks an instance.
    let entry = |instance: &instances::Instance| {
        if settings.ranking(instance.name()).is_some() {
            instance.name().to_owned()
        } else {
            instance.adapter().name().to_owned()
        }
    };
    let general = crate::settings::SettingsFile::load_default()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    let mut left: BTreeSet<String> = BTreeSet::new();
    // Routed one at a time: accounts ranked by the same entry keep their own quota.
    for instance in &installed {
        let mut quota = instance.quota_in(room.path(), &settings, &budgets, Mode::ReadOnly);
        quota.agent = entry(instance);
        let routed = route::Tier::ALL.into_iter().any(|tier| {
            route::route(
                "review one vault note",
                Some(tier),
                None,
                std::slice::from_ref(&quota),
                &settings,
                chrono::Utc::now(),
                || false,
            )
            .is_ok_and(|decision| !decision.ranked.is_empty())
        });
        if routed {
            left.insert(instance.name().to_owned());
        }
    }
    let mut agents: Vec<ReviewAgent> = installed
        .iter()
        .filter_map(|instance| {
            let name = instance.name();
            let (tiers, enabled, weight) = settings.ranking(&entry(instance))?;
            enabled.then(|| ReviewAgent {
                agent: name.to_owned(),
                models: review_models(instance, &settings),
                model: settings.default_model(name, &general).map(str::to_owned),
                heavy: tiers.contains(&route::Tier::Heavy),
                weight,
                quota_left: left.contains(name),
                leader: false,
            })
        })
        .collect();
    rank_reviewers(&mut agents);
    Ok(agents)
}

/// Models offered for `instance` in vault/wiki pickers: `models` from routing.toml when
/// configured, otherwise the agent's cached catalog on disk (never runs a CLI or network call).
fn review_models(
    instance: &crate::instances::Instance,
    settings: &crate::route::Settings,
) -> Vec<String> {
    let mut config = crate::adapter::Config::default();
    instance.configure(&mut config);
    review_models_with(instance, settings, &config, None)
}

fn review_models_with(
    instance: &crate::instances::Instance,
    settings: &crate::route::Settings,
    config: &crate::adapter::Config,
    opencode_cache: Option<&Path>,
) -> Vec<String> {
    use crate::instances::Agent;
    if let Some(models) = settings.models(instance.name()) {
        return models.to_vec();
    }
    if cfg!(test) && opencode_cache.is_none() {
        return Vec::new();
    }
    match instance.adapter() {
        Agent::Opencode => match opencode_cache {
            Some(path) => crate::adapters::opencode::cached_models_at(path),
            None => crate::adapters::opencode::cached_models(config),
        }
        .unwrap_or_default(),
        Agent::Codex => {
            let catalog = crate::models::Catalog::cached("codex", config);
            let ids = catalog_callable_ids("codex", &catalog);
            if !ids.is_empty() {
                ids
            } else {
                instance
                    .quota_key()
                    .1
                    .as_deref()
                    .and_then(crate::adapters::codex::model_catalog)
                    .map(|models| models.into_iter().map(|model| model.slug).collect())
                    .unwrap_or_default()
            }
        }
        Agent::Agy | Agent::Cursor | Agent::Devin => {
            let program = instance.adapter().name();
            let catalog = crate::models::Catalog::cached(program, config);
            catalog_callable_ids(program, &catalog)
        }
        Agent::Claude | Agent::Copilot | Agent::Local => Vec::new(),
    }
}

fn catalog_callable_ids(program: &str, catalog: &crate::models::Catalog) -> Vec<String> {
    if catalog.is_empty() {
        return Vec::new();
    }
    catalog
        .choices(program, "")
        .into_iter()
        .flat_map(|choice| {
            if choice.effort_in_id {
                choice.variants.into_iter().map(|(_, id)| id).collect()
            } else {
                vec![choice.id]
            }
        })
        .collect()
}

/// Everything the review card needs, computed once off the UI thread; [`review_summary`] then
/// answers for any count without reading a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewPlan {
    /// Notes never reviewed or changed since their last review, in [`order_notes`] order.
    pub pending: Vec<PendingReview>,
    /// Written notes reviewed and unchanged since.
    pub current: usize,
    pub never: usize,
    pub changed: usize,
    /// Tokens the garden and the reviews spent today.
    pub spent: u64,
    /// `[vault] garden_daily_tokens`.
    pub limit: u64,
    /// Agents the room can call, strongest first ([`review_agents`]); the caller fills it.
    pub agents: Vec<ReviewAgent>,
}

/// The review of the first `count` pending notes, as [`review_summary`] reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewSummary {
    /// Notes that would be reviewed: `count`, capped at the pending notes.
    pub notes: usize,
    /// Calls: one per note.
    pub batches: usize,
    pub tokens: u64,
    /// Today's budget left after these tokens; 0 when over.
    pub budget_left: u64,
    pub over_budget: bool,
}

impl ReviewPlan {
    pub fn notes(&self) -> usize {
        self.pending.len()
    }

    pub fn left_today(&self) -> u64 {
        self.limit.saturating_sub(self.spent)
    }

    /// The largest count whose estimate fits today's budget left.
    pub fn fitting_count(&self) -> usize {
        let left = self.left_today();
        let mut used = 0u64;
        self.pending
            .iter()
            .take_while(|note| {
                used = used.saturating_add(note.tokens);
                used <= left
            })
            .count()
    }

    /// The first `count` pending notes, in order.
    pub fn take(&self, count: usize) -> &[PendingReview] {
        &self.pending[..count.min(self.pending.len())]
    }
}

/// The summary of reviewing the first `count` pending notes of `plan`. Pure.
pub fn review_summary(plan: &ReviewPlan, count: usize) -> ReviewSummary {
    let taken = plan.take(count);
    let tokens = taken.iter().map(|note| note.tokens).sum();
    let left = plan.left_today();
    ReviewSummary {
        notes: taken.len(),
        batches: taken.len(),
        tokens,
        budget_left: left.saturating_sub(tokens),
        over_budget: tokens > left,
    }
}

/// Tokens the reviews logged on `date` (`YYYY-MM-DD`, local).
pub fn review_spent_on(room: &Path, date: &str) -> u64 {
    super::metrics::reviews(room)
        .iter()
        .filter(|review| {
            review
                .at
                .is_some_and(|at| at.with_timezone(&Local).format("%Y-%m-%d").to_string() == date)
        })
        .map(|review| review.tokens)
        .sum()
}

/// The workspace file a written note is anchored to, as [`plan_batches`] finds it.
fn review_source(kind: Kind, note: &Note) -> Option<String> {
    let first_path = || {
        note.paths()
            .first()
            .map(|anchor| anchor_path(anchor).to_owned())
    };
    match kind {
        Kind::File | Kind::Module => note
            .field("path")
            .map(|path| path.trim_end_matches('/').to_owned())
            .or_else(first_path),
        Kind::Command | Kind::Screen => note.field("source").map(|s| anchor_path(s).to_owned()),
        Kind::Concept => note
            .list("sources")
            .first()
            .map(|anchor| anchor_path(anchor).to_owned())
            .or_else(first_path),
        _ => first_path(),
    }
}

/// One written note in this many is reviewed besides the decisions.
const REVIEW_SAMPLE_RATE: u64 = 10;

/// Whether the review samples the note at `rel`: every decision, and about one of
/// [`REVIEW_SAMPLE_RATE`] of the others, picked by a stable hash of the path so a rerun
/// picks the same notes.
pub fn in_review_sample(kind: Kind, rel: &str) -> bool {
    if kind == Kind::Decision {
        return true;
    }
    let digest = Sha256::digest(rel.as_bytes());
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(head) % REVIEW_SAMPLE_RATE == 0
}

impl Vault {
    /// The review plan: every gardened, `written` note outside `user/` that
    /// [`in_review_sample`] takes, with its [`ReviewState`] (the counts cover the sample only),
    /// the pending ones in [`order_notes`] order with their estimate, and today's spending
    /// (garden and reviews) and limit. `agents` is left empty. Calls no agent.
    pub fn review_plan(&self) -> Result<ReviewPlan> {
        struct Written {
            note: String,
            source: Option<String>,
            author: String,
            packet: usize,
        }
        let mut written = Vec::new();
        for (rel, text) in self.note_texts() {
            let note = Note::parse(&text);
            let Some(kind) = note.kind() else {
                continue;
            };
            if !gardened(kind)
                || note.belongs_to_user()
                || rel.starts_with(&format!("{USER_FOLDER}/"))
                || !rel.starts_with(&format!("{}/", kind.folder()))
                || note.status() != Some("written")
            {
                continue;
            }
            if !in_review_sample(kind, &rel) {
                continue;
            }
            let author = note
                .list("authors")
                .last()
                .copied()
                .or_else(|| note.writer())
                .unwrap_or_default()
                .to_owned();
            written.push(Written {
                packet: review_packet_text(&rel, &text).len(),
                source: review_source(kind, &note),
                note: rel,
                author,
            });
        }
        let pairs: Vec<(String, Option<String>)> = written
            .iter()
            .map(|note| (note.note.clone(), note.source.clone()))
            .collect();
        let times = self.note_times(&pairs);
        let mut plan = ReviewPlan::default();
        let mut pending = Vec::new();
        let mut ages = Vec::new();
        for note in written {
            let state = review_state(
                times.written.get(&note.note).copied(),
                times.reviewed.get(&note.note).copied(),
                times.changed(note.source.as_deref()),
            );
            match state {
                ReviewState::Current => plan.current += 1,
                ReviewState::Never => plan.never += 1,
                ReviewState::Changed => plan.changed += 1,
            }
            if !state.pending() {
                continue;
            }
            ages.push(times.age(&note.note, note.source.as_deref()));
            pending.push(PendingReview {
                note: note.note,
                state,
                author: note.author,
                tokens: review_estimate(note.packet),
            });
        }
        plan.pending = order_notes(&ages)
            .into_iter()
            .map(|index| pending[index].clone())
            .collect();
        let date = Local::now().format("%Y-%m-%d").to_string();
        let room = self.room_dir();
        plan.spent = spent_on(room, &date).saturating_add(review_spent_on(room, &date));
        plan.limit = self.garden_daily_tokens();
        Ok(plan)
    }
}

// ---------------------------------------------------------------------------------------------
// Log and daily budget
// ---------------------------------------------------------------------------------------------

/// One garden job, a line of `vault-garden.jsonl`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GardenRun {
    /// RFC 3339 time the run ended.
    pub at: String,
    /// Local `YYYY-MM-DD`, the day the tokens count against.
    pub date: String,
    pub batch: String,
    /// 1 for the first call, 2 for the retry on another agent.
    pub attempt: u32,
    pub agent: String,
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// Input plus output tokens the call reported (the estimate when it reported none).
    pub tokens: u64,
    pub notes: Vec<String>,
    pub filed: Vec<String>,
    pub rejected: Vec<Rejection>,
    pub removed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Appends `run` to the garden log in `room`.
pub fn record_run(room: &Path, run: &GardenRun) -> Result<()> {
    let mut line = serde_json::to_string(run)?;
    line.push('\n');
    let path = room.join(LOG_FILE);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Every run in the garden log of `room`; unreadable lines are skipped.
pub fn runs(room: &Path) -> Vec<GardenRun> {
    fs::read_to_string(room.join(LOG_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Tokens garden runs spent on `date` (`YYYY-MM-DD`).
pub fn spent_on(room: &Path, date: &str) -> u64 {
    runs(room)
        .iter()
        .filter(|run| run.date == date)
        .map(|run| run.tokens)
        .sum()
}

#[cfg(test)]
mod tests;
