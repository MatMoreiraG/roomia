//! The previous run's crash, read back from the evidence `crash.rs` leaves in the state folder
//! (`docs/crash-report.md`). The app shows this on its first screen after a run that did not exit
//! cleanly. Everything here is pure: it only reads the folder, so it is easy to test.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use roomia_core::crash_reports::report_files;
use serde_json::Value;

/// The most events the notice keeps.
pub const EVENTS_SHOWN: usize = 3;

/// How the previous run stopped without a clean exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The panic hook wrote a report.
    Panic,
    /// A fatal signal handler wrote a report.
    Signal,
    /// The UI thread stopped drawing before the end.
    Hang,
    /// No panic and no signal: a kill, a power loss or an exit without a clean shutdown.
    Killed,
}

impl Kind {
    /// A short label in plain words.
    pub fn label(self) -> &'static str {
        match self {
            Self::Panic => "a crash",
            Self::Signal => "a fatal signal",
            Self::Hang => "a hang",
            Self::Killed => "a kill",
        }
    }
}

/// What the first screen shows about the previous run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastCrash {
    /// The last sign of life the evidence records.
    pub when: Option<DateTime<Utc>>,
    pub kind: Kind,
    /// One plain sentence about why the run ended; no paths and no personal names.
    pub cause: String,
    /// The last events before the end that say something about it, in plain words, oldest first,
    /// at most [`EVENTS_SHOWN`].
    pub events: Vec<String>,
}

impl LastCrash {
    /// The recorded time in the user's own zone, for the notice.
    pub fn when_text(&self) -> String {
        match self.when {
            Some(when) => when
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            None => "an unknown time".to_owned(),
        }
    }
}

/// Reads the state folder crash.rs writes to (`app-run.json` and `crashes/`). `None` when the
/// previous run removed its marker, which is what a clean exit does.
pub fn read(dir: &Path) -> Option<LastCrash> {
    read_with(dir, |pid| {
        pid != std::process::id() && Path::new("/proc").join(pid.to_string()).exists()
    })
}

/// [`read`] with the liveness check given, so tests need no `/proc`.
fn read_with(dir: &Path, alive: impl Fn(u32) -> bool) -> Option<LastCrash> {
    let marker: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("app-run.json")).ok()?).ok()?;
    let pid = marker
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());
    // A marker with a live pid belongs to a run still going, not to a crash.
    if pid.is_some_and(&alive) {
        return None;
    }
    let started = marker
        .get("started")
        .and_then(Value::as_str)
        .and_then(parse_time);
    let crashes = dir.join("crashes");

    // A panic is the most specific evidence and may also have written an exit report, so it
    // wins; only a report from this run (after its start) counts.
    if let Some((path, text)) = newest_since(&crashes, "-panic.md", started) {
        return Some(LastCrash {
            when: report_time(&text).or_else(|| file_time(&path)),
            kind: Kind::Panic,
            cause: panic_cause(&text),
            events: last_events(&text),
        });
    }
    // A fatal signal records its own report; the marker names the file.
    if let Some((path, text)) = marker_report(&marker, "signal_report") {
        // A request to stop (a logout, `kill`, a closed terminal) is not a crash.
        if asked_to_stop(&text) {
            return None;
        }
        return Some(LastCrash {
            when: report_time(&text).or_else(|| file_time(&path)),
            kind: Kind::Signal,
            cause: signal_cause(&text),
            events: last_events(&text),
        });
    }
    // The exit hook ran without a clean finish: backtrace only, no cause worth showing.
    if let Some((path, text)) = marker_report(&marker, "exit_report") {
        return Some(LastCrash {
            when: report_time(&text).or_else(|| file_time(&path)),
            kind: Kind::Killed,
            cause: "The app closed without finishing its shutdown.".to_owned(),
            events: last_events(&text),
        });
    }
    // Otherwise the report the current start wrote for the marker left behind.
    if let Some((path, text)) = newest(&crashes, "-stale.md") {
        let hung = text.contains("had not rendered or ticked");
        return Some(LastCrash {
            when: report_time(&text).or_else(|| file_time(&path)),
            kind: if hung { Kind::Hang } else { Kind::Killed },
            cause: if hung {
                hang_cause(&text)
            } else {
                killed_cause(&text)
            },
            events: last_events(&text),
        });
    }
    None
}

