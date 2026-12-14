//! When the leader last read each agent card (issue 142), kept per leader session in
//! `card-reads.json` in the room dir. `call_agent` refuses an agent whose card was last read more
//! than `[leader] card_read_minutes` ago. The startup cards in the MCP instructions count as a
//! read at session start. The `leader` card is only a soft notice in the `room_status` footer.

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
    #[serde(default)]
    reads: BTreeMap<String, DateTime<Utc>>,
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

/// Record that the leader of `session` read the card of each of `agents` (or `leader`) at `now`.
pub fn record<'a>(
    room: &Path,
    session: &str,
    agents: impl IntoIterator<Item = &'a str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let mut state = load(room);
    let entry = state.sessions.entry(session.to_owned()).or_default();
    entry.started.get_or_insert(now);
    for agent in agents {
        entry.reads.insert(agent.to_owned(), now);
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

/// Refuse a call to `agent` when its card was last read more than `minutes` ago (never read
/// counts as too old). `minutes` 0 turns the check off. A session that never got the startup
/// cards (a raw client that did not initialize) has no record and is not checked.
pub fn check(
    room: &Path,
    session: &str,
    agent: &str,
    minutes: u64,
    now: DateTime<Utc>,
) -> Result<()> {
    if minutes == 0
        || !load(room).sessions.contains_key(session)
        || within(last_read(room, session, agent), now, minutes)
    {
        return Ok(());
    }
    bail!(
        "The card of {agent} was not read in the last {minutes} minutes. Read agent_manual for {agent}, then call again."
    )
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
    fn refused_after_n_minutes_and_accepted_after_a_read() {
        let room = tempfile::tempdir().unwrap();
        record(room.path(), "s", ["codex"], at(0)).unwrap();
        check(room.path(), "s", "codex", 30, at(30)).unwrap();
        let error = check(room.path(), "s", "codex", 30, at(31)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Read agent_manual for codex, then call again.")
        );
        record(room.path(), "s", ["codex"], at(31)).unwrap();
        check(room.path(), "s", "codex", 30, at(60)).unwrap();
    }

    #[test]
    fn zero_minutes_turns_the_check_off() {
        let room = tempfile::tempdir().unwrap();
        check(room.path(), "s", "codex", 0, at(10_000)).unwrap();
    }

    #[test]
    fn agents_and_sessions_are_independent() {
        let room = tempfile::tempdir().unwrap();
        record(room.path(), "s", ["codex"], at(0)).unwrap();
        record(room.path(), "other", ["claude"], at(0)).unwrap();
        assert!(check(room.path(), "s", "claude", 30, at(1)).is_err());
        assert!(check(room.path(), "other", "codex", 30, at(1)).is_err());
        check(room.path(), "s", "codex", 30, at(1)).unwrap();
        check(room.path(), "other", "claude", 30, at(1)).unwrap();
    }

    #[test]
    fn the_leader_card_is_a_notice_after_an_hour() {
        let room = tempfile::tempdir().unwrap();
        assert!(leader_notice(room.path(), "s", at(0)).is_some());
        record(room.path(), "s", ["leader"], at(0)).unwrap();
        assert!(leader_notice(room.path(), "s", at(60)).is_none());
        assert!(leader_notice(room.path(), "s", at(61)).is_some());
    }
}
