//! Token totals of the Claude leader's own interactive sessions, numbers only.
//!
//! Each Claude Code status line hook can read the session transcript JSONL and record the summed
//! assistant token counts (one line per session, rewritten at most once a minute) in
//! `$XDG_CACHE_HOME/roomia/leader-usage.jsonl`. Prompt text, transcript file paths and credentials
//! are never stored.

use chrono::{DateTime, NaiveTime, TimeDelta, Utc};
use roomia_platform::fs::FileLock as _;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::tokens;

/// Minimum interval between rewrites of one session's line.
pub const THROTTLE_SECONDS: i64 = 60;
const KEEP: usize = 500;

/// Summed token counts for one leader session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub output_tokens: u64,
}

impl TokenTotals {
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.cache_read_input_tokens == 0
            && self.cache_creation_input_tokens == 0
            && self.output_tokens == 0
    }

    fn saturating_add(self, other: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            cache_read_input_tokens: self
                .cache_read_input_tokens
                .saturating_add(other.cache_read_input_tokens),
            cache_creation_input_tokens: self
                .cache_creation_input_tokens
                .saturating_add(other.cache_creation_input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
        }
    }

    /// `12k in · 340k cached · 8k out`. "In" is what was not read from the cache, so it
    /// includes cache writes.
    pub fn summary(&self) -> String {
        use crate::cost_summary::tokens;
        roomia_i18n::t(
            "center.leader_tokens",
            "{input} in · {cached} cached · {output} out",
        )
        .replace(
            "{input}",
            &tokens(
                self.input_tokens
                    .saturating_add(self.cache_creation_input_tokens),
            ),
        )
        .replace("{cached}", &tokens(self.cache_read_input_tokens))
        .replace("{output}", &tokens(self.output_tokens))
    }
}

/// One session's latest recorded token totals in `leader-usage.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub session_id: String,
    pub adapter: String,
    pub account_key: String,
    /// [`room_key`] of the room the session was last seen in. Absent outside a room and in
    /// entries written before rooms were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_key: Option<String>,
    #[serde(flatten)]
    pub tokens: TokenTotals,
    pub updated_at: i64,
}

/// Sum the four token fields over assistant messages in a Claude Code transcript JSONL.
///
/// Each `message.id` is counted once, since Claude Code writes one JSONL line per content block
/// of an assistant message. Malformed lines, non-assistant entries, `<synthetic>` messages and
/// missing fields are ignored.
pub fn sum_transcript(jsonl: &str) -> TokenTotals {
    let mut seen = HashSet::new();
    let mut totals = TokenTotals::default();
    for line in jsonl.lines() {
        observe_line(&mut seen, &mut totals, line);
    }
    totals
}

/// Stream-sum a transcript JSONL file on disk without loading it all into memory.
pub fn sum_transcript_file(path: &Path) -> io::Result<TokenTotals> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut seen = HashSet::new();
    let mut totals = TokenTotals::default();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        observe_line(&mut seen, &mut totals, &line);
    }
    Ok(totals)
}

fn observe_line(seen: &mut HashSet<String>, totals: &mut TokenTotals, line: &str) {
    if !line.contains("\"assistant\"") {
        return;
    }
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if event["type"] != "assistant" {
        return;
    }
    let message = &event["message"];
    if message["model"] == "<synthetic>" {
        return;
    }
    let usage = &message["usage"];
    if !usage.is_object() {
        return;
    }
    let is_new = message["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .is_none_or(|id| seen.insert(id.to_owned()));
    if !is_new {
        return;
    }
    totals.input_tokens = totals
        .input_tokens
        .saturating_add(tokens(usage, "input_tokens"));
    totals.cache_read_input_tokens = totals
        .cache_read_input_tokens
        .saturating_add(tokens(usage, "cache_read_input_tokens"));
    totals.cache_creation_input_tokens = totals
        .cache_creation_input_tokens
        .saturating_add(tokens(usage, "cache_creation_input_tokens"));
    totals.output_tokens = totals
        .output_tokens
        .saturating_add(tokens(usage, "output_tokens"));
}

/// Stable, path-free account key matching `burn::path` (`"default"` or canonical path digest).
pub fn account_key(dir: Option<&Path>) -> String {
    dir.map_or_else(
        || "default".to_owned(),
        |dir| {
            crate::state::path_digest(
                &roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned()),
            )
        },
    )
}