/// Whether a signal report is about a normal termination signal. SIGQUIT is not one: its
/// default action dumps core.
fn asked_to_stop(text: &str) -> bool {
    field(text, "Signal").is_some_and(|signal| {
        matches!(
            signal.split_whitespace().next(),
            Some("SIGTERM" | "SIGINT" | "SIGHUP")
        )
    })
}

/// The report file the marker names, when it exists and has content.
fn marker_report(marker: &Value, key: &str) -> Option<(PathBuf, String)> {
    let path = PathBuf::from(marker.get(key)?.as_str()?);
    let text = std::fs::read_to_string(&path).ok()?;
    (!text.trim().is_empty()).then_some((path, text))
}

/// The newest `*.SUFFIX` written at or after `since`, with its text.
fn newest_since(
    dir: &Path,
    suffix: &str,
    since: Option<DateTime<Utc>>,
) -> Option<(PathBuf, String)> {
    let since = since?;
    report_files(dir, suffix)
        .into_iter()
        .rev()
        .find(|(_, time)| DateTime::<Utc>::from(*time) >= since)
        .and_then(|(path, _)| read_text(path))
}

/// The newest `*.SUFFIX`, with its text.
fn newest(dir: &Path, suffix: &str) -> Option<(PathBuf, String)> {
    report_files(dir, suffix)
        .pop()
        .and_then(|(path, _)| read_text(path))
}

fn read_text(path: PathBuf) -> Option<(PathBuf, String)> {
    let text = std::fs::read_to_string(&path).ok()?;
    Some((path, text))
}

fn file_time(path: &Path) -> Option<DateTime<Utc>> {
    Some(DateTime::<Utc>::from(
        std::fs::metadata(path).ok()?.modified().ok()?,
    ))
}

/// The report's own time: a `When` field, the last heartbeat, a Unix time or `When found`.
fn report_time(text: &str) -> Option<DateTime<Utc>> {
    if let Some(when) = field(text, "When").and_then(|value| parse_time(&value)) {
        return Some(when);
    }
    if let Some(beat) = field(text, "Last heartbeat") {
        let stamp = beat.split(" (").next().unwrap_or(beat.as_str());
        if let Some(when) = parse_time(stamp) {
            return Some(when);
        }
    }
    if let Some(seconds) = field(text, "Unix time").and_then(|value| value.parse::<i64>().ok()) {
        return DateTime::from_timestamp(seconds, 0);
    }
    field(text, "When found").and_then(|value| parse_time(&value))
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// The value of a `- Key: value` report line.
fn field(text: &str, key: &str) -> Option<String> {
    let prefix = format!("- {key}: ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn panic_cause(text: &str) -> String {
    match field(text, "Message") {
        Some(message) => format!("The app hit a bug and stopped: {}", plain(&message)),
        None => "The app hit a bug and stopped.".to_owned(),
    }
}

fn signal_cause(text: &str) -> String {
    match field(text, "Signal") {
        Some(signal) => format!("The app was stopped by a fatal signal, {signal}."),
        None => "The app was stopped by a fatal signal.".to_owned(),
    }
}

fn hang_cause(text: &str) -> String {
    let seconds = text
        .lines()
        .find_map(|line| line.split("had not rendered or ticked for ").nth(1))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse::<i64>().ok());
    match seconds {
        Some(seconds) => format!("The app stopped responding for {seconds} s and was closed."),
        None => "The app stopped responding and was closed.".to_owned(),
    }
}

fn killed_cause(text: &str) -> String {
    if let Some(line) = field(text, "likely_cause") {
        return format!(
            "The app was killed, most likely by a GPU out-of-memory or driver error: {}",
            plain(&line)
        );
    }
    if text.contains("booted again") {
        "The machine restarted or lost power before the app closed.".to_owned()
    } else {
        "The app was killed or lost power before it could close.".to_owned()
    }
}

/// A cause sentence without paths: a token with `/` keeps only its last component when that
/// looks like a file name, and a long message is cut.
fn plain(text: &str) -> String {
    let joined = text
        .split_whitespace()
        .filter_map(|word| {
            if !word.contains('/') {
                return Some(word);
            }
            // Keep a file name; drop a bare directory, which could be a user name.
            let name = word.rsplit('/').next().unwrap_or("");
            name.contains('.').then_some(name)
        })
        .collect::<Vec<_>>()
        .join(" ");
    if joined.chars().count() > 160 {
        let cut: String = joined.chars().take(157).collect();
        format!("{cut}...")
    } else {
        joined
    }
}

/// The last events of a report that say something, oldest first, at most [`EVENTS_SHOWN`].
fn last_events(text: &str) -> Vec<String> {
    let mut events = markdown_events(text);
    if events.is_empty() {
        events = json_events(text);
    }
    let mut events: Vec<String> = events.iter().filter_map(|event| worded(event)).collect();
    let skip = events.len().saturating_sub(EVENTS_SHOWN);
    events.split_off(skip)
}

/// An event of `crash.rs` in words for a person; `None` for one that says nothing about a crash,
/// such as focus or window size changes, and for any not listed here.
fn worded(event: &str) -> Option<String> {
    let text = match event {
        "room reload" => "The room was reloaded",
        "merge queue refresh" => "The merge queue was refreshed",
        "job finished" => "A job finished",
        "theme changed" | "theme and fonts changed" => "The theme changed",
        "system wake" => "The computer woke from sleep",
        "AC plugged in" => "The power cable was plugged in",
        "AC unplugged" => "The power cable was unplugged",
        _ if event.starts_with("display ") && event.ends_with(" added") => "A screen was connected",
        _ if event.starts_with("display ") && event.ends_with(" removed") => {
            "A screen was disconnected"
        }
        _ => {
            let ms = event
                .strip_prefix("frame stall ")?
                .strip_suffix(" ms")?
                .parse::<f64>()
                .ok()?;
            return Some(format!("The window froze for {:.0} s", ms / 1000.0));
        }
    };
    Some(text.to_owned())
}

/// The `- +N ms: text` lines under a `## Last … events` heading.
fn markdown_events(text: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("## ") {
            inside = trimmed.starts_with("## Last") && trimmed.contains("events");
            continue;
        }
        if inside && let Some(event) = trimmed.strip_prefix("- ") {
            events.push(clean_event(event));
        }
    }
    events
}

