use std::{
    env,
    ffi::OsString,
    fmt,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

pub(crate) const CLAUDE_CACHE: &str = "claude-rate.json";
pub(crate) const AGY_CACHE: &str = "agy-quota.json";
const WEEK: i64 = 7 * 24 * 3600;
const AGY_ANCHOR: i64 = 1796692145;

#[derive(Debug)]
pub struct Quota {
    pub agent: String,
    pub windows: Vec<Window>,
    pub plan: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct Window {
    pub name: String,
    pub used: Reading,
    pub resets_at: Option<DateTime<Utc>>,
    pub read_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reading {
    Exact(f32),
    Range(f32, f32),
    Unknown,
}

impl fmt::Display for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(value) => write!(f, "{}%", value.round()),
            Self::Range(low, high) => write!(f, "~{}–{}% (estimate)", low.floor(), high.ceil()),
            Self::Unknown => f.write_str("—"),
        }
    }
}

impl Window {
    pub fn age(&self, now: DateTime<Utc>) -> String {
        self.read_at.map_or_else(
            || "age unknown".into(),
            |read_at| {
                let minutes = (now - read_at).num_minutes().max(0);
                format!("{}h {}m ago", minutes / 60, minutes % 60)
            },
        )
    }

    pub fn note(&self, agent: &str, now: DateTime<Utc>) -> Option<&'static str> {
        (agent == "codex"
            && self.used == Reading::Exact(0.0)
            && self.resets_at.is_some_and(|reset| reset <= now))
        .then_some("window reset")
    }
}

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.used, self.age(Utc::now()))
    }
}

fn quota(agent: &str, windows: Vec<Window>, plan: Option<String>, error: Option<&str>) -> Quota {
    Quota {
        agent: agent.into(),
        windows,
        plan,
        error: error.map(str::to_owned),
    }
}

fn exact(value: Option<f64>) -> Reading {
    value.map_or(Reading::Unknown, |value| {
        Reading::Exact(value.clamp(0.0, 100.0) as f32)
    })
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| time.to_utc());
    }
    let secs = value.as_f64()?;
    if !(0.0..253_402_214_400.0).contains(&secs) {
        return None;
    }
    DateTime::from_timestamp(secs as i64, (secs.fract() * 1e9) as u32)
}

fn events(path: &Path) -> impl Iterator<Item = Value> {
    File::open(path).into_iter().flat_map(|file| {
        BufReader::new(file)
            .split(b'\n')
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_slice(&line).ok())
    })
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn children(path: &Path) -> impl Iterator<Item = (PathBuf, fs::FileType)> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.path(), entry.file_type().ok()?))
        })
}

pub(crate) fn rollouts(root: &Path, files: &mut Vec<(SystemTime, PathBuf)>) {
    for (path, kind) in children(root) {
        if kind.is_dir() {
            rollouts(&path, files);
        } else if kind.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            && let Some(time) = modified(&path)
        {
            files.push((time, path));
        }
    }
}

fn last_rates(event: &Value) -> Option<&Value> {
    match event {
        Value::Object(fields) => fields
            .values()
            .rev()
            .find_map(last_rates)
            .or_else(|| fields.get("rate_limits").filter(|rates| rates.is_object())),
        Value::Array(items) => items.iter().rev().find_map(last_rates),
        _ => None,
    }
}

pub(crate) fn codex_sessions(home: &Path) -> PathBuf {
    codex_sessions_for(home, env::var_os("CODEX_HOME"))
}

fn codex_sessions_for(home: &Path, codex_home: Option<OsString>) -> PathBuf {
    codex_home
        .map_or_else(|| home.join(".codex"), PathBuf::from)
        .join("sessions")
}

pub fn read_codex(home: &Path, now: DateTime<Utc>) -> Quota {
    read_codex_sessions(&codex_sessions(home), now)
}