pub fn path(home: &Path) -> PathBuf {
    crate::quota::cache_dir(home).join("leader-usage.jsonl")
}

/// Stable, path-free key for a room folder.
pub fn room_key(room: &Path) -> String {
    account_key(Some(room))
}

/// Observed percentage points of the current windows since the session's first reading.
/// The provider reports account usage, so other work between readings can affect the delta.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct SessionShare {
    pub five_hour: Option<f32>,
    pub weekly: Option<f32>,
}

impl SessionShare {
    /// Only the windows with an observed rise; `None` when there is none.
    pub fn summary(self) -> Option<String> {
        use roomia_i18n::t;
        let part = |text: &str, value: f32| text.replace("{share}", &format!("{value:.1}%"));
        let parts: Vec<_> = [
            self.five_hour
                .map(|value| part(t("leader_usage.five_hour", "5 h {share}"), value)),
            self.weekly
                .map(|value| part(t("leader_usage.weekly", "weekly {share}"), value)),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

fn session_share(
    samples: &[crate::burn::Sample],
    session_id: &str,
    now: DateTime<Utc>,
) -> SessionShare {
    let session = crate::state::digest(session_id.as_bytes());
    let points = |window: &str| {
        let mut readings = samples
            .iter()
            .filter(|sample| sample.window == window)
            .rev();
        let last = readings.next()?;
        let reset = last.resets_at?;
        if reset <= now || last.at > now || session_id.is_empty() {
            return None;
        }
        let mut first = last;
        loop {
            let leader = first.leader.as_ref()?;
            if leader.session != session || !(0.0..=100.0).contains(&first.used) {
                return None;
            }
            if !leader.activity {
                break;
            }
            // A trimmed history cannot establish where this session began.
            let previous = readings.next()?;
            if previous.resets_at? != reset {
                break;
            }
            if previous.at >= first.at || previous.used > first.used {
                return None;
            }
            first = previous;
        }
        (first.at < last.at).then_some(last.used - first.used)
    };
    SessionShare {
        five_hour: points("5 h"),
        weekly: points("Weekly"),
    }
}

/// The leader tokens of one room. Each total covers whole sessions: `today` (since 00:00 UTC) and
/// `week` count every token of the sessions last recorded in that window. Sessions recorded after
/// `now` are left out.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RoomUsage {
    /// The most recently recorded session.
    pub session: TokenTotals,
    pub session_share: SessionShare,
    pub session_updated_at: i64,
    pub today: TokenTotals,
    pub week: TokenTotals,
}

impl RoomUsage {
    pub fn session_summary(self) -> String {
        use roomia_i18n::t;
        let mut text = t("leader_usage.session", "Leader session {tokens}")
            .replace("{tokens}", &self.session.summary());
        if let Some(windows) = self.session_share.summary() {
            text.push_str(" · ");
            text.push_str(
                &t("leader_usage.observed", "observed quota use {windows}")
                    .replace("{windows}", &windows),
            );
        }
        text
    }
}

/// `None` when no session was recorded for the room up to `now`.
pub fn room_usage(entries: &[Entry], room_key: &str, now: DateTime<Utc>) -> Option<RoomUsage> {
    let room = entries
        .iter()
        .filter(|entry| entry.room_key.as_deref() == Some(room_key));
    totals(room, now).map(|(usage, _)| usage)
}

fn totals<'a>(
    room: impl Iterator<Item = &'a Entry> + Clone,
    now: DateTime<Utc>,
) -> Option<(RoomUsage, &'a Entry)> {
    let room = room.filter(|entry| entry.updated_at <= now.timestamp());
    let latest = room.clone().max_by_key(|entry| entry.updated_at)?;
    let today = now.date_naive().and_time(NaiveTime::MIN).and_utc();
    let since = |start: DateTime<Utc>| {
        room.clone()
            .filter(|entry| entry.updated_at >= start.timestamp())
            .fold(TokenTotals::default(), |sum, entry| {
                sum.saturating_add(entry.tokens)
            })
    };
    let usage = RoomUsage {
        session: latest.tokens,
        session_share: SessionShare::default(),
        session_updated_at: latest.updated_at,
        today: since(today),
        week: since(now - TimeDelta::days(7)),
    };
    Some((usage, latest))
}

/// The room's totals, narrowed to one Claude account when `account` is given.
fn account_totals<'a>(
    entries: &'a [Entry],
    room_key: &str,
    account: Option<&str>,
    now: DateTime<Utc>,
) -> Option<(RoomUsage, &'a Entry)> {
    let matching = entries.iter().filter(|entry| {
        entry.room_key.as_deref() == Some(room_key)
            && account.is_none_or(|id| entry.adapter == "claude" && entry.account_key == id)
    });
    totals(matching, now)
}