/// The `events` array of a JSON heartbeat block (a signal report's copy).
fn json_events(text: &str) -> Vec<String> {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.trim() != "```json" {
            continue;
        }
        let mut block = String::new();
        for line in lines.by_ref() {
            if line.trim() == "```" {
                break;
            }
            block.push_str(line);
            block.push('\n');
        }
        if let Ok(value) = serde_json::from_str::<Value>(&block)
            && let Some(events) = value.get("events").and_then(Value::as_array)
        {
            return events
                .iter()
                .filter_map(Value::as_str)
                .map(clean_event)
                .collect();
        }
    }
    Vec::new()
}

/// Drops the `+N ms: ` prefix an event carries.
fn clean_event(event: &str) -> String {
    event
        .strip_prefix('+')
        .and_then(|rest| rest.split_once(" ms: "))
        .map_or(event, |(_, text)| text)
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn marker(dir: &Path, pid: u32) {
        let started = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let run = serde_json::json!({
            "pid": pid,
            "started": started,
            "version": "0.1",
            "boot_id": "b",
            "signal_report": dir.join("crashes/20261213-100000-000-signal.md").to_string_lossy(),
            "exit_report": dir.join("crashes/20261213-100000-000-exit.md").to_string_lossy(),
        });
        fs::write(dir.join("app-run.json"), run.to_string()).unwrap();
    }

    fn report(dir: &Path, name: &str, text: &str) {
        let crashes = dir.join("crashes");
        fs::create_dir_all(&crashes).unwrap();
        fs::write(crashes.join(name), text).unwrap();
    }

    fn dead(dir: &Path) -> Option<LastCrash> {
        read_with(dir, |_| false)
    }

    #[test]
    fn a_clean_run_shows_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // An old report on disk does not count: without a run marker the run was clean.
        report(dir.path(), "20260101-000000-000-panic.md", "old");
        assert_eq!(dead(dir.path()), None);
    }

    #[test]
    fn a_panic_is_reported_with_its_last_events() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), 4242);
        report(
            dir.path(),
            "20261213-100000-000-panic.md",
            "# roomia-app crash report: panic\n\n\
             - When: 2026-12-13T10:00:00+00:00\n\
             - Message: index out of bounds in /home/mat/roomia/src/foo.rs\n\n\
             ## Last 40 events\n\n\
             - +1 ms: start\n\
             - +2 ms: room reload\n\
             - +3 ms: window created\n\
             - +4 ms: job finished\n",
        );
        let crash = dead(dir.path()).unwrap();
        assert_eq!(crash.kind, Kind::Panic);
        assert!(
            crash.cause.contains("index out of bounds"),
            "{}",
            crash.cause
        );
        assert!(!crash.cause.contains('/'), "{}", crash.cause);
        assert!(!crash.cause.contains("home"), "{}", crash.cause);
        assert_eq!(crash.events, ["The room was reloaded", "A job finished"]);
        assert_eq!(crash.when, parse_time("2026-12-13T10:00:00+00:00"));
    }

    #[test]
    fn a_hang_is_reported_with_its_seconds() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), 4242);
        report(
            dir.path(),
            "20261213-100500-000-stale.md",
            "# roomia-app crash report: previous run ended without a clean exit\n\n\
             - Last heartbeat: 2026-12-13T10:05:00+00:00 (0 s before this report)\n\n\
             ## Likely cause\n\n\
             - No signal, panic or exit report: the process got SIGKILL or called _exit.\n\
             - The UI thread had not rendered or ticked for 45 s at the last heartbeat: it was hung or blocked.\n\n\
             ## Last 40 events (from the last heartbeat)\n\n\
             - +10 ms: start\n\
             - +20 ms: room reload\n\
             - +30 ms: window focus lost\n",
        );
        let crash = dead(dir.path()).unwrap();
        assert_eq!(crash.kind, Kind::Hang);
        assert!(crash.cause.contains("45 s"), "{}", crash.cause);
        assert_eq!(crash.events, ["The room was reloaded"]);
        assert_eq!(crash.when, parse_time("2026-12-13T10:05:00+00:00"));
    }

    #[test]
    fn a_kill_without_a_panic_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), 4242);
        report(
            dir.path(),
            "20261213-100500-000-stale.md",
            "# roomia-app crash report: previous run ended without a clean exit\n\n\
             - Last heartbeat: 2026-12-13T10:05:00+00:00 (0 s before this report)\n\n\
             ## Likely cause\n\n\
             - No signal, panic or exit report: the process got SIGKILL (OOM killer, kill -9, a session or compositor teardown) or called _exit.\n\n\
             ## Last heartbeat\n\n\
             - Last event: room reload\n",
        );
        let crash = dead(dir.path()).unwrap();
        assert_eq!(crash.kind, Kind::Killed);
        assert!(crash.cause.contains("killed"), "{}", crash.cause);
        assert!(crash.events.is_empty());
    }

    #[test]
    fn a_fatal_signal_is_reported_from_its_own_report() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), 4242);
        report(
            dir.path(),
            "20261213-100000-000-signal.md",
            "# roomia-app crash report: fatal signal\n\n\
             - Signal: SIGSEGV (11)\n\
             - Unix time: 1765620000\n\n\
             ## Last heartbeat\n\n\
             ```json\n\
             {\"events\": [\"+1 ms: start\", \"+2 ms: room reload\"]}\n\
             ```\n",
        );
        let crash = dead(dir.path()).unwrap();
        assert_eq!(crash.kind, Kind::Signal);
        assert!(crash.cause.contains("SIGSEGV"), "{}", crash.cause);
        assert_eq!(crash.events, ["The room was reloaded"]);
    }

    #[test]
    fn a_termination_signal_is_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), 4242);
        report(
            dir.path(),
            "20261213-100000-000-signal.md",
            "# roomia-app crash report: stopped by a signal\n\n- Signal: SIGTERM (15)\n",
        );
        // The stale report the next start writes for the same run does not bring it back.
        report(dir.path(), "20261213-100500-000-stale.md", "stale");
        assert_eq!(dead(dir.path()), None);
    }

    #[test]
    fn a_live_pid_is_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        marker(dir.path(), 4242);
        assert_eq!(read_with(dir.path(), |_| true), None);
    }

    #[test]
    fn events_are_worded_and_window_noise_is_left_out() {
        assert_eq!(worded("window focus lost"), None);
        assert_eq!(worded("window resized to 800x600"), None);
        assert_eq!(
            worded("frame stall 2400 ms").as_deref(),
            Some("The window froze for 2 s")
        );
        assert_eq!(
            worded("display 3 removed").as_deref(),
            Some("A screen was disconnected")
        );
    }

    #[test]
    fn a_cause_keeps_a_file_name_but_drops_a_bare_directory() {
        assert_eq!(
            plain("open /home/mat/roomia/src/foo.rs failed"),
            "open foo.rs failed"
        );
        assert_eq!(plain("at /home/mat"), "at");
    }
}
