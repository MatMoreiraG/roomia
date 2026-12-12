//! What the Cursor and Devin readers share: a small per-agent cache of the last reading and the
//! refresh rules (interval, retry after a failure, `--force`). Reading is cache-only, like agy:
//! only a refresh runs the CLI.

use std::path::Path;

use anyhow::{Result, anyhow};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::{Quota, Reading, Window};
use crate::state::{edit_json, read_json};

/// After a failed read the CLI is not run again before this, unless forced.
pub(super) const RETRY_INTERVAL: TimeDelta = TimeDelta::minutes(10);

/// One window as the CLI printed it, with the reset already an absolute time.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct UsageWindow {
    pub name: String,
    /// Percent used, 0 to 100.
    pub used: f32,
    pub resets_at: Option<DateTime<Utc>>,
}

/// A parsed usage screen and when it was read.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Usage {
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    pub read_at: DateTime<Utc>,
}

/// What differs between the two agents.
pub(super) struct Spec {
    /// Cache file name under the roomia cache directory.
    pub file: &'static str,
    /// A reading older than this is read again.
    pub interval: TimeDelta,
    /// Shown in errors: `Cursor`, `Devin`.
    pub label: &'static str,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Cache {
    plan: Option<String>,
    windows: Vec<Saved>,
    read_at: Option<DateTime<Utc>>,
    last_attempt: Option<DateTime<Utc>>,
    error: Option<String>,
    /// A refused call said the usage limit was hit: the quota reads limited until this moment or
    /// the next reading.
    limited_until: Option<DateTime<Utc>>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Saved {
    name: String,
    used: f32,
    resets_at: Option<DateTime<Utc>>,
}

impl Cache {
    fn is_due(&self, now: DateTime<Utc>, interval: TimeDelta) -> bool {
        let Some(read_at) = self.read_at else {
            return true;
        };
        read_at > now
            || now - read_at >= interval
            || self
                .windows
                .iter()
                .any(|window| window.resets_at.is_some_and(|reset| reset <= now))
    }

