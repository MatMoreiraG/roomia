//! Claude quota: rate-limit events from headless calls and the status line's readings, saved
//! per account in roomia's cache.

use roomia_platform::fs::FileLock as _;
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Quota, Reading, Window, account_cache_dir, cache_dir, events, exact, modified, quota, read_at,
    timestamp,
};

const CLAUDE_CACHE: &str = "claude-rate.json";
const CLAUDE_STATUS_SESSIONS: &str = "claude-status-sessions.json";
const MAX_STATUS_SESSIONS: usize = 64;

pub(crate) fn claude_info(event: &Value) -> Option<&Value> {
    (event["type"] == "rate_limit_event" && event["rate_limit_info"].is_object())
        .then_some(&event["rate_limit_info"])
}

pub(crate) fn claude_cache_dir(home: &Path, config_dir: Option<&Path>) -> PathBuf {
    account_cache_dir(home, config_dir, "claude")
}

pub(crate) fn write_claude_cache(cache: &Path, event: &Value) -> Result<()> {
    fs::create_dir_all(cache)?;
    let lock = roomia_platform::fs::open_dir_lock(cache)?;
    lock.lock_file()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let path = cache.join(CLAUDE_CACHE);
    let mut windows = claude_windows(&path);
    merge_claude(&mut windows, event);
    save_claude_windows(&path, &windows)
}

const CLAUDE_WINDOWS: [(&str, &str); 2] = [("five_hour", "5 h"), ("seven_day", "Weekly")];

#[derive(Clone)]
struct ClaudeWindow {
    data: Value,
    observed: Option<DateTime<Utc>>,
}

fn claude_windows(path: &Path) -> [Option<ClaudeWindow>; 2] {
    let mut windows = [None, None];
    for event in events(path) {
        merge_claude(&mut windows, &event);
    }
    let fallback = modified(path).map(Into::into);
    for window in windows.iter_mut().flatten() {
        window.observed = window.observed.or(fallback);
    }
    windows
}

fn merge_claude(windows: &mut [Option<ClaudeWindow>; 2], event: &Value) {
    let Some(info) = claude_info(event) else {
        return;
    };
    let observed = read_at(event);
    for ((key, _), window) in CLAUDE_WINDOWS.into_iter().zip(windows) {
        let unified = &info["unifiedWindows"][key];
        let data = if unified.is_object() {
            unified
        } else if info["rateLimitType"] == key {
            info
        } else {
            continue;
        };
        if window.as_ref().is_none_or(|old| old.observed <= observed) {
            *window = Some(ClaudeWindow {
                data: data.clone(),
                observed,
            });
        }
    }
}

fn save_claude_windows(path: &Path, windows: &[Option<ClaudeWindow>; 2]) -> Result<()> {
    let mut bytes = Vec::new();
    for ((key, _), window) in CLAUDE_WINDOWS.into_iter().zip(windows) {
        if let Some(window) = window {
            let mut data = window.data.clone();
            data["rateLimitType"] = key.into();
            if let Some(data) = data.as_object_mut() {
                data.remove("unifiedWindows");
            }
            serde_json::to_writer(
                &mut bytes,
                &json!({
                    "type": "rate_limit_event", "written_at": window.observed, "rate_limit_info": data
                }),
            )?;
            bytes.push(b'\n');
        }
    }
    crate::room::atomic_write(path, &bytes)
}

/// Save a fresh status line reading for the account whose config directory is `dir` (the
/// primary's when `None`). Returns whether a quota window changed.
pub fn cache_claude_status(
    home: &Path,
    dir: Option<&Path>,
    session_id: &str,
    total_api_duration_ms: u64,
    limits: &Value,
    now: DateTime<Utc>,
) -> Result<bool> {
    let cache = claude_cache_dir(home, dir);
    let Some(activity) = update_status(&cache, session_id, total_api_duration_ms, limits, now)?
    else {
        return Ok(false);
    };
    let saved = read_claude_windows(&cache, None, now);
    let history = crate::burn::path(home, "claude", dir);
    let _ = crate::burn::record_leader(&history, &saved, session_id, now, activity);
    Ok(true)
}

#[derive(Default, Deserialize, Serialize)]
struct StatusSessions {
    sessions: Vec<StatusSession>,
}

#[derive(Deserialize, Serialize)]
struct StatusSession {
    session_id: String,
    total_api_duration_ms: u64,
}

#[cfg(test)]
fn cache_claude_status_in(
    cache: &Path,
    session_id: &str,
    total_api_duration_ms: u64,
    limits: &Value,
    now: DateTime<Utc>,
) -> Result<bool> {
    Ok(update_status(cache, session_id, total_api_duration_ms, limits, now)?.is_some())
}

