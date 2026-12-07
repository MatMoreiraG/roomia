//! The gardener: batches, packets, reply parser and validation.
//!
//! This file holds the refresh queue for now (§6.4): `<room>/vault-queue.json`, one entry per
//! note waiting for prose, most urgent first. Priorities, from first to last: marked wrong by
//! the person ([`PRIORITY_MARKED`]), contradicted by a job, stale, routed facts, stub. A note is
//! queued once and keeps its most urgent entry. Routing (`route.rs`) adds facts, corrections
//! and candidate stubs; `Vault::after_landing` adds the person's marks, stale notes and the stubs
//! a landing made. Batches (T25) take entries off the front.

use std::{collections::BTreeMap, fs, io, path::Path};

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use super::{
    atomic_write,
    route::{QUEUE_FILE, QueueEntry, enqueue},
};

pub(crate) use super::route::{PRIORITY_MARKED, PRIORITY_STALE, PRIORITY_STUB};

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
        let mut bytes = serde_json::to_vec_pretty(&queue)?;
        bytes.push(b'\n');
        atomic_write(&room.join(QUEUE_FILE), &bytes)?;
    }
    Ok(raised)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::route::PRIORITY_FACTS;

    #[test]
    fn queueing_keeps_the_most_urgent_entry_and_drops_missing_notes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = temp.path();
        let vault = room.join("vault");
        fs::create_dir_all(vault.join("files"))?;
        fs::write(vault.join("files/a.rs.md"), "a")?;
        fs::write(vault.join("files/b.rs.md"), "b")?;
        let at = "2026-12-07T10:00:00+00:00";

        let raised = queue_notes(
            room,
            &vault,
            vec![
                entry("files/a.rs.md", PRIORITY_STUB, "stub".into(), None, at),
                entry(
                    "files/b.rs.md",
                    PRIORITY_FACTS,
                    "fact".into(),
                    Some("j1"),
                    at,
                ),
                entry("files/gone.rs.md", PRIORITY_STALE, "stale".into(), None, at),
            ],
        )?;
        assert_eq!(raised, 3);
        let queue = read_queue(room)?;
        let paths: Vec<&str> = queue.iter().map(|entry| entry.path.as_str()).collect();
        assert_eq!(paths, ["files/b.rs.md", "files/a.rs.md"]);

        // A more urgent reason moves the note up; a less urgent one changes nothing.
        let raised = queue_notes(
            room,
            &vault,
            vec![
                entry("files/a.rs.md", PRIORITY_MARKED, "marked".into(), None, at),
                entry("files/b.rs.md", PRIORITY_STUB, "stub".into(), None, at),
            ],
        )?;
        assert_eq!(raised, 1);
        let queue = read_queue(room)?;
        assert_eq!(queue[0].path, "files/a.rs.md");
        assert_eq!(queue[0].priority, PRIORITY_MARKED);
        assert_eq!(queue[1].priority, PRIORITY_FACTS);
        assert_eq!(queue_notes(room, &vault, Vec::new())?, 0);
        Ok(())
    }
}