    /// An attempt since the last good reading that is still within the retry interval.
    fn recently_failed(&self, now: DateTime<Utc>) -> bool {
        self.last_attempt.is_some_and(|attempt| {
            now - attempt < RETRY_INTERVAL && self.read_at.is_none_or(|read| attempt > read)
        })
    }
}

/// Run `read` when the cache is due (or `force`) and save its result. The CLI runs outside the
/// cache lock; the claim is the attempt time. A failure is saved and shown by [`status`] and also
/// returned.
pub(super) fn refresh(
    cache: &Path,
    spec: &Spec,
    now: DateTime<Utc>,
    force: bool,
    read: impl FnOnce() -> Result<Usage>,
) -> Result<()> {
    let path = cache.join(spec.file);
    let claimed = edit_json(&path, |state: &mut Cache| {
        if !force && (!state.is_due(now, spec.interval) || state.recently_failed(now)) {
            return Ok(false);
        }
        state.last_attempt = Some(now);
        Ok(true)
    })?;
    if !claimed {
        return Ok(());
    }
    let result = read();
    let outcome = match &result {
        Ok(_) => Ok(()),
        Err(error) => Err(anyhow!("{error:#}")),
    };
    edit_json(&path, |state: &mut Cache| {
        if state.last_attempt != Some(now) {
            return Ok(());
        }
        match result {
            Ok(usage) => {
                state.plan = usage.plan;
                state.windows = usage
                    .windows
                    .into_iter()
                    .map(|window| Saved {
                        name: window.name,
                        used: window.used,
                        resets_at: window.resets_at,
                    })
                    .collect();
                state.read_at = Some(usage.read_at);
                state.error = None;
                state.limited_until = None;
            }
            Err(error) => state.error = Some(format!("{error:#}")),
        }
        Ok(())
    })?;
    outcome
}

/// Saves that a call was refused for the usage limit: the quota reads limited until the saved
/// reset (the soonest one still ahead), or for [`RETRY_INTERVAL`] when no reset is known. The next
/// reading replaces it.
pub(super) fn record_limit(cache: &Path, spec: &Spec, now: DateTime<Utc>) -> Result<()> {
    edit_json(&cache.join(spec.file), |state: &mut Cache| {
        state.limited_until = Some(
            state
                .windows
                .iter()
                .filter_map(|window| window.resets_at)
                .filter(|reset| *reset > now)
                .min()
                .unwrap_or(now + RETRY_INTERVAL),
        );
        Ok(())
    })
}

/// The saved reading as a quota. With nothing saved it is `unknown` (the agent's old fixed
/// quota), carrying the last refresh error when there is one: never a number that was not read.
/// A window past its reset shows 0 until the next refresh, like Claude and Codex. A recorded
/// limit hit shows every window limited until it ends.
pub(super) fn status(cache: &Path, spec: &Spec, unknown: Quota, now: DateTime<Utc>) -> Quota {
    let state: Cache = read_json(&cache.join(spec.file)).unwrap_or_default();
    let limited = state.limited_until.is_some_and(|until| until > now);
    if state.windows.is_empty() {
        let mut quota = unknown;
        if let Some(error) = state.error {
            quota.error = Some(format!("{} quota unknown: {error}", spec.label));
        }
        if limited {
            for window in &mut quota.windows {
                window.used = Reading::Limited;
            }
        }
        return quota;
    }
    Quota {
        windows: state
            .windows
            .into_iter()
            .map(|window| Window {
                name: window.name,
                used: if limited {
                    Reading::Limited
                } else if window.resets_at.is_some_and(|reset| reset <= now) {
                    Reading::Exact(0.0)
                } else {
                    Reading::Exact(window.used)
                },
                resets_at: window.resets_at,
                read_at: state.read_at,
                credits: None,
            })
            .collect(),
        plan: state.plan,
        error: state
            .error
            .map(|error| format!("{} quota not refreshed: {error}", spec.label)),
        ..unknown
    }
}

/// The text without terminal escapes: CSI sequences (colours, cursor moves), OSC strings (titles,
/// ended by BEL or ESC \), other two-byte escapes and stray control characters other than
/// newline, carriage return and tab.
pub(super) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                // Charset selection takes one more byte.
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                }
                _ => {}
            },
            '\n' | '\r' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const SPEC: Spec = Spec {
        file: "test-usage.json",
        interval: TimeDelta::minutes(5),
        label: "Test",
    };

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn unknown() -> Quota {
        Quota {
            agent: "test".into(),
            windows: vec![Window {
                name: "Usage".into(),
                used: Reading::Unknown,
                resets_at: None,
                read_at: None,
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: Some("never read".into()),
        }
    }

    fn usage(at: DateTime<Utc>, used: f32) -> Usage {
        Usage {
            plan: Some("Free".into()),
            windows: vec![UsageWindow {
                name: "Usage".into(),
                used,
                resets_at: Some(at + TimeDelta::days(3)),
            }],
            read_at: at,
        }
    }

    #[test]
    fn escapes_are_stripped_and_text_kept() {
        assert_eq!(
            strip_ansi("\u{1b}[1;32mDaily\u{1b}[0m  \u{1b}[38;5;240m██░░\u{1b}[0m 6% used\u{1b}[K"),
            "Daily  ██░░ 6% used"
        );
        assert_eq!(
            strip_ansi("\u{1b}]0;devin\u{7}a\u{1b}]8;;x\u{1b}\\b\u{1b}(Bc\u{8}"),
            "abc"
        );
        assert_eq!(strip_ansi("one\r\ntwo\tthree"), "one\r\ntwo\tthree");
    }

    #[test]
    fn nothing_saved_is_the_unknown_quota() {
        let dir = tempfile::tempdir().unwrap();
        let quota = status(dir.path(), &SPEC, unknown(), time("2026-12-06T10:00:00Z"));
        assert_eq!(quota, unknown());
    }

    #[test]
    fn a_saved_reading_is_exact_and_dated() {
        let dir = tempfile::tempdir().unwrap();
        let now = time("2026-12-06T10:00:00Z");
        refresh(dir.path(), &SPEC, now, false, || Ok(usage(now, 40.0))).unwrap();
        let quota = status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(quota.windows[0].used, Reading::Exact(40.0));
        assert_eq!(quota.windows[0].read_at, Some(now));
        assert_eq!(quota.plan.as_deref(), Some("Free"));
        assert_eq!(quota.error, None);
        // Past the reset the window counts as fresh.
        let later = status(
            dir.path(),
            &SPEC,
            unknown(),
            now + TimeDelta::days(3) + TimeDelta::minutes(1),
        );
        assert_eq!(later.windows[0].used, Reading::Exact(0.0));
    }

    #[test]
    fn the_interval_and_force_decide_whether_the_cli_runs() {
        let dir = tempfile::tempdir().unwrap();
        let now = time("2026-12-06T10:00:00Z");
        let runs = Cell::new(0);
        let run = |at: DateTime<Utc>, force: bool| {
            refresh(dir.path(), &SPEC, at, force, || {
                runs.set(runs.get() + 1);
                Ok(usage(at, 10.0))
            })
            .unwrap();
        };
        run(now, false);
        run(now + TimeDelta::minutes(4), false);
        assert_eq!(runs.get(), 1);
        run(now + TimeDelta::minutes(4), true);
        assert_eq!(runs.get(), 2);
        run(now + TimeDelta::minutes(10), false);
        assert_eq!(runs.get(), 3);
    }

    #[test]
    fn a_failure_is_shown_kept_and_retried_later() {
        let dir = tempfile::tempdir().unwrap();
        let now = time("2026-12-06T10:00:00Z");
        let error = refresh(dir.path(), &SPEC, now, false, || Err(anyhow!("no screen")))
            .unwrap_err()
            .to_string();
        assert_eq!(error, "no screen");
        let quota = status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(quota.windows[0].used, Reading::Unknown);
        assert_eq!(
            quota.error.as_deref(),
            Some("Test quota unknown: no screen")
        );
        // Not run again within the retry interval, run again after it or when forced.
        let called = Cell::new(false);
        let again = |at: DateTime<Utc>, force: bool| {
            called.set(false);
            let _ = refresh(dir.path(), &SPEC, at, force, || {
                called.set(true);
                Ok(usage(at, 5.0))
            });
            called.get()
        };
        assert!(!again(now + TimeDelta::minutes(9), false));
        assert!(again(now + TimeDelta::minutes(9), true));
        let ok = status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(ok.windows[0].used, Reading::Exact(5.0));
        assert_eq!(ok.error, None);
    }

    #[test]
    fn a_failed_refresh_keeps_the_last_good_reading_with_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let now = time("2026-12-06T10:00:00Z");
        refresh(dir.path(), &SPEC, now, false, || Ok(usage(now, 40.0))).unwrap();
        let later = now + TimeDelta::minutes(6);
        refresh(dir.path(), &SPEC, later, false, || Err(anyhow!("offline"))).unwrap_err();
        let quota = status(dir.path(), &SPEC, unknown(), later);
        assert_eq!(quota.windows[0].used, Reading::Exact(40.0));
        assert_eq!(
            quota.error.as_deref(),
            Some("Test quota not refreshed: offline")
        );
    }

    #[test]
    fn a_recorded_limit_reads_limited_until_the_reset_or_the_next_reading() {
        let dir = tempfile::tempdir().unwrap();
        let now = time("2026-12-06T10:00:00Z");
        refresh(dir.path(), &SPEC, now, false, || Ok(usage(now, 40.0))).unwrap();
        let hit = now + TimeDelta::minutes(1);
        record_limit(dir.path(), &SPEC, hit).unwrap();
        let limited = status(dir.path(), &SPEC, unknown(), hit);
        assert_eq!(limited.windows[0].used, Reading::Limited);
        assert!(limited.check_limited().is_err());
        // The hit lasts until the saved reset, then the window counts as fresh again.
        let after = now + TimeDelta::days(3) + TimeDelta::minutes(1);
        assert_eq!(
            status(dir.path(), &SPEC, unknown(), after).windows[0].used,
            Reading::Exact(0.0)
        );
        // A new reading replaces the hit.
        refresh(dir.path(), &SPEC, hit, true, || Ok(usage(hit, 40.0))).unwrap();
        assert_eq!(
            status(dir.path(), &SPEC, unknown(), hit).windows[0].used,
            Reading::Exact(40.0)
        );
    }

    #[test]
    fn a_limit_with_no_reading_still_reads_limited_for_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let now = time("2026-12-06T10:00:00Z");
        record_limit(dir.path(), &SPEC, now).unwrap();
        let limited = status(dir.path(), &SPEC, unknown(), now);
        assert_eq!(limited.windows[0].used, Reading::Limited);
        let later = status(dir.path(), &SPEC, unknown(), now + RETRY_INTERVAL);
        assert_eq!(later.windows[0].used, Reading::Unknown);
    }
}