/// Whether the accepted reading followed API activity, or only seeded a window.
fn update_status(
    cache: &Path,
    session_id: &str,
    total_api_duration_ms: u64,
    limits: &Value,
    now: DateTime<Utc>,
) -> Result<Option<bool>> {
    let readings = CLAUDE_WINDOWS.map(|(key, _)| {
        let usage = limits[key]["used_percentage"]
            .as_f64()
            .filter(|value| (0.0..=100.0).contains(value))
            .map(|value| value / 100.0);
        let reset = timestamp(&limits[key]["resets_at"]);
        (usage, reset)
    });
    if readings
        .iter()
        .all(|&(usage, reset)| usage.is_none() && reset.is_none())
    {
        return Ok(None);
    }

    fs::create_dir_all(cache)?;
    let lock = roomia_platform::fs::open_dir_lock(cache)?;
    // A status line can wait for the next refresh if another process owns the cache.
    if let Err(error) = lock.try_lock_file() {
        return match error {
            std::fs::TryLockError::WouldBlock => Ok(None),
            _ => Err(error.into()),
        };
    }
    let _guard = crate::state::UnlockOnDrop(lock);
    let path = cache.join(CLAUDE_CACHE);
    let sessions_path = cache.join(CLAUDE_STATUS_SESSIONS);
    let mut sessions = fs::read(&sessions_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<StatusSessions>(&bytes).ok())
        .unwrap_or_default();
    let (first_report, new_api_activity) = if let Some(index) = sessions
        .sessions
        .iter()
        .position(|session| session.session_id == session_id)
    {
        let stored = sessions.sessions[index].total_api_duration_ms;
        if total_api_duration_ms != stored {
            let mut session = sessions.sessions.remove(index);
            session.total_api_duration_ms = total_api_duration_ms;
            sessions.sessions.push(session);
        }
        // A lower total means the counter restarted (a resume or a crash): a new baseline,
        // treated like a first report.
        (
            total_api_duration_ms < stored,
            total_api_duration_ms > stored,
        )
    } else {
        if sessions.sessions.len() >= MAX_STATUS_SESSIONS {
            let remove = sessions.sessions.len() + 1 - MAX_STATUS_SESSIONS;
            sessions.sessions.drain(..remove);
        }
        sessions.sessions.push(StatusSession {
            session_id: session_id.to_owned(),
            total_api_duration_ms,
        });
        (true, false)
    };
    if first_report || new_api_activity {
        crate::room::atomic_write(&sessions_path, &serde_json::to_vec(&sessions)?)?;
    }

    let mut windows = claude_windows(&path);
    let mut changed = false;
    for (window, (usage, reset)) in windows.iter_mut().zip(readings) {
        if usage.is_none() && reset.is_none() {
            continue;
        }
        // A first report establishes this session's activity counter, but cannot prove that its
        // last API response is newer than an existing reading. It may only seed an empty window.
        if !new_api_activity && (!first_report || window.is_some()) {
            continue;
        }
        if window.as_ref().is_some_and(|old| {
            old.observed
                .is_some_and(|observed| now - observed < chrono::TimeDelta::zero())
        }) {
            continue;
        }
        *window = Some(ClaudeWindow {
            data: json!({"utilization": usage, "resetsAt": reset}),
            observed: Some(now),
        });
        changed = true;
    }
    if changed {
        save_claude_windows(&path, &windows)?;
    }
    Ok(changed.then_some(new_api_activity))
}

pub fn read_claude(home: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    read_claude_account(home, room, None, now)
}

pub(crate) fn read_claude_cached(cache: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    read_claude_windows(cache, Some(room), now)
}

pub fn read_claude_account(
    home: &Path,
    room: &Path,
    dir: Option<&Path>,
    now: DateTime<Utc>,
) -> Quota {
    let cache = claude_cache_dir(home, dir);
    if cache == cache_dir(home) {
        read_claude_cached(&cache, room, now)
    } else {
        read_claude_windows(&cache, None, now)
    }
}

/// The account's saved status line and event readings only, without any room's legacy cache.
pub fn read_claude_saved(home: &Path, dir: Option<&Path>, now: DateTime<Utc>) -> Quota {
    read_claude_windows(&claude_cache_dir(home, dir), None, now)
}