/// Match the latest room session to its own account's history. An estimate already
/// has the selected account's readings, so it can pass them along with its key.
pub fn for_room(
    home: &Path,
    room: &Path,
    now: DateTime<Utc>,
    account: Option<(&str, &[crate::burn::Sample])>,
) -> Option<RoomUsage> {
    let file = path(home);
    if !file.is_absolute() {
        return None;
    }
    let entries = load(&file);
    let key = room_key(room);
    let (mut usage, latest) = account_totals(&entries, &key, account.map(|(id, _)| id), now)?;
    let id = &latest.account_key;
    if let Some((_, samples)) = account {
        usage.session_share = session_share(samples, &latest.session_id, now);
    } else if latest.adapter == "claude"
        && (id == "default" || (id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())))
    {
        let history = crate::burn::path_for_key(home, "claude", id);
        usage.session_share = session_share(&crate::burn::load(&history), &latest.session_id, now);
    }
    Some(usage)
}

pub fn load(path: &Path) -> Vec<Entry> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn is_throttled(existing: &Entry, now_unix: i64) -> bool {
    now_unix >= existing.updated_at && now_unix - existing.updated_at < THROTTLE_SECONDS
}

/// Record one session's token totals in `leader-usage.jsonl` under a lock on the cache folder.
///
/// New sessions append one line (trimming to [`KEEP`] when full). Existing sessions rewrite their
/// line in place at most once every [`THROTTLE_SECONDS`], returning `Ok(false)` when throttled.
pub fn record(path: &Path, entry: &Entry) -> anyhow::Result<bool> {
    if entry.session_id.is_empty() {
        return Ok(false);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = roomia_platform::fs::open_dir_lock(parent)?;
    lock.lock_file()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let mut entries = load(path);
    if let Some(pos) = entries
        .iter()
        .position(|existing| existing.session_id == entry.session_id)
    {
        if is_throttled(&entries[pos], entry.updated_at) {
            return Ok(false);
        }
        let room_key = entry
            .room_key
            .clone()
            .or_else(|| entries[pos].room_key.take());
        entries[pos] = Entry {
            room_key,
            ..entry.clone()
        };
        let mut kept_one = false;
        entries.retain(|existing| {
            if existing.session_id != entry.session_id {
                true
            } else if !kept_one {
                kept_one = true;
                true
            } else {
                false
            }
        });
        if entries.len() > KEEP {
            let skip = entries.len() - KEEP;
            entries.drain(..skip);
        }
        let text: String = entries
            .iter()
            .filter_map(|item| serde_json::to_string(item).ok().map(|line| line + "\n"))
            .collect();
        crate::room::atomic_write(path, text.as_bytes())?;
        return Ok(true);
    }
    if entries.len() + 1 > KEEP {
        entries.push(entry.clone());
        let skip = entries.len() - KEEP;
        let text: String = entries
            .iter()
            .skip(skip)
            .filter_map(|item| serde_json::to_string(item).ok().map(|line| line + "\n"))
            .collect();
        crate::room::atomic_write(path, text.as_bytes())?;
        return Ok(true);
    }
    let line = serde_json::to_string(entry)? + "\n";
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())?;
    Ok(true)
}

