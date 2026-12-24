//! Codex quota: rate-limit events in the rollout files under `CODEX_HOME/sessions`, and the
//! app-server's reading cached by roomia.

use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::{
    Quota, Reading, Window, account_cache_dir, children, exact, file_events, modified,
    primary_override, quota, timestamp,
};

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

pub fn read_codex_account(home: &Path, dir: Option<&Path>, now: DateTime<Utc>) -> Quota {
    let mut sessions = vec![dir.map_or_else(|| codex_sessions(home), |dir| dir.join("sessions"))];
    sessions.extend(worker_sessions(home, dir));
    read_codex_in(&sessions, &account_cache_dir(home, dir, "codex"), now)
}

/// The sessions of the calls that ran in the account's worker login (#330). They spend the same
/// quota. The folder belongs to the user's own home, so any other `home` (a fixture) has none.
pub(crate) fn worker_sessions(home: &Path, dir: Option<&Path>) -> Option<PathBuf> {
    if roomia_platform::dirs::home().as_deref() != Some(home) {
        return None;
    }
    Some(crate::worker_folders::existing_login("codex", dir)?.join("sessions"))
}

/// Reads the newest event of all the `sessions` folders of one account.
pub(crate) fn read_codex_in(sessions: &[PathBuf], cache: &Path, now: DateTime<Utc>) -> Quota {
    let from_sessions = read_codex_sessions(sessions, now);
    let newest = from_sessions
        .windows
        .iter()
        .filter_map(|window| window.read_at)
        .max();
    // A reading from the app-server wins when it is newer than the last session event.
    match read_codex_cache(cache) {
        Some((rates, read_at)) if newest.is_none_or(|seen| read_at >= seen) => {
            let windows = codex_windows(&rates, Some(read_at), now);
            if windows.is_empty() {
                return from_sessions;
            }
            let plan = rates["plan_type"].as_str().map(str::to_owned);
            quota("codex", windows, plan, None)
        }
        _ => from_sessions,
    }
}

const CODEX_CACHE: &str = "codex-rate.json";

fn read_codex_cache(cache: &Path) -> Option<(Value, DateTime<Utc>)> {
    let event: Value = serde_json::from_slice(&fs::read(cache.join(CODEX_CACHE)).ok()?).ok()?;
    let read_at = timestamp(&event["read_at"])?;
    event["rate_limits"]
        .is_object()
        .then(|| (event["rate_limits"].clone(), read_at))
}

/// Save the app-server's reading of an account (`dir` is its `CODEX_HOME`; `None` is the primary).
/// `rates` has the session-file shape: `primary` and `secondary` with `used_percent` and
/// `resets_at`, plus `plan_type`.
pub fn cache_codex_rates(
    home: &Path,
    dir: Option<&Path>,
    rates: &Value,
    now: DateTime<Utc>,
) -> Result<()> {
    write_codex_cache(&account_cache_dir(home, dir, "codex"), rates, now)
}

pub(crate) fn write_codex_cache(cache: &Path, rates: &Value, now: DateTime<Utc>) -> Result<()> {
    fs::create_dir_all(cache)?;
    let bytes = serde_json::to_vec(&json!({"read_at": now, "rate_limits": rates}))?;
    crate::room::atomic_write(&cache.join(CODEX_CACHE), &bytes)
}

/// The primary Codex account's sessions.
pub(crate) fn codex_sessions(home: &Path) -> PathBuf {
    primary_override("codex")
        .unwrap_or_else(|| home.join(".codex"))
        .join("sessions")
}

pub fn read_codex(home: &Path, now: DateTime<Utc>) -> Quota {
    read_codex_account(home, None, now)
}

const ROLLOUT_TAIL_BYTES: u64 = 64 * 1024;

fn last_rollout_rates(path: &Path) -> Option<(Value, Option<DateTime<Utc>>)> {
    let rates = |event: Value| Some((last_rates(&event)?.clone(), timestamp(&event["timestamp"])));
    let mut file = File::open(path).ok()?;
    if let Ok(metadata) = file.metadata()
        && metadata.len() > ROLLOUT_TAIL_BYTES
        && file
            .seek(SeekFrom::Start(metadata.len() - ROLLOUT_TAIL_BYTES))
            .is_ok()
    {
        let mut tail = Vec::new();
        if (&mut file)
            .take(ROLLOUT_TAIL_BYTES)
            .read_to_end(&mut tail)
            .is_ok()
        {
            let mut lines = tail.split(|&byte| byte == b'\n');
            // The first line can start in the middle of a record.
            lines.next();
            if let Some(found) = lines
                .rev()
                .find_map(|line| serde_json::from_slice(line).ok().and_then(rates))
            {
                return Some(found);
            }
        }
        // Older readings and records longer than the tail need the full scan.
        file.rewind().ok()?;
    }
    file_events(file).filter_map(rates).last()
}

