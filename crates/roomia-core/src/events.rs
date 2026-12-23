//! The room's event log and the leader's cursor on it.
//!
//! `events.jsonl` in the room state dir is append-only: one JSON line per event, each with a
//! `seq` one above the last. A job adds one event when it ends unread (finished, blocked,
//! failed, stopped at a limit with the leader's ask in `text`, a finished or expired handoff)
//! or when the leader cancels it, one when a background job's agent stops with a provisional
//! result, and the briefing adds
//! events for up to its three newest spend-without-job rises. An event's `key` (a job's id and finish time,
//! or a spend rise) is never logged twice, so a retried merge that ends again adds a new event.
//!
//! Every append also delivers the new events into the leader's mailbox (`leader_mail`).
//!
//! `leader-inbox.json` keeps the last `seq` delivered to the leader. It moves only forward, and
//! only after a reply that carried the events was written (MCP `inbox`), so a restart of the
//! MCP server between a finish and the leader's read loses nothing.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    room::{RoomFence, atomic_write, writes},
    state::UnlockOnDrop,
};

pub const LOG: &str = "events.jsonl";
pub const CURSOR: &str = "leader-inbox.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Review,
    Finished,
    Blocked,
    Failed,
    Cancelled,
    Handoff,
    Spend,
    /// Roomia stopped a job at a limit and saved its work; `text` holds the ask (C13).
    StoppedAtLimit,
    /// A plan started a task by itself, could not, or has every task landed.
    Plan,
    /// The agent of a writing job stopped: its reply and diff can be read, but are not tested
    /// and not on the room branch. The job's own end is logged separately (#350).
    Provisional,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Finished => "finished",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Handoff => "handoff",
            Self::Spend => "spend",
            Self::StoppedAtLimit => "stopped_at_limit",
            Self::Plan => "plan",
            Self::Provisional => "provisional",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Set by [`append`]: one above the last event of the log.
    #[serde(default)]
    pub seq: u64,
    /// When the event was logged.
    pub at: DateTime<Utc>,
    pub kind: Kind,
    /// What the event is about, logged once: `job:<id>@<finish time>` or `spend:<rise>`.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// The job's finish time, which tells a later finish of the same job from this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chair: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// One line for the leader.
    pub line: String,
    /// The full message when one line is not enough: the ask of a job stopped at a limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Cursor {
    /// The last `seq` delivered to the leader.
    seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated: Option<DateTime<Utc>>,
}

pub fn log_path(room: &Path) -> PathBuf {
    room.join(LOG)
}

pub fn cursor_path(room: &Path) -> PathBuf {
    room.join(CURSOR)
}

/// Every readable event, in log order. A torn or foreign line is skipped.
pub fn load(room: &Path) -> Vec<Event> {
    parse(&fs::read_to_string(log_path(room)).unwrap_or_default())
}

fn parse(text: &str) -> Vec<Event> {
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Open the log for appending and hold its lock: appends and cursor moves are serialized.
fn locked(room: &Path, fence: &RoomFence) -> Result<(File, UnlockOnDrop)> {
    // Before the open, which creates the log; again under the lock.
    fence.check(room)?;
    let path = log_path(room);
    let open = || {
        OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)
    };
    let lock = if path.try_exists()? {
        open()?
    } else {
        writes::append(&path, &[], || Ok(open()?))?
    };
    lock.lock_file()?;
    // Checked under the lock; the append itself still goes by path.
    fence.check(room)?;
    Ok((open()?, UnlockOnDrop(lock)))
}

/// Append the events whose `key` is not logged yet, numbering them after the last `seq`.
/// Returns the events it added.
pub fn append(room: &Path, events: impl IntoIterator<Item = Event>) -> Result<Vec<Event>> {
    append_fenced(room, &RoomFence::default(), events)
}