/// Sum `transcript` and record it for `session_id`, skipping the transcript read when the session
/// was already recorded within [`THROTTLE_SECONDS`] or has no assistant tokens yet.
pub fn record_transcript(
    path: &Path,
    transcript: &Path,
    session_id: &str,
    adapter: &str,
    account_key: &str,
    room_key: Option<&str>,
    now_unix: i64,
) -> anyhow::Result<bool> {
    if session_id.is_empty() {
        return Ok(false);
    }
    if load(path)
        .iter()
        .any(|existing| existing.session_id == session_id && is_throttled(existing, now_unix))
    {
        return Ok(false);
    }
    let tokens = sum_transcript_file(transcript)?;
    if tokens.is_zero() {
        return Ok(false);
    }
    record(
        path,
        &Entry {
            session_id: session_id.to_owned(),
            adapter: adapter.to_owned(),
            account_key: account_key.to_owned(),
            room_key: room_key.map(str::to_owned),
            tokens,
            updated_at: now_unix,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sums_assistant_tokens_counting_duplicate_message_ids_once() {
        let lines = [
            json!({
                "type": "user",
                "message": {"role": "user", "content": "secret prompt text"}
            }),
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_1",
                    "model": "claude-opus-4-7",
                    "usage": {
                        "input_tokens": 100,
                        "cache_read_input_tokens": 2_000,
                        "cache_creation_input_tokens": 500,
                        "output_tokens": 40
                    }
                }
            }),
            // Second content block for msg_1 must not be double-counted.
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_1",
                    "model": "claude-opus-4-7",
                    "usage": {
                        "input_tokens": 100,
                        "cache_read_input_tokens": 2_000,
                        "cache_creation_input_tokens": 500,
                        "output_tokens": 40
                    }
                }
            }),
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_2",
                    "model": "claude-opus-4-7",
                    "usage": {
                        "input_tokens": 25,
                        "cache_read_input_tokens": 3_000,
                        "cache_creation_input_tokens": 0,
                        "output_tokens": 60
                    }
                }
            }),
            // Synthetic assistant message is ignored.
            json!({
                "type": "assistant",
                "message": {
                    "id": "msg_syn",
                    "model": "<synthetic>",
                    "usage": {
                        "input_tokens": 999,
                        "output_tokens": 999
                    }
                }
            }),
        ];
        let jsonl = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            sum_transcript(&jsonl),
            TokenTotals {
                input_tokens: 125,
                cache_read_input_tokens: 5_000,
                cache_creation_input_tokens: 500,
                output_tokens: 100,
            }
        );
    }

    #[test]
    fn handles_missing_fields_and_malformed_lines() {
        let jsonl = [
            "",
            "{not json at all",
            r#"{"type":"assistant","message":{"id":"msg_no_usage","content":[]}}"#,
            // Later block for msg_no_usage carries usage and should still be counted.
            r#"{"type":"assistant","message":{"id":"msg_no_usage","usage":{"input_tokens":10}}}"#,
            // Missing input_tokens and cache fields; only output_tokens present.
            r#"{"type":"assistant","message":{"id":"msg_partial","usage":{"output_tokens":7}}}"#,
            // Missing message.id still counts.
            r#"{"type":"assistant","message":{"usage":{"cache_read_input_tokens":30,"cache_creation_input_tokens":5}}}"#,
            // Non-numeric token fields default to 0.
            r#"{"type":"assistant","message":{"id":"msg_bad_types","usage":{"input_tokens":"oops","output_tokens":-1}}}"#,
            // Truncated trailing line with "assistant" substring.
            r#"{"type":"assistant","message":{"id":"msg_cut""#,
        ]
        .join("\n");
        assert_eq!(
            sum_transcript(&jsonl),
            TokenTotals {
                input_tokens: 10,
                cache_read_input_tokens: 30,
                cache_creation_input_tokens: 5,
                output_tokens: 7,
            }
        );
    }

    #[test]
    fn record_throttles_and_rewrites_one_line_per_session() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("leader-usage.jsonl");
        let first = Entry {
            session_id: "sess-1".into(),
            adapter: "claude".into(),
            account_key: "default".into(),
            room_key: None,
            tokens: TokenTotals {
                input_tokens: 10,
                cache_read_input_tokens: 20,
                cache_creation_input_tokens: 30,
                output_tokens: 40,
            },
            updated_at: 1_800_000_000,
        };
        assert!(record(&file, &first)?);
        assert_eq!(load(&file), vec![first.clone()]);

        // Within 60 seconds: throttled, no rewrite.
        let too_soon = Entry {
            tokens: TokenTotals {
                input_tokens: 99,
                ..first.tokens
            },
            updated_at: 1_800_000_030,
            ..first.clone()
        };
        assert!(!record(&file, &too_soon)?);
        assert_eq!(load(&file), vec![first.clone()]);

        // Different session appends a second line immediately.
        let other = Entry {
            session_id: "sess-2".into(),
            updated_at: 1_800_000_030,
            ..first.clone()
        };
        assert!(record(&file, &other)?);
        assert_eq!(load(&file), vec![first.clone(), other.clone()]);

        // After 60 seconds: rewrites sess-1's line in place (still 2 lines total).
        let updated = Entry {
            tokens: TokenTotals {
                input_tokens: 50,
                cache_read_input_tokens: 200,
                cache_creation_input_tokens: 30,
                output_tokens: 80,
            },
            updated_at: 1_800_000_060,
            ..first
        };
        assert!(record(&file, &updated)?);
        let raw = fs::read_to_string(&file)?;
        assert_eq!(raw.lines().count(), 2);
        assert_eq!(load(&file), vec![updated, other]);
        Ok(())
    }

    #[test]
    fn session_share_needs_two_matching_readings_in_a_live_period() {
        use crate::burn::{LeaderReading, Sample};
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let sample = |minutes, used, window: &str| Sample {
            at: now - TimeDelta::minutes(minutes),
            window: window.into(),
            used,
            resets_at: Some(now + TimeDelta::hours(1)),
            captured: None,
            leader: Some(LeaderReading {
                session: crate::state::digest(b"one"),
                activity: minutes != 20,
            }),
        };
        let mut samples = [
            sample(20, 12.0, "5 h"),
            sample(10, 15.0, "5 h"),
            sample(5, 17.0, "5 h"),
            sample(5, 60.0, "Weekly"),
        ];
        let share = session_share(&samples, "one", now);
        assert_eq!(share.five_hour, Some(5.0));
        assert_eq!(share.weekly, None);
        assert_eq!(session_share(&samples[1..], "one", now).five_hour, None);
        assert_eq!(session_share(&samples, "two", now), SessionShare::default());
        assert_eq!(
            session_share(&samples, "one", now + TimeDelta::hours(1)),
            SessionShare::default()
        );
        samples[2].resets_at = Some(now + TimeDelta::hours(4));
        assert_eq!(session_share(&samples, "one", now).five_hour, None);
        samples[2].resets_at = samples[1].resets_at;
        samples[1].leader = None;
        assert_eq!(session_share(&samples, "one", now).five_hour, None);
    }

    #[test]
    fn unreadable_shares_are_not_shown() {
        assert_eq!(SessionShare::default().summary(), None);
        let weekly = SessionShare {
            five_hour: None,
            weekly: Some(1.0),
        };
        assert_eq!(weekly.summary().as_deref(), Some("weekly 1.0%"));
        let usage = RoomUsage {
            session: TokenTotals::default(),
            session_share: SessionShare::default(),
            session_updated_at: 0,
            today: TokenTotals::default(),
            week: TokenTotals::default(),
        };
        assert!(!usage.session_summary().contains("quota"));
    }

    #[test]
    fn room_usage_counts_only_the_rooms_sessions_by_window() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap_or_default();
        let entry = |session: &str, room: Option<&str>, input, age: TimeDelta| Entry {
            session_id: session.into(),
            adapter: "claude".into(),
            account_key: "default".into(),
            room_key: room.map(Into::into),
            tokens: TokenTotals {
                input_tokens: input,
                ..TokenTotals::default()
            },
            updated_at: (now - age).timestamp(),
        };
        let entries = [
            entry("latest", Some("a"), 1, TimeDelta::zero()),
            entry("this week", Some("a"), 2, TimeDelta::days(2)),
            entry("older", Some("a"), 4, TimeDelta::days(8)),
            entry("other room", Some("b"), 8, TimeDelta::zero()),
            entry("no room", None, 16, TimeDelta::zero()),
        ];
        let usage = room_usage(&entries, "a", now).map(|usage| {
            (
                usage.session.input_tokens,
                usage.today.input_tokens,
                usage.week.input_tokens,
            )
        });
        assert_eq!(usage, Some((1, 1, 3)));
        assert_eq!(room_usage(&entries, "c", now), None);
    }

    fn room_entry(session: &str, input: u64, updated_at: i64) -> Entry {
        Entry {
            session_id: session.into(),
            adapter: "claude".into(),
            account_key: "default".into(),
            room_key: Some("a".into()),
            tokens: TokenTotals {
                input_tokens: input,
                ..TokenTotals::default()
            },
            updated_at,
        }
    }

    #[test]
    fn future_sessions_are_neither_latest_nor_counted() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap_or_default();
        let entries = [
            room_entry("next second", 1, now.timestamp() + 1),
            room_entry("current", 2, now.timestamp()),
            room_entry("earlier", 4, (now - TimeDelta::days(2)).timestamp()),
            room_entry("next week", 8, (now + TimeDelta::days(7)).timestamp()),
        ];
        for account in [None, Some("default")] {
            let found = account_totals(&entries, "a", account, now).map(|(usage, latest)| {
                (
                    latest.session_id.as_str(),
                    usage.session.input_tokens,
                    usage.session_updated_at,
                    usage.today.input_tokens,
                    usage.week.input_tokens,
                )
            });
            assert_eq!(found, Some(("current", 2, now.timestamp(), 2, 6)));
        }
    }

    #[test]
    fn a_room_with_only_future_sessions_has_no_usage() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap_or_default();
        let entries = [
            room_entry("next second", 1, now.timestamp() + 1),
            room_entry("next week", 2, (now + TimeDelta::days(7)).timestamp()),
        ];
        for account in [None, Some("default")] {
            assert!(account_totals(&entries, "a", account, now).is_none());
        }
        assert_eq!(room_usage(&entries, "a", now), None);
    }

    #[test]
    fn record_transcript_reads_file_and_skips_when_throttled() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let usage_file = dir.path().join("leader-usage.jsonl");
        let transcript = dir.path().join("transcript.jsonl");
        fs::write(
            &transcript,
            json!({
                "type": "assistant",
                "message": {
                    "id": "m1",
                    "usage": {
                        "input_tokens": 11,
                        "cache_read_input_tokens": 22,
                        "cache_creation_input_tokens": 33,
                        "output_tokens": 44
                    }
                }
            })
            .to_string(),
        )?;
        assert!(record_transcript(
            &usage_file,
            &transcript,
            "sess-a",
            "claude",
            "default",
            None,
            1_800_000_000
        )?);
        // Throttled: even if the transcript path is gone, it returns Ok(false) without reading.
        fs::remove_file(&transcript)?;
        assert!(!record_transcript(
            &usage_file,
            &transcript,
            "sess-a",
            "claude",
            "default",
            None,
            1_800_000_045
        )?);
        let entries = load(&usage_file);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].tokens,
            TokenTotals {
                input_tokens: 11,
                cache_read_input_tokens: 22,
                cache_creation_input_tokens: 33,
                output_tokens: 44,
            }
        );
        Ok(())
    }
}