pub(crate) fn read_codex_sessions(sessions: &[PathBuf], now: DateTime<Utc>) -> Quota {
    let mut files = Vec::new();
    for sessions in sessions {
        rollouts(sessions, &mut files);
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in files {
        let Some((rates, read_at)) = last_rollout_rates(&path) else {
            continue;
        };

        let windows = codex_windows(&rates, read_at, now);
        let windows = if windows.is_empty() {
            exhausted_window(&rates, read_at, now).into_iter().collect()
        } else {
            windows
        };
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

fn codex_windows(rates: &Value, read_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Vec<Window> {
    [("primary", "5 h"), ("secondary", "Weekly")]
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
                credits: None,
            }
        })
        .collect()
}

/// A rate-limit event with no window objects means the 5 h limit ran out: the reset comes as
/// `resets_at` or `resets_in_seconds` on the event itself.
fn exhausted_window(
    rates: &Value,
    read_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<Window> {
    let resets_at = timestamp(&rates["resets_at"]).or_else(|| {
        let seconds = rates["resets_in_seconds"].as_f64()?;
        read_at?.checked_add_signed(chrono::Duration::try_seconds(seconds as i64)?)
    })?;
    (resets_at > now).then_some(Window {
        name: "5 h".into(),
        used: Reading::Limited,
        resets_at: Some(resets_at),
        read_at,
        credits: None,
    })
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
        let quota = read_codex_in(
            &[home.path().join(".codex/sessions")],
            &home.path().join("cache"),
            now,
        );
        assert_eq!(quota.plan.as_deref(), Some("fixture"));
        assert_eq!(quota.windows[0].used, Reading::Exact(0.0));
        assert_eq!(quota.windows[0].note("codex", now), Some("window reset"));
        assert_eq!(quota.windows[1].used.to_string(), "81%");
        assert_eq!(quota.windows[1].age(now), "3h 12m ago");
        Ok(())
    }

    /// #330: calls in the worker login spend the quota of the same account.
    #[test]
    fn codex_reads_the_newest_event_of_all_its_folders() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dirs = ["own", "worker"].map(|name| home.path().join(name));
        let now = time("2026-12-01T07:00:00Z");
        for (dir, used) in dirs.iter().zip([10_u64, 20]) {
            fixture(
                dir,
                "rollout-test.jsonl",
                &[
                    json!({"timestamp":"2026-12-01T06:00:00Z","payload":{"rate_limits":{
                        "primary":{"used_percent":used,"resets_at":"2026-12-01T09:00:00Z"}
                    }}}),
                ],
            )?;
            let file = fs::OpenOptions::new()
                .write(true)
                .open(dir.join("rollout-test.jsonl"))?;
            file.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(used))?;
        }
        let quota = read_codex_in(&dirs, &home.path().join("cache"), now);
        assert_eq!(quota.windows[0].used, Reading::Exact(20.0));
        Ok(())
    }

    #[test]
    fn codex_without_windows_is_exhausted_until_reset() -> Result<()> {
        let home = tempfile::tempdir()?;
        fixture(
            home.path(),
            ".codex/sessions/2026/12/01/rollout-test.jsonl",
            &[
                json!({"timestamp":"2026-12-01T17:34:00Z","payload":{"rate_limits":{
                    "primary":null,"secondary":null,"resets_in_seconds":4680
                }}}),
            ],
        )?;
        let now = time("2026-12-01T17:40:00Z");
        let quota = read_codex_in(
            &[home.path().join(".codex/sessions")],
            &home.path().join("cache"),
            now,
        );
        assert_eq!(quota.error, None);
        assert_eq!(quota.windows[0].used, Reading::Limited);
        assert_eq!(
            quota.windows[0].resets_at,
            Some(time("2026-12-01T18:52:00Z"))
        );
        assert!(
            quota.windows[0]
                .label("codex", now)
                .starts_with("exhausted until")
        );
        Ok(())
    }

    #[test]
    fn codex_rollout_tail_finds_recent_rates_and_falls_back_to_older_rates() -> Result<()> {
        use std::io::Write;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-test.jsonl");
        let event = |used| json!({"payload":{"rate_limits":{"primary":{"used_percent":used}}}});
        let notes = json!({"note": "x".repeat(ROLLOUT_TAIL_BYTES as usize + 1)});
        fs::write(&path, format!("{}\n{notes}\n", event(12)))?;
        let now = Utc::now();
        let sessions = [dir.path().to_owned()];
        let used = || read_codex_sessions(&sessions, now).windows[0].used;
        assert_eq!(used(), Reading::Exact(12.0));

        let mut file = fs::OpenOptions::new().append(true).open(&path)?;
        writeln!(file, "{}", event(34))?;
        writeln!(file, "{{invalid json")?;
        write!(file, "{}", event(56))?;
        assert_eq!(used(), Reading::Exact(56.0));
        Ok(())
    }
}