/// Like [`append`], for a writer that opened the room earlier: refuses with `RoomMoved` when
/// `room` no longer names the fenced room.
pub(crate) fn append_fenced(
    room: &Path,
    fence: &RoomFence,
    events: impl IntoIterator<Item = Event>,
) -> Result<Vec<Event>> {
    let mut events = events.into_iter().peekable();
    if events.peek().is_none() || !room.is_dir() {
        return Ok(Vec::new());
    }
    let (mut file, _lock) = locked(room, fence)?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut log = parse(&text);
    let mut seq = log.iter().map(|event| event.seq).max().unwrap_or(0);
    let mut keys: std::collections::HashSet<String> =
        log.iter().map(|event| event.key.clone()).collect();
    let now = Utc::now();
    let mut added = Vec::new();
    for mut event in events {
        if !keys.insert(event.key.clone()) {
            continue;
        }
        seq += 1;
        event.seq = seq;
        event.at = now;
        added.push(event);
    }
    if added.is_empty() {
        return Ok(added);
    }
    // A crash can leave a torn last line; start on a fresh one.
    let mut out = String::new();
    if !text.is_empty() && !text.ends_with('\n') {
        out.push('\n');
    }
    for event in &added {
        out.push_str(&serde_json::to_string(event)?);
        out.push('\n');
    }
    writes::append(&log_path(room), out.as_bytes(), || {
        file.write_all(out.as_bytes())?;
        Ok(file.sync_data()?)
    })?;
    // Best effort: the next append delivers whatever the mailbox missed.
    log.extend(added.iter().cloned());
    let _ = crate::leader_mail::deliver_pending(room, &log, added[0].seq);
    Ok(added)
}

/// The last `seq` delivered to the leader; 0 before the first delivery.
pub fn cursor(room: &Path) -> u64 {
    fs::read(cursor_path(room))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
        .map_or(0, |cursor| cursor.seq)
}

/// Record that the leader received every event up to `seq`. Never moves back, and a called
/// agent (`ROOMIA_ROLE`) moves nothing, like `Jobs::mark_selected_seen`.
pub fn advance(room: &Path, seq: u64) -> Result<()> {
    advance_for(room, seq, std::env::var_os("ROOMIA_ROLE").is_none())
}

fn advance_for(room: &Path, seq: u64, leader: bool) -> Result<()> {
    if !leader || !room.is_dir() {
        return Ok(());
    }
    let _lock = locked(room, &RoomFence::default())?;
    if seq <= cursor(room) {
        return Ok(());
    }
    let cursor = Cursor {
        seq,
        updated: Some(Utc::now()),
    };
    atomic_write(&cursor_path(room), &serde_json::to_vec_pretty(&cursor)?)
}

/// The events after the cursor, oldest first, without moving it.
pub fn unread(room: &Path) -> Vec<Event> {
    let cursor = cursor(room);
    load(room)
        .into_iter()
        .filter(|event| event.seq > cursor)
        .collect()
}

/// Move the cursor to the last `seq` of the log in one step, whoever asks (the owner's
/// `roomia inbox --clear`). Returns how many events it skipped. Never moves back; a missing
/// or empty log changes nothing.
pub fn mark_all_delivered(room: &Path) -> Result<usize> {
    if !room.is_dir() || !log_path(room).try_exists()? {
        return Ok(0);
    }
    let _lock = locked(room, &RoomFence::default())?;
    let cursor_seq = cursor(room);
    let events = load(room);
    let Some(last) = events.iter().map(|event| event.seq).max() else {
        return Ok(0);
    };
    if last <= cursor_seq {
        return Ok(0);
    }
    let skipped = events.iter().filter(|event| event.seq > cursor_seq).count();
    let cursor = Cursor {
        seq: last,
        updated: Some(Utc::now()),
    };
    atomic_write(&cursor_path(room), &serde_json::to_vec_pretty(&cursor)?)?;
    Ok(skipped)
}

/// Clip `text` to its first line of at most `max` characters.
pub fn first_line(text: &str, max: usize) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty());
    let line = line.unwrap_or_default();
    if line.chars().count() <= max {
        return line.to_owned();
    }
    let mut clipped: String = line.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// A notice about a plan for the leader. `key` is logged once, so the same notice never repeats.
pub fn plan_notice(key: String, line: String) -> Event {
    Event {
        seq: 0,
        at: Utc::now(),
        kind: Kind::Plan,
        key,
        job: None,
        finished: None,
        agent: None,
        chair: None,
        status: None,
        line,
        text: None,
    }
}

