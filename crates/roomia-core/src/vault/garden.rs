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
    CODE_WRITER, Vault, atomic_write, coverage,
    coverage::{FactKind, fact_check_with, scan_secrets},
    generated::{begin_marker, end_marker},
    inventory::{FileEntry, Inventory, OUTLINE_MIN_LINES},
    lint::list_markdown,
    metrics,
    note::{Note, SUMMARY_CHARS, Value},
    output, project_git,
    route::{QUEUE_FILE, QueueEntry, enqueue},
    schema,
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

mod batches;
mod ingest;
mod log;
mod packet;
mod plan;
mod reply;
mod review;

pub use batches::*;
pub use ingest::*;
pub use log::*;
pub use packet::*;
pub use plan::*;
pub use reply::*;
pub use review::*;

#[cfg(test)]
mod tests;
