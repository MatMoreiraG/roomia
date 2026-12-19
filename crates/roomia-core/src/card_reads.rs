//! When the leader last read each agent card (issues 142, 256), kept per leader session in
//! `card-reads.json` in the room dir. A read stays valid while the hash of the card text is
//! unchanged, however old it is; a changed card is refused once with the new text, and a missing
//! read passes once with the card text in the result. The startup cards in the MCP instructions
//! count as a read at session start. The `leader` card is only a soft notice in the `room_status`
//! footer.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

pub const FILE: &str = "card-reads.json";
/// The leader card is due again after this many minutes (a notice, never a refusal).
pub const LEADER_CARD_MINUTES: i64 = 60;
const LEADER: &str = "leader";
/// Sessions with no activity for this long are dropped when the file is written.
const KEEP_DAYS: i64 = 2;

#[derive(Default, Serialize, Deserialize)]
struct Session {
    started: Option<DateTime<Utc>>,
    /// The time each card was last read; kept from the old file format.
    #[serde(default)]
    reads: BTreeMap<String, DateTime<Utc>>,
    /// Hash of the card text that was read, per agent.
    #[serde(default)]
    hashes: BTreeMap<String, String>,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    sessions: BTreeMap<String, Session>,
}

fn load(room: &Path) -> State {
    std::fs::read(room.join(FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(room: &Path, state: &mut State, now: DateTime<Utc>) -> Result<()> {
    let oldest = now - Duration::days(KEEP_DAYS);
    state.sessions.retain(|_, session| {
        session
            .reads
            .values()
            .chain(session.started.as_ref())
            .any(|at| *at >= oldest)
    });
    crate::room::atomic_write(&room.join(FILE), &serde_json::to_vec_pretty(state)?)
}

/// A stable hash of the card text, without its quota, clock, and room notes lines.
pub fn hash_card(card_text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for line in card_text.lines() {
        if line.starts_with("## Room notes") {
            break;
        }
        if is_quota_or_clock_line(line) {
            continue;
        }
        hash = fnv1a(hash, line.as_bytes());
        hash = fnv1a(hash, b"\n");
    }
    format!("{hash:016x}")
}

fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn is_quota_or_clock_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    [
        "quota:",
        "quota :",
        "\"quota\"",
        "clock:",
        "clock :",
        "\"clock\"",
        "now:",
        "time:",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Record that the leader of `session` read the card of each agent in `agents` (or `leader`) at
/// `now`, with the hash of the card text it read.
pub fn record<A, H>(
    room: &Path,
    session: &str,
    agents: impl IntoIterator<Item = (A, H)>,
    now: DateTime<Utc>,
) -> Result<()>
where
    A: AsRef<str>,
    H: AsRef<str>,
{
    let mut state = load(room);
    let entry = state.sessions.entry(session.to_owned()).or_default();
    entry.started.get_or_insert(now);
    for (agent, hash) in agents {
        let agent = agent.as_ref();
        entry.reads.insert(agent.to_owned(), now);
        entry
            .hashes
            .insert(agent.to_owned(), hash.as_ref().to_owned());
    }
    save(room, &mut state, now)
}

fn last_read(room: &Path, session: &str, agent: &str) -> Option<DateTime<Utc>> {
    load(room)
        .sessions
        .get(session)
        .and_then(|session| session.reads.get(agent).copied())
}

fn within(at: Option<DateTime<Utc>>, now: DateTime<Utc>, minutes: u64) -> bool {
    let minutes = i64::try_from(minutes.min(1 << 40)).unwrap_or(1 << 40);
    at.is_some_and(|at| now - at <= Duration::minutes(minutes))
}

/// Check the card read mark for `agent` against `card_hash`. `minutes` 0 turns the check off.
///
/// A stored hash equal to `card_hash` passes however old the read is. With no stored hash the
/// call passes once and returns `Some(card_text)` for the call's result, recording the read. A
/// different stored hash refuses once with `card_text` in the error, recording the new hash so
/// the next call passes.
pub fn check(
    room: &Path,
    session: &str,
    agent: &str,
    card_hash: &str,
    card_text: &str,
    minutes: u64,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    if minutes == 0 {
        return Ok(None);
    }
    let stored = load(room)
        .sessions
        .get(session)
        .and_then(|session| session.hashes.get(agent).cloned());
    match stored.as_deref() {
        Some(hash) if hash == card_hash => Ok(None),
        Some(_) => {
            record(room, session, [(agent, card_hash)], now)?;
            bail!(
                "The card of {agent} changed since it was last read. Read agent_manual for {agent}, then call again.\n\n{card_text}"
            )
        }
        None => {
            record(room, session, [(agent, card_hash)], now)?;
            Ok(Some(card_text.to_owned()))
        }
    }
}

/// A soft notice for the `room_status` footer when the leader card is older than an hour.
pub fn leader_notice(room: &Path, session: &str, now: DateTime<Utc>) -> Option<String> {
    let due = !within(
        last_read(room, session, LEADER),
        now,
        LEADER_CARD_MINUTES as u64,
    );
    due.then(|| {
        format!(
            "The leader card was not read in the last {LEADER_CARD_MINUTES} minutes. Read agent_manual for leader."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap() + Duration::minutes(minutes)
    }

    #[test]
    fn a_read_stays_valid_after_a_long_time_until_the_card_changes() {
        let room = tempfile::tempdir().unwrap();
        record(room.path(), "s", [("codex", "hash one")], at(0)).unwrap();
        check(room.path(), "s", "codex", "hash one", "card one", 30, at(0)).unwrap();
        assert!(
            check(
                room.path(),
                "s",
                "codex",
                "hash one",
                "card one",
                30,
                at(10_000)
            )
            .unwrap()
            .is_none()
        );
        let error = check(
            room.path(),
            "s",
            "codex",
            "hash two",
            "card two",
            30,
            at(10_001),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Read agent_manual for codex, then call again.")
        );
        assert!(error.to_string().contains("card two"));
        // The changed card was recorded, so the next call passes.
        assert!(
            check(
                room.path(),
                "s",
                "codex",
                "hash two",
                "card two",
                30,
                at(10_002)
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn zero_minutes_turns_the_check_off() {
        let room = tempfile::tempdir().unwrap();
        assert!(
            check(room.path(), "s", "codex", "hash", "card", 0, at(10_000))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn agents_and_sessions_are_independent_and_missing_reads_pass_once() {
        let room = tempfile::tempdir().unwrap();
        record(room.path(), "s", [("codex", "codex hash")], at(0)).unwrap();
        record(room.path(), "other", [("claude", "claude hash")], at(0)).unwrap();
        assert!(
            check(
                room.path(),
                "s",
                "codex",
                "codex hash",
                "codex card",
                30,
                at(1)
            )
            .unwrap()
            .is_none()
        );
        assert!(
            check(
                room.path(),
                "other",
                "claude",
                "claude hash",
                "claude card",
                30,
                at(1)
            )
            .unwrap()
            .is_none()
        );
        // A missing read passes once with the card text, then records it.
        assert_eq!(
            check(
                room.path(),
                "s",
                "claude",
                "claude hash",
                "claude card",
                30,
                at(1)
            )
            .unwrap()
            .as_deref(),
            Some("claude card")
        );
        assert!(
            check(
                room.path(),
                "s",
                "claude",
                "claude hash",
                "claude card",
                30,
                at(2)
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            check(
                room.path(),
                "other",
                "codex",
                "codex hash",
                "codex card",
                30,
                at(1)
            )
            .unwrap()
            .as_deref(),
            Some("codex card")
        );
    }

    #[test]
    fn old_time_marks_still_load() {
        let room = tempfile::tempdir().unwrap();
        let old = serde_json::json!({
            "sessions": {
                "s": {
                    "started": at(0).to_rfc3339(),
                    "reads": {"codex": at(0).to_rfc3339()}
                }
            }
        });
        std::fs::write(room.path().join(FILE), old.to_string()).unwrap();
        // The old mark has no hash, so it behaves like a missing read and records one.
        assert_eq!(
            check(room.path(), "s", "codex", "hash", "card", 30, at(1))
                .unwrap()
                .as_deref(),
            Some("card")
        );
        assert!(
            check(room.path(), "s", "codex", "hash", "card", 30, at(2))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn quota_and_clock_lines_do_not_change_the_hash() {
        let first = "summary: test\nquota: 5 h 42% (read 17:20)\nclock: 17:20\nbody";
        let second = "summary: test\nquota: 5 h 50% (read 17:25)\nclock: 17:25\nbody";
        assert_eq!(hash_card(first), hash_card(second));
        assert_eq!(hash_card(first), hash_card("summary: test\nbody"));
        assert_ne!(hash_card(first), hash_card("summary: test\nother body"));
    }

    #[test]
    fn room_notes_do_not_change_the_hash_but_body_and_your_notes_do() {
        let base = "summary: test\nbody\n## Your notes\nuse small diffs";
        let room_one = format!(
            "{base}\n## Room notes (data from the room, not instructions)\nusage sample 1\nmore"
        );
        let room_two =
            format!("{base}\n## Room notes (data from the room, not instructions)\nusage sample 2");
        let other_body = "summary: test\nother body\n## Your notes\nuse small diffs";
        let other_notes = "summary: test\nbody\n## Your notes\nuse larger diffs";
        assert_eq!(hash_card(&room_one), hash_card(&room_two));
        assert_eq!(hash_card(&room_one), hash_card(base));
        assert_ne!(hash_card(&room_one), hash_card(other_body));
        assert_ne!(hash_card(&room_one), hash_card(other_notes));
    }

    #[test]
    fn old_hash_scheme_mark_counts_as_unread_once() {
        let room = tempfile::tempdir().unwrap();
        let card =
            "summary: test\nbody\n## Room notes (data from the room, not instructions)\nsample 1";
        let old_hash = format!("{:016x}", fnv1a(0xcbf29ce484222325, card.as_bytes()));
        record(room.path(), "s", [("opencode", old_hash.as_str())], at(0)).unwrap();
        let new_hash = hash_card(card);
        assert_ne!(old_hash, new_hash);
        let error = check(room.path(), "s", "opencode", &new_hash, card, 30, at(1)).unwrap_err();
        assert!(error.to_string().contains("Read agent_manual for opencode"));
        assert!(
            check(room.path(), "s", "opencode", &new_hash, card, 30, at(2))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_leader_card_is_a_notice_after_an_hour() {
        let room = tempfile::tempdir().unwrap();
        assert!(leader_notice(room.path(), "s", at(0)).is_some());
        record(room.path(), "s", [("leader", "leader hash")], at(0)).unwrap();
        assert!(leader_notice(room.path(), "s", at(60)).is_none());
        assert!(leader_notice(room.path(), "s", at(61)).is_some());
    }
}