/// One event per spend rise selected by the briefing.
pub fn spend(entries: &[&crate::spend::Unexplained], show: impl Fn(&str) -> String) -> Vec<Event> {
    entries
        .iter()
        .map(|entry| Event {
            seq: 0,
            at: Utc::now(),
            kind: Kind::Spend,
            key: format!(
                "spend:{}:{}:{}:{}",
                entry.account,
                entry.window,
                entry.from.to_rfc3339(),
                entry.to.to_rfc3339()
            ),
            job: None,
            finished: None,
            agent: Some(entry.account.clone()),
            chair: None,
            status: None,
            line: format!(
                "spend without job: {} {} +{:.0}% between {} and {} UTC",
                show(&entry.account),
                entry.window,
                entry.after - entry.before,
                entry.from.format("%H:%M"),
                entry.to.format("%H:%M")
            ),
            text: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(key: &str) -> Event {
        Event {
            seq: 0,
            at: Utc::now(),
            kind: Kind::Finished,
            key: key.into(),
            job: None,
            finished: None,
            agent: None,
            chair: None,
            status: None,
            line: key.into(),
            text: None,
        }
    }

    #[test]
    fn appends_number_after_the_last_seq_and_skip_logged_keys() -> Result<()> {
        let room = tempfile::tempdir()?;
        let added = append(room.path(), [event("a"), event("b"), event("a")])?;
        assert_eq!(
            added.iter().map(|event| event.seq).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(append(room.path(), [event("b")])?.is_empty());
        // A torn last line from a crash is skipped and the next event starts a new line.
        let mut file = OpenOptions::new()
            .append(true)
            .open(log_path(room.path()))?;
        file.write_all(b"{\"seq\":9,\"at")?;
        assert_eq!(append(room.path(), [event("c")])?[0].seq, 3);
        let keys: Vec<_> = load(room.path())
            .into_iter()
            .map(|event| event.key)
            .collect();
        assert_eq!(keys, ["a", "b", "c"]);
        Ok(())
    }

    #[test]
    fn the_cursor_only_moves_forward() -> Result<()> {
        let room = tempfile::tempdir()?;
        assert_eq!(cursor(room.path()), 0);
        advance_for(room.path(), 4, true)?;
        advance_for(room.path(), 2, true)?;
        assert_eq!(cursor(room.path()), 4);
        // A called agent reads the inbox without moving the leader's cursor.
        advance_for(room.path(), 9, false)?;
        assert_eq!(cursor(room.path()), 4);
        Ok(())
    }

    #[test]
    fn mark_all_delivered_skips_the_undelivered_events() -> Result<()> {
        let room = tempfile::tempdir()?;
        // No log yet: nothing to skip and no file made.
        assert_eq!(mark_all_delivered(room.path())?, 0);
        assert!(!log_path(room.path()).exists());
        // An empty log.
        append(room.path(), [])?;
        assert_eq!(mark_all_delivered(room.path())?, 0);
        assert_eq!(cursor(room.path()), 0);

        append(
            room.path(),
            [event("a"), event("b"), event("c"), event("d")],
        )?;
        // Two were delivered already: only the other two are skipped.
        advance_for(room.path(), 2, true)?;
        assert_eq!(unread(room.path()).len(), 2);
        assert_eq!(mark_all_delivered(room.path())?, 2);
        assert_eq!(cursor(room.path()), 4);
        assert!(unread(room.path()).is_empty());
        // Again: nothing, and the cursor stays.
        assert_eq!(mark_all_delivered(room.path())?, 0);
        assert_eq!(cursor(room.path()), 4);
        // A cursor ahead of the log never goes back.
        advance_for(room.path(), 10, true)?;
        assert_eq!(mark_all_delivered(room.path())?, 0);
        assert_eq!(cursor(room.path()), 10);
        Ok(())
    }

    #[test]
    fn a_plan_notice_is_logged_once_per_key() -> Result<()> {
        let room = tempfile::tempdir()?;
        let notice = || {
            plan_notice(
                "plan:p1:landed".into(),
                "Plan p1: all 2 tasks landed.".into(),
            )
        };
        assert_eq!(append(room.path(), [notice()])?.len(), 1);
        assert!(append(room.path(), [notice()])?.is_empty());
        let log = load(room.path());
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].kind.name(), "plan");
        Ok(())
    }

    #[test]
    fn first_line_clips_to_one_short_line() {
        assert_eq!(first_line("\n  Fix the bug  \nmore", 80), "Fix the bug");
        assert_eq!(first_line("abcdef", 4), "abc…");
    }
}