fn read_codex_sessions(sessions: &Path, now: DateTime<Utc>) -> Quota {
    let mut files = Vec::new();
    rollouts(sessions, &mut files);
    files.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in files {
        let Some((rates, read_at)) = events(&path)
            .filter_map(|event| Some((last_rates(&event)?.clone(), timestamp(&event["timestamp"]))))
            .last()
        else {
            continue;
        };

        let windows: Vec<_> = [("primary", "5 h"), ("secondary", "Weekly")]
            .into_iter()
            .filter(|(key, _)| rates[*key].is_object())
            .map(|(key, name)| {
                let resets_at = timestamp(&rates[key]["resets_at"]);
                let used = if resets_at.is_some_and(|reset| reset <= now) {
                    Reading::Exact(0.0)
                } else {
                    exact(rates[key]["used_percent"].as_f64())
                };
                Window {
                    name: name.into(),
                    used,
                    resets_at,
                    read_at,
                }
            })
            .collect();
        let error = windows
            .is_empty()
            .then_some("Rate-limit event has no windows");
        return quota(
            "codex",
            windows,
            rates["plan_type"].as_str().map(str::to_owned),
            error,
        );
    }
    quota("codex", vec![], None, Some("No rate-limit event found"))
}

pub(crate) fn claude_info(event: &Value) -> Option<&Value> {
    (event["type"] == "rate_limit_event" && event["rate_limit_info"].is_object())
        .then_some(&event["rate_limit_info"])
}

pub(crate) fn cache_dir(home: &Path) -> PathBuf {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".cache"))
        .join("roomia")
}

fn read_at(event: &Value) -> Option<DateTime<Utc>> {
    timestamp(&event["read_at"]).or_else(|| timestamp(&event["written_at"]))
}

fn latest_in(
    path: &Path,
    valid: impl Fn(&Value) -> bool,
) -> Option<(Value, Option<DateTime<Utc>>)> {
    let fallback = modified(path).map(Into::into);
    events(path)
        .filter(valid)
        .map(|event| {
            let time = read_at(&event);
            (event, time)
        })
        .max_by_key(|(_, time)| *time)
        .map(|(event, time)| (event, time.or(fallback)))
}

fn latest(
    cache: &Path,
    room: &Path,
    name: &str,
    valid: impl Fn(&Value) -> bool,
) -> Option<(Value, Option<DateTime<Utc>>)> {
    [room, cache]
        .into_iter()
        .filter_map(|dir| latest_in(&dir.join(name), &valid))
        .max_by_key(|(_, time)| *time)
}

pub(crate) fn write_cache(cache: &Path, name: &str, event: &Value) -> Result<()> {
    fs::create_dir_all(cache)?;
    let lock = File::open(cache)?;
    lock.lock()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let path = cache.join(name);
    if name == CLAUDE_CACHE {
        let mut windows = claude_windows(&path);
        merge_claude(&mut windows, event);
        return save_claude_windows(&path, &windows);
    }
    let time = read_at(event);
    if latest_in(&path, |event| event.is_object()).is_none_or(|(_, old)| old <= time) {
        crate::room::atomic_write(&path, &serde_json::to_vec(event)?)?;
    }
    Ok(())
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

pub fn cache_claude_status(home: &Path, limits: &Value, now: DateTime<Utc>) -> Result<()> {
    cache_claude_status_in(&cache_dir(home), limits, now)
}

fn cache_claude_status_in(cache: &Path, limits: &Value, now: DateTime<Utc>) -> Result<()> {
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
        return Ok(());
    }

    fs::create_dir_all(cache)?;
    let lock = File::open(cache)?;
    // A status line can wait for the next refresh if another process owns the cache.
    if let Err(error) = lock.try_lock() {
        return match error {
            std::fs::TryLockError::WouldBlock => Ok(()),
            _ => Err(error.into()),
        };
    }
    let _guard = crate::state::UnlockOnDrop(lock);
    let path = cache.join(CLAUDE_CACHE);
    let mut windows = claude_windows(&path);
    let mut changed = false;
    for (window, (usage, reset)) in windows.iter_mut().zip(readings) {
        if usage.is_none() && reset.is_none() {
            continue;
        }
        if window.as_ref().is_some_and(|old| {
            old.observed.is_some_and(|observed| {
                let age = now - observed;
                age < chrono::TimeDelta::zero()
                    || (age < chrono::TimeDelta::seconds(60)
                        && old.data["utilization"].as_f64() == usage
                        && timestamp(&old.data["resetsAt"]) == reset)
            })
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
    Ok(())
}

pub fn read_claude(home: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    read_claude_cached(&cache_dir(home), room, now)
}

pub(crate) fn read_claude_cached(cache: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    let room = claude_windows(&room.join(CLAUDE_CACHE));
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
            })
        })
        .collect();
    let error = windows
        .is_empty()
        .then_some("No Claude rate-limit windows found");
    quota("claude", windows, None, error)
}