fn read_claude_windows(cache: &Path, room: Option<&Path>, now: DateTime<Utc>) -> Quota {
    let room = room
        .map(|room| claude_windows(&room.join(CLAUDE_CACHE)))
        .unwrap_or_default();
    let cache = claude_windows(&cache.join(CLAUDE_CACHE));
    let windows: Vec<_> = CLAUDE_WINDOWS
        .into_iter()
        .zip(room.into_iter().zip(cache))
        .filter_map(|((_, name), (room, cache))| {
            let window = room
                .into_iter()
                .chain(cache)
                .max_by_key(|window| window.observed)?;
            let resets_at = timestamp(&window.data["resetsAt"]);
            let used = if resets_at.is_some_and(|reset| reset <= now) {
                Reading::Exact(0.0)
            } else {
                exact(
                    window.data["utilization"]
                        .as_f64()
                        .map(|value| value * 100.0),
                )
            };
            Some(Window {
                name: name.into(),
                used,
                resets_at,
                read_at: window.observed,
                credits: None,
            })
        })
        .collect();
    let error = windows
        .is_empty()
        .then_some("No Claude rate-limit windows found");
    quota("claude", windows, None, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use serde_json::json;

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn fixture(root: &Path, name: &str, lines: &[Value]) -> Result<()> {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(path, text)?;
        Ok(())
    }

    #[test]
    fn status_cache_preserves_separate_windows_and_refreshes_after_api_activity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let room = dir.path().join("room");
        let now = time("2026-12-01T07:00:00Z");
        let five = time("2026-12-01T09:00:00Z");
        let seven = time("2026-12-04T09:00:00Z");
        let limits = json!({
            "five_hour": {"used_percentage": 42, "resets_at": five.timestamp()},
            "seven_day": {"used_percentage": 81, "resets_at": seven},
        });
        cache_claude_status_in(&cache, "session-a", 100, &limits, now)?;
        let initial = fs::read(cache.join(CLAUDE_CACHE))?;
        let within = now + chrono::TimeDelta::seconds(59);
        cache_claude_status_in(&cache, "session-a", 100, &limits, within)?;
        assert_eq!(fs::read(cache.join(CLAUDE_CACHE))?, initial);
        let minute = now + chrono::TimeDelta::seconds(60);
        cache_claude_status_in(
            &cache,
            "session-a",
            101,
            &json!({"five_hour":limits["five_hour"]}),
            minute,
        )?;
        let quota = read_claude_cached(&cache, &room, minute);
        assert_eq!(quota.windows[0].resets_at, Some(five));
        assert_eq!(quota.windows[0].read_at, Some(minute));
        assert_eq!(quota.windows[1].resets_at, Some(seven));
        assert_eq!(quota.windows[1].read_at, Some(now));

        write_claude_cache(
            &cache,
            &json!({
                "type":"rate_limit_event", "read_at":minute,
                "rate_limit_info":{"rateLimitType":"five_hour","utilization":0.43}
            }),
        )?;
        let quota = read_claude_cached(&cache, &room, minute);
        assert_eq!(quota.windows[0].used, Reading::Exact(43.0));
        assert_eq!(quota.windows[1].used, Reading::Exact(81.0));
        Ok(())
    }

    #[test]
    fn idle_alternating_session_cannot_replace_a_newer_reading() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let room = dir.path().join("room");
        let now = time("2026-12-01T07:00:00Z");
        let reset = time("2026-12-04T09:00:00Z");
        let limits = |used| json!({"seven_day": {"used_percentage": used, "resets_at": reset}});

        cache_claude_status_in(&cache, "old-session", 100, &limits(97), now)?;
        cache_claude_status_in(
            &cache,
            "new-session",
            200,
            &limits(0),
            now + chrono::TimeDelta::seconds(1),
        )?;
        let quota = read_claude_cached(&cache, &room, now);
        assert_eq!(quota.windows[0].used, Reading::Exact(97.0));

        let fresh = now + chrono::TimeDelta::seconds(2);
        cache_claude_status_in(&cache, "new-session", 201, &limits(0), fresh)?;
        cache_claude_status_in(
            &cache,
            "old-session",
            100,
            &limits(97),
            now + chrono::TimeDelta::seconds(3),
        )?;
        let quota = read_claude_cached(&cache, &room, now);
        assert_eq!(quota.windows[0].used, Reading::Exact(0.0));
        assert_eq!(quota.windows[0].read_at, Some(fresh));
        Ok(())
    }

    #[test]
    fn new_api_activity_accepts_an_early_reset_with_the_same_reset_time() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let room = dir.path().join("room");
        let now = time("2026-12-01T07:00:00Z");
        let reset = time("2026-12-04T09:00:00Z");
        let limits = |used| json!({"seven_day": {"used_percentage": used, "resets_at": reset}});

        cache_claude_status_in(&cache, "session", 100, &limits(97), now)?;
        let fresh = now + chrono::TimeDelta::seconds(1);
        cache_claude_status_in(&cache, "session", 101, &limits(0), fresh)?;
        let quota = read_claude_cached(&cache, &room, fresh);
        assert_eq!(quota.windows[0].used, Reading::Exact(0.0));
        assert_eq!(quota.windows[0].resets_at, Some(reset));
        assert_eq!(quota.windows[0].read_at, Some(fresh));
        Ok(())
    }

    /// #359: a resumed or crashed session counts its API time from a lower total.
    #[test]
    fn a_restarted_session_counter_becomes_the_new_baseline() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let room = dir.path().join("room");
        let now = time("2026-12-01T07:00:00Z");
        let limits = |used| json!({"seven_day": {"used_percentage": used}});
        let at = |seconds| now + chrono::TimeDelta::seconds(seconds);

        cache_claude_status_in(&cache, "session", 500, &limits(10), at(0))?;
        assert!(!cache_claude_status_in(
            &cache,
            "session",
            20,
            &limits(99),
            at(1)
        )?);
        let quota = read_claude_cached(&cache, &room, at(1));
        assert_eq!(quota.windows[0].used, Reading::Exact(10.0));

        assert!(cache_claude_status_in(
            &cache,
            "session",
            21,
            &limits(30),
            at(2)
        )?);
        let quota = read_claude_cached(&cache, &room, at(2));
        assert_eq!(quota.windows[0].used, Reading::Exact(30.0));
        assert_eq!(quota.windows[0].read_at, Some(at(2)));
        Ok(())
    }

    #[test]
    fn status_session_history_is_bounded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let now = time("2026-12-01T07:00:00Z");
        let limits = json!({"five_hour": {"used_percentage": 42}});

        for index in 0..=MAX_STATUS_SESSIONS {
            cache_claude_status_in(&cache, &format!("session-{index}"), 100, &limits, now)?;
        }
        let sessions: StatusSessions =
            serde_json::from_slice(&fs::read(cache.join(CLAUDE_STATUS_SESSIONS))?)?;
        assert_eq!(sessions.sessions.len(), MAX_STATUS_SESSIONS);
        assert_eq!(sessions.sessions[0].session_id, "session-1");
        assert_eq!(sessions.sessions.last().unwrap().session_id, "session-64");
        Ok(())
    }

    #[test]
    fn claude_reads_latest_cached_event() -> Result<()> {
        let root = tempfile::tempdir()?;
        fixture(
            root.path(),
            CLAUDE_CACHE,
            &[
                json!({"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"five_hour","utilization":0.12}}),
                json!({"type":"rate_limit_event","written_at":"2026-12-01T03:48:00Z",
                "rate_limit_info":{"rateLimitType":"five_hour","utilization":0.42,
                "unifiedWindows":{"seven_day":{"utilization":0.81,"resetsAt":1796515200}}}}),
                json!({"type":"result"}),
            ],
        )?;
        let quota = read_claude_cached(
            &root.path().join("cache"),
            root.path(),
            time("2026-12-01T07:00:00Z"),
        );
        assert_eq!(quota.windows[0].used, Reading::Exact(42.0));
        assert_eq!(quota.windows[1].used, Reading::Exact(81.0));
        assert_eq!(quota.windows[1].read_at, Some(time("2026-12-01T03:48:00Z")));
        assert_eq!(
            quota.windows[1].resets_at,
            DateTime::from_timestamp_secs(1796515200)
        );
        Ok(())
    }

    #[test]
    fn migration_compares_shared_and_legacy_observation_times() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path().join("room");
        let cache = dir.path().join("cache");
        let now = time("2026-12-02T07:00:00Z");
        let older = time("2026-12-02T05:00:00Z");
        let newer = time("2026-12-02T06:00:00Z");
        fixture(
            &room,
            CLAUDE_CACHE,
            &[json!({
                "type": "rate_limit_event", "written_at": newer,
                "rate_limit_info": {"rateLimitType": "five_hour", "utilization": 0.35}
            })],
        )?;
        let claude = |read_at| {
            json!({
                "type": "rate_limit_event", "read_at": read_at,
                "rate_limit_info": {"rateLimitType": "five_hour", "utilization": 0.60}
            })
        };
        write_claude_cache(&cache, &claude(older))?;
        assert_eq!(
            read_claude_cached(&cache, &room, now).windows[0].used,
            Reading::Exact(35.0)
        );
        write_claude_cache(&cache, &claude(now))?;
        write_claude_cache(&cache, &claude(older))?;
        for room in [&room, &dir.path().join("other")] {
            let quota = read_claude_cached(&cache, room, now);
            assert_eq!(quota.windows[0].used, Reading::Exact(60.0));
            assert_eq!(quota.windows[0].read_at, Some(now));
        }

        Ok(())
    }
}