pub fn read_agy(home: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    read_agy_cached(home, &cache_dir(home), room, now)
}

fn read_agy_cached(home: &Path, cache: &Path, room: &Path, now: DateTime<Utc>) -> Quota {
    let observed = latest(cache, room, AGY_CACHE, |event| {
        timestamp(&event["resets_at"]).is_some()
    });
    if let Some((event, read_at)) = &observed
        && event["status"].as_u64() == Some(429)
        && let Some(reset) = timestamp(&event["resets_at"])
        && reset > now
    {
        return quota(
            "agy",
            vec![Window {
                name: "Weekly".into(),
                used: Reading::Exact(100.0),
                resets_at: Some(reset),
                read_at: *read_at,
            }],
            None,
            None,
        );
    }

    let anchor = observed
        .and_then(|(event, _)| timestamp(&event["resets_at"]))
        .map_or(AGY_ANCHOR, |reset| reset.timestamp());
    let start = anchor + (now.timestamp() - anchor).div_euclid(WEEK) * WEEK;
    let reset = start + WEEK;
    let mut read_at = None;
    let mut used = 0.0;
    for (directory, kind) in children(&home.join(".gemini/antigravity-cli/brain")) {
        if !kind.is_dir() {
            continue;
        }
        let path = directory.join(".system_generated/logs/transcript_full.jsonl");
        let fallback = modified(&path).map(Into::into);
        for event in events(&path) {
            let Some(observed) = timestamp(&event["created_at"]).or(fallback) else {
                continue;
            };
            if !(start..reset).contains(&observed.timestamp()) {
                continue;
            }
            let input = event["input_tokens"].as_u64();
            let output = event["output_tokens"].as_u64();
            if input.is_some() || output.is_some() || event["cache_read_tokens"].as_u64().is_some()
            {
                read_at = read_at.max(Some(observed));
                used += 0.054 * (input.unwrap_or_default() as f64 / 1000.0)
                    + 0.35 * (output.unwrap_or_default() as f64 / 1000.0);
            }
        }
    }
    let reading = if read_at.is_some() {
        Reading::Range(
            (used - 5.0).clamp(0.0, 100.0) as f32,
            (used + 5.0).clamp(0.0, 100.0) as f32,
        )
    } else {
        Reading::Unknown
    };
    quota(
        "agy",
        vec![Window {
            name: "Weekly".into(),
            used: reading,
            resets_at: DateTime::from_timestamp_secs(reset),
            read_at,
        }],
        None,
        read_at
            .is_none()
            .then_some("No token records in the current window"),
    )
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
    fn codex_reads_last_rates_and_applies_reset() -> Result<()> {
        let home = tempfile::tempdir()?;
        fixture(
            home.path(),
            ".codex/sessions/2026/12/01/rollout-test.jsonl",
            &[
                json!({"rate_limits":{"primary":{"used_percent":2}}}),
                json!({"timestamp":"2026-12-01T03:48:00Z","payload":{"rate_limits":{
                    "primary":{"used_percent":42,"resets_at": "2026-12-01T06:00:00Z"},
                    "secondary":{"used_percent":81,"resets_at": "2026-12-07T06:00:00Z"},
                    "plan_type":"fixture"
                }}}),
            ],
        )?;
        let now = time("2026-12-01T07:00:00Z");
        let quota = read_codex_sessions(&codex_sessions_for(home.path(), None), now);
        assert_eq!(quota.plan.as_deref(), Some("fixture"));
        assert_eq!(quota.windows[0].used, Reading::Exact(0.0));
        assert_eq!(quota.windows[0].note("codex", now), Some("window reset"));
        assert_eq!(quota.windows[1].used.to_string(), "81%");
        assert_eq!(quota.windows[1].age(now), "3h 12m ago");
        Ok(())
    }

    #[test]
    fn status_cache_preserves_separate_windows_and_refreshes_after_a_minute() -> Result<()> {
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
        cache_claude_status_in(&cache, &limits, now)?;
        let initial = fs::read(cache.join(CLAUDE_CACHE))?;
        let within = now + chrono::TimeDelta::seconds(59);
        cache_claude_status_in(&cache, &limits, within)?;
        assert_eq!(fs::read(cache.join(CLAUDE_CACHE))?, initial);
        let minute = now + chrono::TimeDelta::seconds(60);
        cache_claude_status_in(&cache, &json!({"five_hour":limits["five_hour"]}), minute)?;
        let quota = read_claude_cached(&cache, &room, minute);
        assert_eq!(quota.windows[0].resets_at, Some(five));
        assert_eq!(quota.windows[0].read_at, Some(minute));
        assert_eq!(quota.windows[1].resets_at, Some(seven));
        assert_eq!(quota.windows[1].read_at, Some(now));

        write_cache(
            &cache,
            CLAUDE_CACHE,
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
        write_cache(&cache, CLAUDE_CACHE, &claude(older))?;
        assert_eq!(
            read_claude_cached(&cache, &room, now).windows[0].used,
            Reading::Exact(35.0)
        );
        write_cache(&cache, CLAUDE_CACHE, &claude(now))?;
        write_cache(&cache, CLAUDE_CACHE, &claude(older))?;
        for room in [&room, &dir.path().join("other")] {
            let quota = read_claude_cached(&cache, room, now);
            assert_eq!(quota.windows[0].used, Reading::Exact(60.0));
            assert_eq!(quota.windows[0].read_at, Some(now));
        }

        let agy = |read_at, resets_at| {
            json!({
                "status": 429, "read_at": read_at, "resets_at": resets_at
            })
        };
        let future = time("2026-12-02T08:00:00Z");
        fixture(&room, AGY_CACHE, &[agy(newer, future)])?;
        write_cache(&cache, AGY_CACHE, &agy(older, older))?;
        let read = || read_agy_cached(dir.path(), &cache, &room, now);
        assert_eq!(read().windows[0].read_at, Some(newer));
        assert_eq!(read().windows[0].used, Reading::Exact(100.0));
        write_cache(&cache, AGY_CACHE, &agy(now, now))?;
        assert_eq!(read().windows[0].used, Reading::Unknown);
        Ok(())
    }

    #[test]
    fn agy_estimates_current_week_and_prefers_active_429() -> Result<()> {
        let root = tempfile::tempdir()?;
        let now = time("2026-12-02T07:00:00Z");
        fixture(
            root.path(),
            ".gemini/antigravity-cli/brain/test/.system_generated/logs/transcript_full.jsonl",
            &[
                json!({"created_at":"2026-12-01T00:00:00Z","input_tokens":9999999}),
                json!({"created_at":"2026-12-02T05:00:00Z","input_tokens":100000,"output_tokens":30000,"cache_read_tokens":9999}),
            ],
        )?;
        let read = |now| read_agy_cached(root.path(), &root.path().join("cache"), root.path(), now);
        assert_eq!(read(now).windows[0].used, Reading::Range(10.9, 20.9));
        assert_eq!(Reading::Range(90.0, 95.0).to_string(), "~90–95% (estimate)");
        fixture(
            root.path(),
            AGY_CACHE,
            &[json!({
                "status":429,"resets_at":"2026-12-02T08:00:00Z","read_at":"2026-12-02T06:00:00Z"
            })],
        )?;
        assert_eq!(read(now).windows[0].used, Reading::Exact(100.0));
        let after = time("2026-12-02T08:00:00Z");
        assert_eq!(read(after).windows[0].used, Reading::Unknown);
        assert_eq!(
            read(after).windows[0].resets_at,
            Some(after + chrono::TimeDelta::days(7))
        );
        Ok(())
    }
}
