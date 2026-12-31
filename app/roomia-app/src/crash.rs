//! Crash evidence at near-zero cost: a panic hook, a run marker, a heartbeat, a rotated log,
//! signal handlers, an exit hook and a waiting parent, all under `$XDG_STATE_HOME/roomia`
//! (default `~/.local/state/roomia`, or `%LOCALAPPDATA%\roomia\state` on Windows without
//! `HOME`). See `docs/crash-report.md` for the report format. The heartbeat also reads the crash
//! folder's free space; [`low_disk`] hands a low reading to the UI, which never touches the disk.
//!
//! Call [`supervise`] first in `main`, then [`init`] once after `gpu::prepare` (which must run
//! before any thread starts), and [`finish`] on clean exit. Other code calls [`event`],
//! [`set_room`], [`frame`], [`tick`] and [`watch_window`].

use std::{
    collections::VecDeque,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, TimeZone, Utc};
use gpui::{Context, DisplayEvent, Window};
use roomia_core::workspace;
use roomia_platform::crash as platform_crash;
use serde_json::Value;

use crate::state::{
    last_crash::{self, LastCrash},
    room::{JobState, RoomDetails},
};

const RSS_SAMPLES: usize = 60; // Five minutes at the normal heartbeat interval.
const RING_EVENTS: usize = 40;
const KEEP_CRASHES: usize = 20;
const LOG_LIMIT: u64 = 5 * 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(5);
/// A render that takes longer than this is recorded as a stall.
const FRAME_STALL_MS: f32 = 2000.0;
/// Resize events closer together than this are folded into one.
const RESIZE_EVERY: Duration = Duration::from_secs(1);
/// The UI counts as hung when it has neither rendered nor ticked for this long.
const UI_HUNG_S: i64 = 30;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_LINES: usize = 200;
const PROBE_BYTES: u64 = 16 * 1024 * 1024;
const KERNEL_WORDS: [&str; 8] = [
    "nvidia", "nvrm", "drm", "i915", "hyprland", "oom", "killed", "segfault",
];
const USER_WORDS: [&str; 3] = ["roomia-app", "oom", "killed"];
const NVIDIA_VENDOR: &str = "0x10de";

/// The last events, oldest first, each with milliseconds since start.
#[derive(Debug)]
pub struct Ring {
    cap: usize,
    items: VecDeque<Event>,
}

#[derive(Debug)]
struct Event {
    first: u64,
    last: u64,
    count: u64,
    text: String,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            items: VecDeque::with_capacity(cap),
        }
    }

    pub fn push(&mut self, at_ms: u64, text: &str) {
        if let Some(last) = self.items.back_mut()
            && last.text == text
        {
            last.last = at_ms;
            last.count += 1;
            return;
        }
        if self.items.len() == self.cap {
            self.items.pop_front();
        }
        self.items.push_back(Event {
            first: at_ms,
            last: at_ms,
            count: 1,
            text: text.to_owned(),
        });
    }

    pub fn last(&self) -> Option<&str> {
        self.items.back().map(|event| event.text.as_str())
    }

    pub fn snapshot(&self) -> Vec<String> {
        // Keep the " ms: " delimiter used by last_crash to recover the event name.
        self.items
            .iter()
            .map(|event| {
                let Event {
                    first,
                    last,
                    count,
                    text,
                } = event;
                if *count == 1 {
                    format!("+{first} ms: {text}")
                } else {
                    format!("+{first} ms ({count} times) through +{last} ms: {text}")
                }
            })
            .collect()
    }
}

/// Everything the Markdown report shows.
#[derive(Debug, Default)]
pub struct Report {
    pub title: String,
    pub message: String,
    pub location: String,
    pub thread: String,
    pub backtrace: String,
    pub step: String,
    pub version: String,
    pub uptime_s: u64,
    pub room: String,
    pub loadavg: String,
    pub rss_kib: Option<u64>,
    pub mem_available_kib: Option<u64>,
    /// `RLIMIT_RTTIME`, as `roomia_core::realtime::describe` writes it.
    pub realtime_limit: String,
    pub when: String,
    pub events: Vec<String>,
}

pub fn render(report: &Report) -> String {
    let kib = |value: Option<u64>| value.map_or("unknown".to_owned(), |v| format!("{v} KiB"));
    let mut out = format!("# roomia-app crash report: {}\n\n", report.title);
    out.push_str(&format!("- When: {}\n", report.when));
    out.push_str(&format!("- Message: {}\n", report.message));
    out.push_str(&format!("- Location: {}\n", report.location));
    out.push_str(&format!("- Thread: {}\n", report.thread));
    out.push_str(&format!("- App step: {}\n", report.step));
    out.push_str(&format!("- Version: {}\n", report.version));
    out.push_str(&format!("- Uptime: {} s\n", report.uptime_s));
    out.push_str(&format!("- Room: {}\n", report.room));
    out.push_str(&format!("- Load average: {}\n", report.loadavg));
    out.push_str(&format!("- RSS: {}\n", kib(report.rss_kib)));
    out.push_str(&format!(
        "- Memory available: {}\n",
        kib(report.mem_available_kib)
    ));
    out.push_str(&format!(
        "- Realtime CPU limit: {}\n",
        report.realtime_limit
    ));
    out.push_str("\n## Backtrace\n\n```\n");
    out.push_str(report.backtrace.trim_end());
    out.push_str("\n```\n");
    out.push_str(&format!("\n## Last {RING_EVENTS} events\n\n"));
    if report.events.is_empty() {
        out.push_str("(none)\n");
    }
    let skip = report.events.len().saturating_sub(RING_EVENTS);
    for text in &report.events[skip..] {
        out.push_str(&format!("- {text}\n"));
    }
    out
}

/// Keeps the `keep` newest `*.md` files (names start with a sortable timestamp).
pub fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    names.sort();
    let extra = names.len().saturating_sub(keep);
    for path in names.into_iter().take(extra) {
        let _ = fs::remove_file(path);
    }
}

/// Moves `path` to `path.1` (replacing it) once it holds `limit` bytes or more.
pub fn rotate(path: &Path, limit: u64) -> bool {
    let big = fs::metadata(path).is_ok_and(|m| m.len() >= limit);
    if big {
        let mut backup = path.as_os_str().to_owned();
        backup.push(".1");
        let _ = fs::rename(path, backup);
    }
    big
}

/// The run marker's pid, if the file parses.
fn marker_pid(marker: &Value) -> Option<u32> {
    marker
        .get("pid")?
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
}

fn json_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// What the next start learns about a run that did not exit clean. The journal probe uses it.
#[derive(Debug, Clone)]
pub struct Stale {
    pub path: PathBuf,
    pub pid: Option<u32>,
    /// The last sign of life: the last heartbeat, else the run's start.
    pub since: Option<DateTime<Utc>>,
    /// The dead run's boot id, when it differs from the current one.
    pub other_boot: Option<String>,
}

/// What the evidence says about why a run died, one Markdown bullet per line.
pub fn verdict(
    signal_report: Option<&str>,
    exit_report: bool,
    rebooted: Option<bool>,
    ui_quiet_s: Option<i64>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(text) = signal_report {
        let signal = text
            .lines()
            .find_map(|l| l.strip_prefix("- Signal: "))
            .unwrap_or("a signal");
        let sender = text
            .lines()
            .find_map(|l| l.strip_prefix("- Sender: "))
            .map(|s| format!(", sender {s}"))
            .unwrap_or_default();
        lines.push(format!(
            "The run got {signal}{sender}; its signal report is below."
        ));
    } else if exit_report {
        lines.push(
            "The run called exit() without the clean shutdown path; the exit report has the backtrace."
                .to_owned(),
        );
    } else if rebooted == Some(true) {
        lines.push(
            "The machine booted again after the last heartbeat and no handler ran: a power loss, a hard hang or a forced reboot."
                .to_owned(),
        );
    } else {
        lines.push(
            "No signal, panic or exit report: the process got SIGKILL (OOM killer, kill -9, a session or compositor teardown) or called _exit."
                .to_owned(),
        );
    }
    if let Some(quiet) = ui_quiet_s.filter(|q| *q >= UI_HUNG_S) {
        lines.push(format!(
            "The UI thread had not rendered or ticked for {quiet} s at the last heartbeat: it was hung or blocked."
        ));
    }
    lines
}

/// Seconds between the last UI frame or tick and the heartbeat time.
fn ui_quiet_s(beat: &Value) -> Option<i64> {
    let time = parse_time(json_str(beat, "time")?)?;
    let last = ["last_frame", "last_tick"]
        .iter()
        .filter_map(|k| json_str(beat, k).and_then(parse_time))
        .max()?;
    Some((time - last).num_seconds())
}

/// The heartbeat as a Markdown list, then its events.
pub fn render_heartbeat(beat: &Value) -> String {
    let field = |key: &str| match beat.get(key) {
        None | Some(Value::Null) => "unknown".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "yes" } else { "no" }.to_owned(),
        Some(Value::Object(map)) if map.is_empty() => "none".to_owned(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| format!("{k} {}", v.as_str().unwrap_or("?")))
            .collect::<Vec<_>>()
            .join(", "),
        Some(other) => other.to_string(),
    };
    let mut out = String::new();
    for (label, key, unit) in [
        ("Time", "time", ""),
        ("Uptime", "uptime_s", " s"),
        ("RSS", "rss_kib", " KiB"),
        ("Free disk space", "disk_free_kib", " KiB"),
        ("CPU", "cpu_pct", " %"),
        ("Load average", "loadavg", ""),
        ("AC online", "ac", ""),
        ("Battery", "battery_pct", " %"),
        ("NVIDIA runtime_status", "nvidia", ""),
        ("Last UI frame", "last_frame", ""),
        ("Last UI tick", "last_tick", ""),
        ("Last event", "last_event", ""),
    ] {
        let value = field(key);
        let unit = if value == "unknown" { "" } else { unit };
        out.push_str(&format!("- {label}: {value}{unit}\n"));
    }
    if let Some(jobs) = beat.get("running_jobs").and_then(Value::as_array) {
        let ids = jobs
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| job_id(id))
            .collect::<Vec<_>>();
        let jobs = if ids.is_empty() {
            "none".to_owned()
        } else {
            ids.join(", ")
        };
        out.push_str(&format!("- Running jobs (selected room): {jobs}\n"));
    } else if beat.get("running_jobs").is_some() {
        out.push_str("- Running jobs (selected room): unknown\n");
    }
    if let Some(active) = beat.get("merge_active") {
        let state = match active.as_bool() {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        out.push_str(&format!("- Merge queue active: {state}\n"));
    }
    if let Some(history) = beat
        .get("rss_history")
        .and_then(Value::as_array)
        .filter(|h| !h.is_empty())
    {
        out.push_str("\n## RSS history by uptime\n\n");
        for sample in &history[history.len().saturating_sub(RSS_SAMPLES)..] {
            if let (Some(at), Some(rss)) = (sample[0].as_u64(), sample[1].as_u64()) {
                out.push_str(&format!("- +{at} s: {rss} KiB\n"));
            }
        }
    }
    if let Some(events) = beat.get("events").and_then(Value::as_array) {
        out.push_str(&format!(
            "\n## Last {RING_EVENTS} events (from the last heartbeat)\n\n"
        ));
        if events.is_empty() {
            out.push_str("(none)\n");
        }
        let skip = events.len().saturating_sub(RING_EVENTS);
        for event in &events[skip..] {
            out.push_str(&format!("- {}\n", event.as_str().unwrap_or("?")));
        }
    }
    out
}

/// Reads at most `limit` bytes of a text file.
fn read_capped(path: &Path, limit: u64) -> Option<String> {
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// If `marker` names a dead process, writes a crash file under `crashes` and returns what the
/// journal probe needs. The marker is left for the caller to overwrite.
pub fn check_stale_marker(
    marker: &Path,
    heartbeat: &Path,
    crashes: &Path,
    alive: impl Fn(u32) -> bool,
    now: DateTime<Local>,
    boot_now: Option<&str>,
) -> Option<Stale> {
    let text = fs::read_to_string(marker).ok()?;
    let run: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let pid = marker_pid(&run);
    if pid.is_some_and(&alive) {
        return None;
    }
    // Never copy a malformed heartbeat or attribute another run's work to this one.
    let beat: Option<Value> = fs::read_to_string(heartbeat)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(|beat| pid.is_some() && marker_pid(beat) == pid);
    let beat_time = beat
        .as_ref()
        .and_then(|b| json_str(b, "time"))
        .and_then(parse_time);
    let since = beat_time.or_else(|| json_str(&run, "started").and_then(parse_time));
    let boot_then = json_str(&run, "boot_id");
    let rebooted = boot_then.zip(boot_now).map(|(a, b)| a != b);
    let signal_text = json_str(&run, "signal_report")
        .map(Path::new)
        .and_then(|p| read_capped(p, 64 * 1024));
    let exit_path = json_str(&run, "exit_report").filter(|p| Path::new(p).exists());
    // Added by the waiting parent ([`supervise`]) once it saw the run die.
    let end_path = json_str(&run, "end_report");
    let ended = end_path
        .and_then(|p| read_capped(Path::new(p), 64 * 1024))
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.strip_prefix("- Ended: "))
                .map(str::to_owned)
        });

    let mut body =
        String::from("# roomia-app crash report: previous run ended without a clean exit\n\n");
    body.push_str(&format!("- When found: {}\n", now.to_rfc3339()));
    body.push_str(&format!(
        "- Run: pid {}, started {}, version {}\n",
        pid.map_or("unknown".to_owned(), |p| p.to_string()),
        json_str(&run, "started").unwrap_or("unknown"),
        json_str(&run, "version").unwrap_or("unknown"),
    ));
    body.push_str(&format!(
        "- Realtime CPU limit: {}\n",
        json_str(&run, "realtime_limit").unwrap_or("unknown")
    ));
    body.push_str(&match beat_time {
        Some(t) => format!(
            "- Last heartbeat: {} ({} s before this report)\n",
            t.to_rfc3339(),
            (now.with_timezone(&Utc) - t).num_seconds()
        ),
        None => "- Last heartbeat: none from this run\n".to_owned(),
    });
    body.push_str(match rebooted {
        Some(true) => "- Boot: the machine booted again since that run\n",
        Some(false) => "- Boot: same boot as now\n",
        None => "- Boot: unknown\n",
    });
    if let Some(path) = exit_path {
        body.push_str(&format!("- Exit report: {path}\n"));
    }
    if let Some((ended, path)) = ended.as_ref().zip(end_path) {
        body.push_str(&format!("- Ended: {ended}\n- End report: {path}\n"));
    }
    body.push_str("\n## Likely cause\n\n");
    let mut causes = verdict(
        signal_text.as_deref(),
        exit_path.is_some(),
        rebooted,
        beat.as_ref().and_then(ui_quiet_s),
    );
    // A known ending replaces the guess made when no handler left anything.
    if let Some(ended) = &ended
        && signal_text.is_none()
        && exit_path.is_none()
        && rebooted != Some(true)
        && let Some(first) = causes.first_mut()
    {
        *first = format!("No signal, panic or exit report. The run ended with {ended}.");
    }
    for line in causes {
        body.push_str(&format!("- {line}\n"));
    }
    body.push_str("\n## Last heartbeat\n\n");
    match &beat {
        Some(beat) => body.push_str(&render_heartbeat(beat)),
        None => body.push_str("(no valid heartbeat from this run)\n"),
    }
    if let Some(signal) = &signal_text {
        body.push_str("\n## Signal report of that run\n\n```markdown\n");
        body.push_str(signal.trim_end());
        body.push_str("\n```\n");
    }
    let _ = fs::create_dir_all(crashes);
    let path = crashes.join(format!("{}-stale.md", stamp(now)));
    fs::write(&path, body).ok()?;
    prune(crashes, KEEP_CRASHES);
    Some(Stale {
        path,
        pid,
        since,
        other_boot: boot_then
            .filter(|_| rebooted == Some(true))
            .map(str::to_owned),
    })
}

fn matches_probe_word(lower: &str, word: &str) -> bool {
    // "roomia-app" contains "oom". Only count the acronym as a separate
    // token, including in kernel labels like oom-kill and oom_reaper.
    if word == "oom" {
        lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|token| matches!(token, "oom" | "oomd"))
    } else {
        lower.contains(word)
    }
}

/// Lines that contain any of `words` (case-insensitive), at most `cap`, and how many matched.
pub fn filter_lines<'a>(text: &'a str, words: &[&str], cap: usize) -> (Vec<&'a str>, usize) {
    let mut kept = Vec::new();
    let mut total = 0;
    for line in text.lines() {
        let lower = line.to_lowercase();
        if words.is_empty() || words.iter().any(|w| matches_probe_word(&lower, w)) {
            total += 1;
            if kept.len() < cap {
                kept.push(line);
            }
        }
    }
    (kept, total)
}

/// Filtered journal sections appear only with evidence. Core dump probes also show failures.
pub fn render_probe(
    title: &str,
    command: &str,
    result: &Result<String, String>,
    words: &[&str],
    cap: usize,
) -> String {
    let mut out = format!("\n## {title}\n\n`{command}`");
    if !words.is_empty() {
        out.push_str(&format!(", lines with: {}", words.join(", ")));
    }
    out.push_str("\n\n");
    match result {
        Err(_) if !words.is_empty() => return String::new(),
        Err(problem) => out.push_str(&format!("{problem}\n")),
        Ok(text) => {
            let (lines, total) = filter_lines(text, words, cap);
            if lines.is_empty() {
                if !words.is_empty() {
                    return String::new();
                }
                out.push_str("(no matching lines)\n");
            } else {
                out.push_str("```\n");
                for line in &lines {
                    if words == USER_WORDS {
                        // User processes can log arbitrary message text. Keep only the
                        // short-iso timestamp and the fixed terms that matched.
                        if let Some(time) = line.split_whitespace().next().and_then(|time| {
                            DateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S%z").ok()
                        }) {
                            out.push_str(&format!("{} ", time.to_rfc3339()));
                        }
                        let lower = line.to_lowercase();
                        let matches = USER_WORDS
                            .into_iter()
                            .filter(|word| matches_probe_word(&lower, word))
                            .collect::<Vec<_>>();
                        out.push_str(&matches.join(", "));
                    } else {
                        out.push_str(line);
                    }
                    out.push('\n');
                }
                out.push_str("```\n");
                if total > lines.len() {
                    out.push_str(&format!(
                        "\n({} more lines cut at {cap})\n",
                        total - lines.len()
                    ));
                }
            }
        }
    }
    out
}

/// The first kernel log line that reports a GPU out-of-memory or an Xid, trimmed to 300 chars.
pub fn gpu_cause_line(log: &str) -> Option<String> {
    log.lines().map(str::trim).find_map(|line| {
        (is_gpu_oom(line) || line.contains("Xid")).then(|| line.chars().take(300).collect())
    })
}

/// Whether a kernel log line is the NVIDIA driver reporting that GPU memory ran out.
fn is_gpu_oom(line: &str) -> bool {
    line.contains("NVRM") && (line.contains("Out of memory") || line.contains("NV_ERR_NO_MEMORY"))
}

/// Whether an exit code from [`watch`] is a crash or a kill, not a clean end, a usual error or a
/// stop the user asked for: a panic (101), or 128 + SIGABRT, SIGBUS, SIGKILL or SIGSEGV.
fn crashed(code: i32) -> bool {
    matches!(code, 101 | 134 | 135 | 137 | 139)
}

/// The GPU out-of-memory line the kernel logged in the last minute of a run begun at `started`.
/// `None` also when the journal cannot be read.
fn recent_gpu_oom(started: DateTime<Utc>) -> Option<String> {
    let since = started.max(Utc::now() - chrono::Duration::seconds(60));
    let mut args = ["-k", "--no-pager", "-q", "--since"]
        .map(str::to_owned)
        .to_vec();
    args.push(format!("@{}", since.timestamp()));
    let log = run_capped("journalctl", &args, PROBE_TIMEOUT).ok()?;
    log.lines()
        .map(str::trim)
        .find(|line| is_gpu_oom(line))
        .map(|line| line.chars().take(300).collect())
}

/// Runs a command with a timeout and returns its stdout, or one line saying what went wrong.
pub(crate) fn run_capped(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<String, String> {
    let mut child = roomia_platform::programs::named(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("`{program}` could not start: {e}"))?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("`{program}` gave no output pipes"));
    };
    let read = |pipe: Box<dyn Read + Send>, limit: u64| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.take(limit).read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let out = read(Box::new(stdout), PROBE_BYTES);
    let err = read(Box::new(stderr), 4096);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!(
                    "`{program}` timed out after {} s",
                    timeout.as_secs()
                ));
            }
            Err(e) => break Err(format!("`{program}` could not be waited for: {e}")),
        }
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    let status = status?;
    if !status.success() {
        let why = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        return Err(format!("`{program}` failed ({status}): {why}"));
    }
    Ok(out)
}

/// Appends kernel log, user journal and core dump sections to the stale report. Slow; runs on
/// its own thread.
fn append_journal(stale: &Stale, now: DateTime<Utc>) {
    let mut out = String::new();
    if let Some(since) = stale.since {
        // The death came after the last heartbeat; lines just before it may be the cause.
        let from = since - chrono::Duration::from_std(HEARTBEAT).unwrap_or_default();
        let window = [
            "--since".to_owned(),
            format!("@{}", from.timestamp()),
            "--until".to_owned(),
            format!("@{}", now.timestamp() + 1),
        ];
        let mut kernel: Vec<String> = ["-k", "--no-pager", "-q", "-o", "short-iso"]
            .map(str::to_owned)
            .to_vec();
        if let Some(boot) = &stale.other_boot {
            kernel.extend(["-b".to_owned(), boot.clone()]);
        }
        kernel.extend(window.iter().cloned());
        // Only the 60 s before the last heartbeat can name the GPU cause.
        let mut gpu: Vec<String> = ["-k", "--no-pager", "-q"].map(str::to_owned).to_vec();
        if let Some(boot) = &stale.other_boot {
            gpu.extend(["-b".to_owned(), boot.clone()]);
        }
        gpu.extend([
            "--since".to_owned(),
            format!("@{}", since.timestamp() - 60),
            "--until".to_owned(),
            format!("@{}", since.timestamp() + 1),
        ]);
        if let Some(line) = run_capped("journalctl", &gpu, PROBE_TIMEOUT)
            .ok()
            .and_then(|log| gpu_cause_line(&log))
        {
            out.push_str(&format!("\n- likely_cause: {line}\n"));
        }
        let mut user: Vec<String> = ["--user", "--no-pager", "-q", "-o", "short-iso"]
            .map(str::to_owned)
            .to_vec();
        user.extend(window.iter().cloned());
        for (title, args, words) in [
            ("Kernel log", kernel, &KERNEL_WORDS[..]),
            ("User journal", user, &USER_WORDS[..]),
        ] {
            let result = run_capped("journalctl", &args, PROBE_TIMEOUT);
            out.push_str(&render_probe(
                title,
                &format!("journalctl {}", args.join(" ")),
                &result,
                words,
                PROBE_LINES,
            ));
        }
    }
    match stale.pid {
        None => out.push_str("\n## Core dumps\n\nNo pid in the run marker.\n"),
        Some(pid) => {
            let args = vec!["list".to_owned(), pid.to_string(), "--no-pager".to_owned()];
            let result = run_capped("coredumpctl", &args, PROBE_TIMEOUT);
            out.push_str(&render_probe(
                "Core dumps",
                &format!("coredumpctl {}", args.join(" ")),
                &result,
                &[],
                PROBE_LINES,
            ));
        }
    }
    if let Ok(mut file) = fs::OpenOptions::new().append(true).open(&stale.path) {
        let _ = file.write_all(out.as_bytes());
    }
}

fn stamp(now: DateTime<Local>) -> String {
    now.format("%Y%m%d-%H%M%S-%3f").to_string()
}

pub(crate) fn parse_statm_rss_kib(text: &str, page_bytes: u64) -> Option<u64> {
    let pages: u64 = text.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * page_bytes / 1024)
}

pub(crate) fn parse_mem_available_kib(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// (busy, total) jiffies from the first line of `/proc/stat`.
pub(crate) fn parse_cpu_times(text: &str) -> Option<(u64, u64)> {
    let mut fields = text.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let values: Vec<u64> = fields.map_while(|f| f.parse().ok()).collect();
    if values.len() < 4 {
        return None;
    }
    let total: u64 = values.iter().sum();
    // idle and iowait are the 4th and 5th values.
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    Some((total - idle, total))
}

/// CPU use in percent between two `/proc/stat` samples, one decimal.
pub(crate) fn cpu_pct(before: (u64, u64), after: (u64, u64)) -> Option<f64> {
    let busy = after.0.checked_sub(before.0)?;
    let total = after.1.checked_sub(before.1).filter(|t| *t > 0)?;
    Some((busy as f64 * 1000.0 / total as f64).round() / 10.0)
}

#[derive(Clone, Copy)]
struct ProcessCpuTimes {
    app: u64,
    children: u64,
}

fn parse_process_cpu_times(text: &str) -> Option<ProcessCpuTimes> {
    // The parenthesized command can contain spaces and closing parentheses.
    let mut fields = text.rsplit_once(')')?.1.split_whitespace();
    // After the command, field 3 (state) is first. Start at field 14 (utime).
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let cutime: u64 = fields.next()?.parse().ok()?;
    let cstime: u64 = fields.next()?.parse().ok()?;
    Some(ProcessCpuTimes {
        app: utime.checked_add(stime)?,
        children: cutime.checked_add(cstime)?,
    })
}

fn process_cpu_pct(before: u64, after: u64, interval_ticks: f64) -> Option<f64> {
    let ticks = after.checked_sub(before)?;
    (interval_ticks > 0.0).then(|| (ticks as f64 * 1000.0 / interval_ticks).round() / 10.0)
}

pub(crate) fn parse_rss_breakdown(text: &str) -> [Option<u64>; 3] {
    ["RssAnon:", "RssFile:", "RssShmem:"].map(|key| {
        let line = text.lines().find_map(|line| line.strip_prefix(key))?;
        let mut fields = line.split_whitespace();
        let value = fields.next()?.parse().ok()?;
        (fields.next()? == "kB").then_some(value)
    })
}

fn loadavg() -> String {
    platform_crash::load_average_text()
        .map(|t| t.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn rss_kib() -> Option<u64> {
    let statm = platform_crash::process_memory_text()?;
    parse_statm_rss_kib(&statm, platform_crash::page_bytes().ok()?)
}

fn mem_available_kib() -> Option<u64> {
    parse_mem_available_kib(&platform_crash::system_memory_text()?)
}

fn realtime_limit() -> String {
    roomia_core::realtime::describe(roomia_core::realtime::status())
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

/// Power and GPU files the heartbeat reads, found once. Reading `runtime_status` does not wake
/// a suspended card.
#[derive(Debug, Default)]
pub struct Sensors {
    /// `online` files of `Mains` supplies.
    pub mains: Vec<PathBuf>,
    /// `capacity` files of `Battery` supplies.
    pub batteries: Vec<PathBuf>,
    /// (PCI address, `power/runtime_status` file) of NVIDIA devices.
    pub nvidia: Vec<(String, PathBuf)>,
}

impl Sensors {
    pub fn find(power_supply: &Path, pci_devices: &Path) -> Self {
        let mut sensors = Self::default();
        let entries = |dir: &Path| -> Vec<PathBuf> {
            let mut list: Vec<PathBuf> = fs::read_dir(dir)
                .map(|e| e.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            list.sort();
            list
        };
        for supply in entries(power_supply) {
            match read_trim(&supply.join("type")).as_deref() {
                Some("Mains") => sensors.mains.push(supply.join("online")),
                Some("Battery") => sensors.batteries.push(supply.join("capacity")),
                _ => {}
            }
        }
        for device in entries(pci_devices) {
            if read_trim(&device.join("vendor")).as_deref() == Some(NVIDIA_VENDOR) {
                let name = device
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                sensors
                    .nvidia
                    .push((name, device.join("power/runtime_status")));
            }
        }
        sensors
    }

    /// Whether any mains supply is online; `None` without a mains supply.
    pub fn ac(&self) -> Option<bool> {
        let states: Vec<bool> = self
            .mains
            .iter()
            .filter_map(|p| read_trim(p))
            .map(|s| s == "1")
            .collect();
        (!states.is_empty()).then(|| states.contains(&true))
    }

    pub fn battery_pct(&self) -> Option<u64> {
        self.batteries
            .iter()
            .find_map(|p| read_trim(p)?.parse().ok())
    }

    pub fn nvidia_status(&self) -> Vec<(String, String)> {
        self.nvidia
            .iter()
            .map(|(name, path)| {
                (
                    name.clone(),
                    read_trim(path).unwrap_or_else(|| "unreadable".to_owned()),
                )
            })
            .collect()
    }
}

/// Events for what changed between two heartbeats' power and GPU readings.
pub fn power_changes(
    before: &(Option<bool>, Vec<(String, String)>),
    after: &(Option<bool>, Vec<(String, String)>),
) -> Vec<String> {
    let mut out = Vec::new();
    if let (Some(was), Some(now)) = (before.0, after.0)
        && was != now
    {
        out.push(if now { "AC plugged in" } else { "AC unplugged" }.to_owned());
    }
    for (name, status) in &after.1 {
        if let Some((_, old)) = before.1.iter().find(|(n, _)| n == name)
            && old != status
        {
            out.push(format!("nvidia {name} runtime_status {old} -> {status}"));
        }
    }
    out
}

// Job records contain prompts and conversation text. Only carry generated IDs across
// the boundary from the background room reader to the heartbeat.
fn job_id(id: &str) -> bool {
    id.len() == 5 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(crate) struct Activity {
    running_jobs: Vec<String>,
    merge_active: Option<bool>,
}

impl Activity {
    pub(crate) fn from_room(room: &RoomDetails) -> Arc<Self> {
        let merge = &room.merge;
        Arc::new(Self {
            running_jobs: room
                .jobs
                .iter()
                .filter(|job| job.state == JobState::Working && job_id(&job.id))
                .map(|job| job.id.clone())
                .collect(),
            merge_active: merge.error.is_none().then(|| {
                merge.head().is_some() || merge.testing_elsewhere > 0 || merge.batch_size > 0
            }),
        })
    }
}

pub(crate) fn set_activity(activity: Option<Arc<Activity>>) {
    if let Some(global) = GLOBAL.get()
        && let Ok(mut slot) = global.activity.lock()
    {
        *slot = activity;
    }
}

struct Global {
    activity: Mutex<Option<Arc<Activity>>>,
    dir: PathBuf,
    start: Instant,
    ring: Mutex<Ring>,
    room: Mutex<String>,
}

static GLOBAL: OnceLock<Global> = OnceLock::new();
/// Where the exit hook writes, set before install.
static EXIT_PATH: OnceLock<PathBuf> = OnceLock::new();
/// Set by [`finish`]; the exit hook stays quiet then.
static CLEAN: AtomicBool = AtomicBool::new(false);
/// The previous run's crash, read once at [`init`] before the run marker is replaced.
static LAST_CRASH: OnceLock<Option<LastCrash>> = OnceLock::new();
/// Unix milliseconds of the last UI render and the last UI poll tick; 0 for none yet.
static LAST_FRAME_MS: AtomicI64 = AtomicI64::new(0);
static LAST_TICK_MS: AtomicI64 = AtomicI64::new(0);
/// Free bytes at the last heartbeat when they were low, else [`DISK_NOT_LOW`].
static LOW_DISK_FREE: AtomicU64 = AtomicU64::new(DISK_NOT_LOW);
const DISK_NOT_LOW: u64 = u64::MAX;

pub(crate) use roomia_core::crash_reports::state_dir;

/// The free bytes on the crash folder's volume when the last heartbeat found them low. Never
/// blocks: it reads what the heartbeat thread stored.
pub fn low_disk() -> Option<u64> {
    let free = LOW_DISK_FREE.load(Ordering::Relaxed);
    (free != DISK_NOT_LOW).then_some(free)
}

/// The low-space notice: the last low reading and whether the user dismissed it.
#[derive(Debug, Default)]
pub struct LowDiskNotice {
    free: Option<u64>,
    dismissed: bool,
}

impl LowDiskNotice {
    /// Takes the newest [`low_disk`] reading; true when what is shown changed. A dismissal
    /// lasts until the space is no longer low.
    pub fn update(&mut self, low: Option<u64>) -> bool {
        let before = self.shown();
        self.free = low;
        self.dismissed &= low.is_some();
        self.shown() != before
    }

    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// The free space to show, as text; `None` while there is nothing to show.
    pub fn shown(&self) -> Option<String> {
        self.free
            .filter(|_| !self.dismissed)
            .map(workspace::human_bytes)
    }
}

/// Records what the app is doing. Cheap; never blocks (an event is dropped if the ring is busy).
pub fn event(text: &str) {
    if let Some(global) = GLOBAL.get()
        && let Ok(mut ring) = global.ring.try_lock()
    {
        ring.push(global.start.elapsed().as_millis() as u64, text);
    }
}

/// Records the selected room's path for the report.
pub fn set_room(path: &Path) {
    if let Some(global) = GLOBAL.get()
        && let Ok(mut room) = global.room.lock()
    {
        let selected = path.display().to_string();
        if *room != selected {
            set_activity(None);
            *room = selected;
        }
    }
}

/// Call at the end of each UI render with its cost; a render over 2 s is recorded as a stall.
pub fn frame(render_ms: f32) {
    LAST_FRAME_MS.store(Utc::now().timestamp_millis(), Ordering::Relaxed);
    if render_ms > FRAME_STALL_MS {
        event(&format!("frame stall {render_ms:.0} ms"));
    }
}

/// Call from the UI thread's periodic poll, so the heartbeat shows the UI is alive while idle.
pub fn tick() {
    LAST_TICK_MS.store(Utc::now().timestamp_millis(), Ordering::Relaxed);
}

fn ms_to_rfc3339(ms: i64) -> Option<String> {
    (ms > 0)
        .then(|| Utc.timestamp_millis_opt(ms).single())
        .flatten()
        .map(|t| t.to_rfc3339())
}

/// The event for a window size or scale change, or `None` when neither changed.
/// Each tuple is (width, height, scale).
pub fn describe_resize(old: (f32, f32, f32), new: (f32, f32, f32)) -> Option<String> {
    if old.2 != new.2 {
        Some(format!(
            "window scale {} -> {} ({:.0}x{:.0})",
            old.2, new.2, new.0, new.1
        ))
    } else if (old.0, old.1) != (new.0, new.1) {
        Some(format!("window resized to {:.0}x{:.0}", new.0, new.1))
    } else {
        None
    }
}

pub fn describe_display(event: DisplayEvent) -> String {
    match event {
        DisplayEvent::Added(id) => format!("display {} added", u64::from(id)),
        DisplayEvent::Removed(id) => format!("display {} removed", u64::from(id)),
        DisplayEvent::Changed { id, changes } => {
            format!("display {} changed {changes:?}", u64::from(id))
        }
        other => format!("display event {other:?}"),
    }
}

fn window_shape(window: &Window) -> (f32, f32, f32) {
    let size = window.viewport_size();
    (
        f32::from(size.width),
        f32::from(size.height),
        window.scale_factor(),
    )
}

/// Records window and display changes as events: creation, resize and scale, focus, display
/// moves and hotplug, light or dark appearance, and system wake. Call once per window.
pub fn watch_window<T: 'static>(window: &mut Window, cx: &mut Context<T>) {
    let mut seen = window_shape(window);
    event(&format!(
        "window created {:.0}x{:.0} at scale {}",
        seen.0, seen.1, seen.2
    ));
    let mut last_resize: Option<Instant> = None;
    cx.observe_window_bounds(window, move |_, window, _| {
        let now = window_shape(window);
        let scale_changed = now.2 != seen.2;
        let due = last_resize.is_none_or(|t| t.elapsed() >= RESIZE_EVERY);
        if (scale_changed || due)
            && let Some(text) = describe_resize(seen, now)
        {
            event(&text);
            seen = now;
            last_resize = Some(Instant::now());
        }
    })
    .detach();
    cx.observe_window_activation(window, |_, window, _| {
        event(if window.is_window_active() {
            "window focus gained"
        } else {
            "window focus lost"
        });
    })
    .detach();
    cx.observe_window_display(window, |_, window, cx| {
        let id = window.display(cx).map(|d| u64::from(d.id()));
        event(&format!(
            "window display now {}",
            id.map_or("unknown".to_owned(), |i| i.to_string())
        ));
    })
    .detach();
    cx.observe_window_appearance(window, |_, window, _| {
        event(&format!("window appearance {:?}", window.appearance()));
    })
    .detach();
    cx.observe_displays(|change, _| event(&describe_display(change)))
        .detach();
    cx.on_system_wake(|_| event("system wake")).detach();
}

fn snapshot(global: &Global, title: &str, message: String, location: String) -> Report {
    // try_lock: a panic may fire while this thread holds the lock.
    let (events, step) = match global.ring.try_lock() {
        Ok(ring) => (ring.snapshot(), ring.last().unwrap_or("none").to_owned()),
        Err(_) => (Vec::new(), "unknown (event ring busy)".to_owned()),
    };
    let room = global
        .room
        .try_lock()
        .map(|r| r.clone())
        .unwrap_or_else(|_| "unknown".to_owned());
    Report {
        title: title.to_owned(),
        message,
        location,
        thread: std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned(),
        backtrace: std::backtrace::Backtrace::force_capture().to_string(),
        step,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        uptime_s: global.start.elapsed().as_secs(),
        room: if room.is_empty() {
            "none selected".to_owned()
        } else {
            room
        },
        loadavg: loadavg(),
        rss_kib: rss_kib(),
        mem_available_kib: mem_available_kib(),
        realtime_limit: realtime_limit(),
        when: Local::now().to_rfc3339(),
        events,
    }
}

fn write_panic(global: &Global, info: &std::panic::PanicHookInfo<'_>) {
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-text panic payload".to_owned());
    let location = info.location().map_or("unknown".to_owned(), |l| {
        format!("{}:{}:{}", l.file(), l.line(), l.column())
    });
    let report = snapshot(global, "panic", message, location);
    let dir = global.dir.join("crashes");
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(
        dir.join(format!("{}-panic.md", stamp(Local::now()))),
        render(&report),
    );
    prune(&dir, KEEP_CRASHES);
}

/// What the heartbeat thread keeps between beats.
struct Beat {
    rss_history: VecDeque<(u64, u64)>,
    sensors: Sensors,
    cpu: Option<(u64, u64)>,
    process_cpu: Option<(Instant, ProcessCpuTimes)>,
    clock_ticks_per_second: f64,
    power: (Option<bool>, Vec<(String, String)>),
}

impl Beat {
    fn record_rss(&mut self, uptime: u64, rss: Option<u64>) {
        if let Some(rss) = rss {
            if self.rss_history.len() == RSS_SAMPLES {
                self.rss_history.pop_front();
            }
            self.rss_history.push_back((uptime, rss));
        }
    }
}

fn heartbeat_json(global: &Global, beat: &mut Beat) -> String {
    let cpu = platform_crash::cpu_times_text().and_then(|t| parse_cpu_times(&t));
    let cpu_pct = beat.cpu.zip(cpu).and_then(|(a, b)| cpu_pct(a, b));
    beat.cpu = cpu.or(beat.cpu);
    let process_cpu = platform_crash::process_cpu_times_text()
        .and_then(|text| parse_process_cpu_times(&text))
        .map(|times| (Instant::now(), times));
    let (app_cpu_pct, children_cpu_pct) = beat
        .process_cpu
        .zip(process_cpu)
        .map(|((before_at, before), (after_at, after))| {
            let interval_ticks = (after_at - before_at).as_secs_f64() * beat.clock_ticks_per_second;
            (
                process_cpu_pct(before.app, after.app, interval_ticks),
                process_cpu_pct(before.children, after.children, interval_ticks),
            )
        })
        .unwrap_or_default();
    beat.process_cpu = process_cpu.or(beat.process_cpu);
    let [rss_anon_kb, rss_file_kb, rss_shmem_kb] = platform_crash::process_status_text()
        .map(|text| parse_rss_breakdown(&text))
        .unwrap_or_default();
    let power = (beat.sensors.ac(), beat.sensors.nvidia_status());
    for change in power_changes(&beat.power, &power) {
        event(&change);
    }
    let nvidia: serde_json::Map<String, Value> = power
        .1
        .iter()
        .map(|(name, status)| (name.clone(), Value::String(status.clone())))
        .collect();
    let (last_event, events) = match global.ring.try_lock() {
        Ok(ring) => (ring.last().map(str::to_owned), ring.snapshot()),
        Err(_) => (None, Vec::new()),
    };
    let disk_free = roomia_platform::fs::available_space(&global.dir.join("crashes"));
    let off = workspace::disk_warning_off();
    let low = workspace::low_disk(disk_free).filter(|_| !off);
    LOW_DISK_FREE.store(low.unwrap_or(DISK_NOT_LOW), Ordering::Relaxed);
    let uptime = global.start.elapsed().as_secs();
    let rss = rss_kib();
    beat.record_rss(uptime, rss);
    let activity = global.activity.lock().ok().and_then(|slot| slot.clone());
    let json = serde_json::json!({
        "running_jobs": activity.as_ref().map(|a| &a.running_jobs),
        "merge_active": activity.as_ref().and_then(|a| a.merge_active),
        "rss_history": beat.rss_history,
        "pid": std::process::id(),
        "time": Utc::now().to_rfc3339(),
        "uptime_s": uptime,
        "rss_kib": rss,
        "rss_anon_kb": rss_anon_kb,
        "rss_file_kb": rss_file_kb,
        "rss_shmem_kb": rss_shmem_kb,
        "disk_free_kib": disk_free.map(|bytes| bytes / 1024),
        "cpu_pct": cpu_pct,
        "app_cpu_pct": app_cpu_pct,
        "children_cpu_pct": children_cpu_pct,
        "loadavg": loadavg(),
        "ac": power.0,
        "battery_pct": beat.sensors.battery_pct(),
        "nvidia": nvidia,
        "last_frame": ms_to_rfc3339(LAST_FRAME_MS.load(Ordering::Relaxed)),
        "last_tick": ms_to_rfc3339(LAST_TICK_MS.load(Ordering::Relaxed)),
        "last_event": last_event,
        "events": events,
    });
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let json = {
        let info = platform_crash::mallinfo2();
        let mut json = json;
        json["mallinfo2"] = serde_json::json!({
            "arena": info.arena,
            "hblkhd": info.hblkhd,
            "uordblks": info.uordblks,
            "fordblks": info.fordblks,
        });
        json
    };
    beat.power = power;
    json.to_string()
}

fn pid_alive(pid: u32) -> bool {
    pid != std::process::id() && Path::new("/proc").join(pid.to_string()).exists()
}

/// Set by the parent on the child it starts, so the child runs the app.
const SUPERVISED: &str = "ROOMIA_APP_SUPERVISED";
/// Set by the parent on a child it restarts after a GPU out-of-memory, to the kernel's line.
const GPU_FALLBACK: &str = "ROOMIA_APP_GPU_FALLBACK";
/// How much of the child's stderr the parent keeps.
const STDERR_TAIL: usize = 8 * 1024;
/// How long the parent waits for the rest of stderr after the child ended. A process the app
/// started may hold the pipe open, and the parent must not stay for it.
const STDERR_DRAIN: Duration = Duration::from_millis(500);

/// Runs the app in a child process and waits for it, so that an end no handler sees (SIGKILL,
/// `_exit`) is still recorded. In the child this returns at once; in the parent it never
/// returns, and exits as the child did (128 + the signal for a signal). If the child cannot be
/// started, this returns and the app runs unwatched.
///
/// A child that crashed or was killed right after the GPU ran out of memory is started once
/// more; in that second child this returns the kernel's line, and the app must use the
/// integrated card. Otherwise it returns `None`.
///
/// Call from `main` before anything starts a thread.
pub fn supervise() -> Option<String> {
    if std::env::var_os(SUPERVISED).is_some() {
        let fallback = std::env::var(GPU_FALLBACK).ok();
        // SAFETY: `main` calls this before any thread starts. Removed, so that a roomia-app
        // started by this one is watched too, on its own choice of card.
        unsafe {
            std::env::remove_var(SUPERVISED);
            std::env::remove_var(GPU_FALLBACK);
        }
        return fallback;
    }
    let Ok(exe) = std::env::current_exe() else {
        return None;
    };
    let command = || {
        let mut command = Command::new(&exe);
        command
            .args(std::env::args_os().skip(1))
            .env(SUPERVISED, "1");
        command
    };
    // A stop sent to this process alone must reach the app, not orphan it.
    if let Err(error) = roomia_platform::process::install_forwarding() {
        eprintln!("Could not forward stop signals to the app: {error}");
    }
    let dir = state_dir();
    let started = Utc::now();
    let mut ended = watch(command(), dir.as_deref());
    if let Ok(code) = ended
        && crashed(code)
        && let Some(line) = recent_gpu_oom(started)
    {
        eprintln!("gpu: out of memory, restarting once on the integrated card");
        let mut again = command();
        again.env(GPU_FALLBACK, line);
        ended = watch(again, dir.as_deref());
    }
    match ended {
        Ok(code) => std::process::exit(code),
        // With the handlers above still installed, SIGTERM would be swallowed: give up.
        Err(error) => {
            eprintln!("Could not start roomia-app: {error}");
            std::process::exit(1);
        }
    }
}

/// Starts `command`, copies its stderr through, waits for it and records a failed end under
/// `dir`. Returns the exit code to pass on.
fn watch(mut command: Command, dir: Option<&Path>) -> std::io::Result<i32> {
    let started = Instant::now();
    let mut child = command.stderr(Stdio::piped()).spawn()?;
    let pid = child.id();
    let _ = roomia_platform::process::forward_stop_to(pid);
    let tail = Arc::new(Mutex::new(Vec::new()));
    let (done, drained) = mpsc::channel();
    if let Some(mut pipe) = child.stderr.take() {
        let tail = tail.clone();
        let _ = std::thread::Builder::new()
            .name("app-stderr".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut tail) = tail.lock() {
                        keep_tail(&mut tail, &buf[..n], STDERR_TAIL);
                    }
                    let _ = std::io::stderr().write_all(&buf[..n]);
                }
                let _ = done.send(());
            });
    }
    let status = child.wait();
    let _ = roomia_platform::process::forward_stop_to(0);
    let status = status?;
    let _ = drained.recv_timeout(STDERR_DRAIN);
    if !status.success()
        && let Some(dir) = dir
    {
        let text = tail
            .lock()
            .map(|t| String::from_utf8_lossy(&t).into_owned())
            .unwrap_or_default();
        record_end(dir, pid, &describe_end(&status), started.elapsed(), &text);
    }
    Ok(roomia_platform::process::exit_code(&status))
}

/// Appends `bytes` and keeps only the last `limit`.
fn keep_tail(tail: &mut Vec<u8>, bytes: &[u8], limit: usize) {
    tail.extend_from_slice(bytes);
    let extra = tail.len().saturating_sub(limit);
    tail.drain(..extra);
}

/// `signal SIGKILL (9)` or `exit code 101`.
fn describe_end(status: &ExitStatus) -> String {
    if let Some(signal) = roomia_platform::process::exit_signal(status) {
        return format!("signal {} ({signal})", signal_name(signal));
    }
    match status.code() {
        // Windows reports a fault as an NTSTATUS, which is read in hex.
        Some(code) if cfg!(windows) => format!("exit code {code} (0x{:08X})", code as u32),
        Some(code) => format!("exit code {code}"),
        None => "an unknown status".to_owned(),
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> &'static str {
    match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        _ => "unnamed",
    }
}

#[cfg(not(unix))]
fn signal_name(_signal: i32) -> &'static str {
    "unnamed"
}

/// Writes `crashes/<timestamp>-end.md` and, when the run marker is still that of `pid`, names
/// the report in it for the next start's stale report.
fn record_end(dir: &Path, pid: u32, ended: &str, uptime: Duration, stderr: &str) {
    let crashes = dir.join("crashes");
    let _ = fs::create_dir_all(&crashes);
    let now = Local::now();
    let path = crashes.join(format!("{}-end.md", stamp(now)));
    let body = format!(
        "# roomia-app crash report: the process ended with a failure\n\n\
         - When: {}\n\
         - Ended: {ended}\n\
         - Run: pid {pid}, version {}\n\
         - Uptime: {} s\n\n\
         ## Last stderr\n\n```\n{}\n```\n",
        now.to_rfc3339(),
        env!("CARGO_PKG_VERSION"),
        uptime.as_secs(),
        stderr.trim_end(),
    );
    if fs::write(&path, body).is_err() {
        return;
    }
    prune(&crashes, KEEP_CRASHES);
    let marker = dir.join("app-run.json");
    let run = fs::read_to_string(&marker)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    if let Some(mut run) = run
        && marker_pid(&run) == Some(pid)
    {
        run["end_report"] = Value::String(path.to_string_lossy().into_owned());
        let _ = fs::write(&marker, run.to_string());
    }
}

/// Installs everything. Does nothing on a second call or without a state folder.
pub fn init() {
    let Some(dir) = state_dir() else {
        return;
    };
    let crashes = dir.join("crashes");
    let _ = fs::create_dir_all(&crashes);
    let global = Global {
        activity: Mutex::new(None),
        dir: dir.clone(),
        start: Instant::now(),
        ring: Mutex::new(Ring::new(RING_EVENTS)),
        room: Mutex::new(String::new()),
    };
    if GLOBAL.set(global).is_err() {
        return;
    }
    let global = GLOBAL.get().expect("just set");
    let marker = dir.join("app-run.json");
    let heartbeat = dir.join("app-heartbeat.json");
    let now = Local::now();
    let boot = platform_crash::boot_id();
    if let Some(stale) = check_stale_marker(
        &marker,
        &heartbeat,
        &crashes,
        pid_alive,
        now,
        boot.as_deref(),
    ) {
        // journalctl and coredumpctl can be slow; startup never waits for them.
        let _ = std::thread::Builder::new()
            .name("crash-journal".into())
            .spawn(move || append_journal(&stale, Utc::now()));
    }
    // Read the previous run's crash now, while the marker still belongs to it.
    let _ = LAST_CRASH.set(last_crash::read(&dir));
    let signal_file = crashes.join(format!("{}-signal.md", stamp(now)));
    let exit_file = crashes.join(format!("{}-exit.md", stamp(now)));
    let _ = fs::write(
        &marker,
        serde_json::json!({
            "pid": std::process::id(),
            "started": Utc::now().to_rfc3339(),
            "version": env!("CARGO_PKG_VERSION"),
            "boot_id": boot,
            "realtime_limit": realtime_limit(),
            "signal_report": signal_file.to_string_lossy(),
            "exit_report": exit_file.to_string_lossy(),
        })
        .to_string(),
    );
    event("start");

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        write_panic(global, info);
        previous(info);
    }));

    redirect_stderr(&dir.join("app.log"));
    if let Err(error) = platform_crash::install_signals(&signal_file, &heartbeat) {
        eprintln!("Could not install crash signal handlers: {error}");
    }
    if EXIT_PATH.set(exit_file).is_ok() {
        let _ = platform_crash::register_exit(on_exit);
    }

    let _ = std::thread::Builder::new()
        .name("heartbeat".into())
        .spawn(move || {
            let mut beat = Beat {
                rss_history: VecDeque::with_capacity(RSS_SAMPLES),
                sensors: Sensors::find(
                    Path::new("/sys/class/power_supply"),
                    Path::new("/sys/bus/pci/devices"),
                ),
                cpu: None,
                process_cpu: None,
                clock_ticks_per_second: platform_crash::cpu_clock_ticks_per_second()
                    .map_or(0.0, |ticks| ticks as f64),
                power: (None, Vec::new()),
            };
            let mut temp = heartbeat.as_os_str().to_owned();
            temp.push(".tmp");
            let temp = PathBuf::from(temp);
            loop {
                // Write then rename, so a death mid-write leaves the previous beat whole.
                if fs::write(&temp, heartbeat_json(global, &mut beat)).is_ok() {
                    let _ = fs::rename(&temp, &heartbeat);
                }
                std::thread::sleep(HEARTBEAT);
            }
        });
}

/// Call on a clean exit: removes the run marker.
pub fn finish() {
    event("clean exit");
    CLEAN.store(true, Ordering::SeqCst);
    if let Some(global) = GLOBAL.get() {
        let _ = fs::remove_file(global.dir.join("app-run.json"));
    }
}

/// The previous run's crash, for the first screen. `None` after a clean exit.
pub fn last_crash() -> Option<LastCrash> {
    LAST_CRASH.get().cloned().flatten()
}

/// The folder holding the crash reports, for the "open the report folder" button.
pub fn reports_dir() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("crashes"))
}

/// Runs inside `exit()`. Without [`finish`] first, something ended the process early; the
/// backtrace shows what.
extern "C" fn on_exit() {
    if CLEAN.load(Ordering::SeqCst) {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        if let (Some(global), Some(path)) = (GLOBAL.get(), EXIT_PATH.get()) {
            let report = snapshot(
                global,
                "exit without a clean shutdown",
                "exit() ran before crash::finish".to_owned(),
                "see the backtrace".to_owned(),
            );
            let _ = fs::write(path, render(&report));
        }
    });
}

/// Copies stderr to the terminal and to `app.log`, rotating at 5 MB.
fn redirect_stderr(log: &Path) {
    let log = log.to_owned();
    let _ = platform_crash::redirect_stderr(move |mut input, mut terminal| {
        let mut file = open_log(&log);
        let mut buf = [0u8; 4096];
        while let Ok(n) = input.read(&mut buf) {
            if n == 0 {
                break;
            }
            let _ = terminal.write_all(&buf[..n]);
            if file
                .as_ref()
                .is_some_and(|f| f.metadata().is_ok_and(|m| m.len() >= LOG_LIMIT))
            {
                rotate(&log, LOG_LIMIT);
                file = open_log(&log);
            }
            if let Some(f) = file.as_mut() {
                let _ = f.write_all(&buf[..n]);
            }
        }
    });
}

fn open_log(path: &Path) -> Option<fs::File> {
    rotate(path, LOG_LIMIT);
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_newest_events_in_order() {
        let mut ring = Ring::new(3);
        for (i, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            ring.push(i as u64, name);
        }
        assert_eq!(ring.snapshot(), ["+2 ms: c", "+3 ms: d", "+4 ms: e"]);
        assert_eq!(ring.last(), Some("e"));
        assert_eq!(Ring::new(2).last(), None);
    }

    #[test]
    fn repeats_take_one_slot_and_leave_the_last_name_plain() {
        let mut ring = Ring::new(3);
        ring.push(0, "start");
        for at in 1..=100 {
            ring.push(at, "room reload");
        }
        assert_eq!(ring.last(), Some("room reload"));
        ring.push(101, "start");
        assert_eq!(
            ring.snapshot(),
            [
                "+0 ms: start",
                "+1 ms (100 times) through +100 ms: room reload",
                "+101 ms: start"
            ]
        );
    }

    #[test]
    fn rotate_moves_a_big_file_and_replaces_the_old_backup() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        fs::write(&log, "small").unwrap();
        assert!(!rotate(&log, 10));
        assert!(log.exists());
        fs::write(&log, "0123456789ab").unwrap();
        fs::write(dir.path().join("app.log.1"), "old").unwrap();
        assert!(rotate(&log, 10));
        assert!(!log.exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("app.log.1")).unwrap(),
            "0123456789ab"
        );
    }

    #[test]
    fn prune_keeps_the_newest_files_only() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..25 {
            fs::write(dir.path().join(format!("2026{i:02}-panic.md")), "x").unwrap();
        }
        prune(dir.path(), KEEP_CRASHES);
        let mut left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left.len(), 20);
        assert_eq!(left[0], "202605-panic.md");
    }

    #[test]
    fn a_marker_with_a_dead_pid_gives_a_crash_file_with_the_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("app-run.json");
        let beat = dir.path().join("app-heartbeat.json");
        let crashes = dir.path().join("crashes");
        fs::write(
            &marker,
            r#"{"pid":4242,"started":"2026-12-12T10:00:00+00:00","version":"0.1","boot_id":"b1","realtime_limit":"soft 0 us, hard 0 us"}"#,
        )
        .unwrap();
        fs::write(
            &beat,
            r#"{"pid":4242,"time":"2026-12-12T10:05:00+00:00","last_event":"room reload","ac":false,"disk_free_kib":12,"nvidia":{"0000:01:00.0":"suspended"},"events":["+5 ms: start"]}"#,
        )
        .unwrap();
        let stale = check_stale_marker(
            &marker,
            &beat,
            &crashes,
            |_| false,
            Local::now(),
            Some("b1"),
        )
        .unwrap();
        let text = fs::read_to_string(&stale.path).unwrap();
        assert!(text.contains("previous run ended without a clean exit"));
        assert!(text.contains("- Last event: room reload"));
        assert!(text.contains("- AC online: no"));
        assert!(text.contains("- Free disk space: 12 KiB"));
        assert!(text.contains("- NVIDIA runtime_status: 0000:01:00.0 suspended"));
        assert!(text.contains("- +5 ms: start"));
        assert!(text.contains("- Boot: same boot as now"));
        assert!(text.contains("got SIGKILL"));
        assert!(text.contains("- Realtime CPU limit: soft 0 us, hard 0 us"));
        assert_eq!(stale.pid, Some(4242));
        assert_eq!(stale.since, parse_time("2026-12-12T10:05:00+00:00"));
        assert_eq!(stale.other_boot, None);
    }

    #[test]
    fn a_stale_run_with_a_signal_report_and_a_new_boot_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("app-run.json");
        let signal = dir.path().join("x-signal.md");
        fs::write(
            &signal,
            "# roomia-app crash report: stopped by a signal\n\n- Signal: SIGTERM (15)\n- Sender: pid 9 (systemd), uid 0\n",
        )
        .unwrap();
        let run = serde_json::json!({
            "pid": 5, "started": "2026-12-12T10:00:00+00:00", "boot_id": "old",
            "signal_report": signal.to_string_lossy(),
        });
        fs::write(&marker, run.to_string()).unwrap();
        let crashes = dir.path().join("crashes");
        let stale = check_stale_marker(
            &marker,
            &dir.path().join("none.json"),
            &crashes,
            |_| false,
            Local::now(),
            Some("new"),
        )
        .unwrap();
        let text = fs::read_to_string(&stale.path).unwrap();
        assert!(text.contains("The run got SIGTERM (15), sender pid 9 (systemd), uid 0"));
        assert!(text.contains("## Signal report of that run"));
        assert!(text.contains("- Boot: the machine booted again since that run"));
        assert!(text.contains("(no valid heartbeat from this run)"));
        assert_eq!(stale.other_boot.as_deref(), Some("old"));
        // Without a heartbeat the window starts at the run's start.
        assert_eq!(stale.since, parse_time("2026-12-12T10:00:00+00:00"));
    }

    #[test]
    fn a_heartbeat_from_another_run_is_not_used_for_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("app-run.json");
        let beat = dir.path().join("hb.json");
        fs::write(&marker, r#"{"pid":5,"started":"2026-12-12T10:00:00Z"}"#).unwrap();
        fs::write(&beat, r#"{"pid":6,"time":"2026-12-11T10:00:00Z"}"#).unwrap();
        let stale = check_stale_marker(
            &marker,
            &beat,
            &dir.path().join("c"),
            |_| false,
            Local::now(),
            None,
        )
        .unwrap();
        assert_eq!(stale.since, parse_time("2026-12-12T10:00:00Z"));
        assert!(
            !fs::read_to_string(stale.path)
                .unwrap()
                .contains("2026-12-11")
        );
    }

    #[test]
    fn a_live_pid_or_no_marker_gives_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("app-run.json");
        let beat = dir.path().join("hb.json");
        let crashes = dir.path().join("crashes");
        let check = |alive: fn(u32) -> bool| {
            check_stale_marker(&marker, &beat, &crashes, alive, Local::now(), None)
        };
        assert!(check(|_| false).is_none());
        fs::write(&marker, r#"{"pid":7}"#).unwrap();
        assert!(check(|p| p == 7).is_none());
        assert!(!crashes.exists());
    }

    #[test]
    fn verdict_names_the_cause_and_a_hung_ui() {
        let kill = verdict(None, false, Some(false), Some(3));
        assert_eq!(kill.len(), 1);
        assert!(kill[0].contains("SIGKILL"));
        assert!(!kill[0].contains("journal"));
        let reboot = verdict(None, false, Some(true), Some(45));
        assert!(reboot[0].contains("power loss"));
        assert!(reboot[1].contains("45 s"));
        assert!(verdict(None, true, None, None)[0].contains("exit()"));
        assert!(
            verdict(Some("- Signal: SIGSEGV (11)\n"), true, None, None)[0]
                .contains("The run got SIGSEGV (11); its signal report")
        );
    }

    #[test]
    fn ui_quiet_is_measured_from_the_newest_frame_or_tick() {
        let beat = serde_json::json!({
            "time": "2026-12-12T10:01:00Z",
            "last_frame": "2026-12-12T10:00:00Z",
            "last_tick": "2026-12-12T10:00:20Z",
        });
        assert_eq!(ui_quiet_s(&beat), Some(40));
        assert_eq!(ui_quiet_s(&serde_json::json!({"time": "x"})), None);
    }

    #[test]
    fn heartbeat_renders_units_and_unknowns() {
        let beat = serde_json::json!({
            "time": "t", "rss_kib": 10, "cpu_pct": 12.5, "battery_pct": null,
            "ac": true, "nvidia": {}, "events": [],
        });
        let text = render_heartbeat(&beat);
        for want in [
            "- Time: t",
            "- RSS: 10 KiB",
            "- Free disk space: unknown\n",
            "- CPU: 12.5 %",
            "- Battery: unknown\n",
            "- AC online: yes",
            "- NVIDIA runtime_status: none",
            "- Last UI frame: unknown",
            "## Last 40 events (from the last heartbeat)\n\n(none)",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
    }

    #[test]
    fn heartbeat_shows_only_job_ids_and_distinguishes_idle_from_unknown() {
        let mut beat = serde_json::json!({
            "running_jobs": ["private message", "s66ym"],
            "merge_active": false,
            "task": "private prompt",
        });
        let report = render_heartbeat(&beat);
        assert!(!report.contains("private"));
        assert!(report.contains("Running jobs (selected room): s66ym"));
        assert!(report.contains("Merge queue active: no"));
        beat["running_jobs"] = serde_json::json!([]);
        beat["merge_active"] = Value::Null;
        let report = render_heartbeat(&beat);
        assert!(report.contains("Running jobs (selected room): none"));
        assert!(report.contains("Merge queue active: unknown"));
    }

    #[test]
    fn heartbeat_records_disk_space_activity_and_bounded_rss_history() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("crashes")).unwrap();
        let global = Global {
            activity: Mutex::new(None),
            dir: dir.path().to_owned(),
            start: Instant::now(),
            ring: Mutex::new(Ring::new(1)),
            room: Mutex::new(String::new()),
        };
        let mut beat = Beat {
            rss_history: VecDeque::with_capacity(RSS_SAMPLES),
            sensors: Sensors::default(),
            cpu: None,
            process_cpu: None,
            clock_ticks_per_second: 0.0,
            power: (None, Vec::new()),
        };
        for at in 0..=RSS_SAMPLES as u64 {
            beat.record_rss(at, Some(at * 10));
        }
        beat.record_rss(61, None);
        assert_eq!(beat.rss_history.len(), RSS_SAMPLES);
        assert_eq!(beat.rss_history.front(), Some(&(1, 10)));
        *global.activity.lock().unwrap() = Some(Arc::new(Activity {
            running_jobs: vec!["s66ym".into()],
            merge_active: Some(true),
        }));
        let text = heartbeat_json(&global, &mut beat);
        let json: Value = serde_json::from_str(&text).unwrap();
        let report = render_heartbeat(&json);
        assert!(report.contains("+60 s: 600 KiB"));
        assert!(report.contains("Running jobs (selected room): s66ym"));
        assert!(report.contains("Merge queue active: yes"));
        assert!(json["disk_free_kib"].as_u64().is_some(), "{json}");
    }

    #[test]
    fn a_dismissed_low_disk_notice_returns_only_after_space_was_fine() {
        let gib = 1024 * 1024 * 1024;
        let mut notice = LowDiskNotice::default();
        assert!(!notice.update(None));
        assert!(notice.update(Some(3 * gib)));
        assert_eq!(notice.shown().as_deref(), Some("3.0 GiB"));
        // A change too small to read does not repaint.
        assert!(!notice.update(Some(3 * gib + 1)));
        notice.dismiss();
        assert_eq!(notice.shown(), None);
        assert!(!notice.update(Some(gib)));
        assert!(!notice.update(None));
        assert!(notice.update(Some(gib)));
        assert_eq!(notice.shown().as_deref(), Some("1.0 GiB"));
    }

    #[test]
    fn oom_matches_kernel_labels_without_matching_the_app_name() {
        let (lines, total) = filter_lines(
            "roomia-app\nOOM-kill\noom_reaper\nsystemd-oomd\n",
            &KERNEL_WORDS,
            5,
        );
        assert_eq!(lines, ["OOM-kill", "oom_reaper", "systemd-oomd"]);
        assert_eq!(total, 3);
    }

    #[test]
    fn probe_sections_filter_cap_and_report_failures() {
        let text = "a NVRM: Xid 79\nb unrelated\nc i915 0000:00:02.0: GPU HANG\nd Out of memory: Killed process 5\n";
        let (lines, total) = filter_lines(text, &KERNEL_WORDS, 2);
        assert_eq!(lines, ["a NVRM: Xid 79", "c i915 0000:00:02.0: GPU HANG"]);
        assert_eq!(total, 3);
        let section = render_probe(
            "Kernel log",
            "journalctl -k",
            &Ok(text.into()),
            &KERNEL_WORDS,
            2,
        );
        assert!(section.contains("## Kernel log\n\n`journalctl -k`, lines with: nvidia"));
        assert!(section.contains("```\na NVRM: Xid 79\nc i915"));
        assert!(section.contains("(1 more lines cut at 2)"));
        assert!(!section.contains("unrelated"));
        let failed = render_probe(
            "Core dumps",
            "coredumpctl list 5",
            &Err("`coredumpctl` failed (exit status: 1): No coredumps found.".into()),
            &[],
            200,
        );
        assert!(failed.ends_with("`coredumpctl` failed (exit status: 1): No coredumps found.\n"));
        let empty = render_probe("User journal", "j", &Ok("x\n".into()), &USER_WORDS, 5);
        assert!(empty.is_empty());
        assert!(
            render_probe("Kernel log", "j", &Err("failed".into()), &KERNEL_WORDS, 5).is_empty()
        );
        let user = render_probe(
            "User journal",
            "j",
            &Ok("2026-12-12T10:00:00+0000 roomia-app: private text killed".into()),
            &USER_WORDS,
            5,
        );
        assert!(user.contains("2026-12-12T10:00:00+00:00 roomia-app, killed"));
        assert!(!user.contains("private text"));
    }

    #[test]
    fn gpu_cause_line_matches_nvrm_oom_and_xid_only() {
        let oom =
            "  Dec 12 kernel: NVRM: Out of memory (NV_ERR_NO_MEMORY) from _memdescAllocInternal  ";
        let log = format!("Dec 12 kernel: usb 1-1: reset\n{oom}\nlater");
        assert_eq!(gpu_cause_line(&log).as_deref(), Some(oom.trim()));
        assert_eq!(
            gpu_cause_line("kernel: NVRM: GPU woke\nOut of memory"),
            None
        );
        assert_eq!(gpu_cause_line(""), None);
        let xid = "kernel: NVRM: Xid (PCI:0000:01:00): 79, GPU has fallen off the bus";
        assert_eq!(gpu_cause_line(xid).as_deref(), Some(xid));
        assert_eq!(
            gpu_cause_line(&format!("NVRM Xid {}", "x".repeat(400)))
                .unwrap()
                .len(),
            300
        );
    }

    #[test]
    fn only_a_crash_or_a_kill_can_restart_the_app() {
        // A panic, SIGABRT, SIGBUS, SIGKILL and SIGSEGV.
        for code in [101, 134, 135, 137, 139] {
            assert!(crashed(code), "{code}");
        }
        // A clean end, usual errors, SIGHUP, SIGINT and SIGTERM.
        for code in [0, 1, 2, 129, 130, 143] {
            assert!(!crashed(code), "{code}");
        }
        assert!(!is_gpu_oom("kernel: NVRM: Xid (PCI:0000:01:00): 79"));
    }

    #[test]
    fn a_missing_command_is_one_line() {
        let result = run_capped("roomia-no-such-command", &[], PROBE_TIMEOUT);
        assert!(result.unwrap_err().contains("could not start"));
    }

    #[test]
    fn proc_stat_gives_cpu_percent() {
        let a = parse_cpu_times("cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 1 2 3 4\n").unwrap();
        assert_eq!(a, (200, 1000));
        let b = parse_cpu_times("cpu  150 0 150 750 150 0 0 0 0 0\n").unwrap();
        assert_eq!(cpu_pct(a, b), Some(50.0));
        assert_eq!(cpu_pct(b, a), None);
        assert_eq!(parse_cpu_times("cpu0 1 2 3 4\n"), None);
    }

    #[test]
    fn proc_self_stat_gives_app_and_children_cpu_percent() {
        let before =
            parse_process_cpu_times("42 (roomia ) app) S 1 2 3 4 5 6 7 8 9 10 100 20 30 4 18 0\n")
                .unwrap();
        let after = parse_process_cpu_times(
            "42 (roomia ) app) S 1 2 3 4 5 6 7 8 9 10 650 95 120 39 18 0\n",
        )
        .unwrap();
        assert_eq!((before.app, before.children), (120, 34));
        assert_eq!(process_cpu_pct(before.app, after.app, 500.0), Some(125.0));
        assert_eq!(
            process_cpu_pct(before.children, after.children, 500.0),
            Some(25.0)
        );
        assert_eq!(process_cpu_pct(before.app, after.app, 0.0), None);
        assert_eq!(process_cpu_pct(after.app, before.app, 500.0), None);
        assert!(parse_process_cpu_times("42 (roomia) S 1 2\n").is_none());
    }

    #[test]
    fn proc_self_status_gives_rss_breakdown() {
        assert_eq!(
            parse_rss_breakdown(
                "Name:\troomia-app\nVmRSS:\t600 kB\nRssAnon:\t400 kB\nRssFile:\t180 kB\nRssShmem:\t20 kB\n"
            ),
            [Some(400), Some(180), Some(20)]
        );
        assert_eq!(
            parse_rss_breakdown("RssFile: broken kB\nRssShmem: 0 kB\n"),
            [None, None, Some(0)]
        );
    }

    /// sysfs names such as `0000:01:00.0` can't be file names on Windows.
    #[cfg(unix)]
    #[test]
    fn sensors_find_power_supplies_and_nvidia_devices() {
        let dir = tempfile::tempdir().unwrap();
        let ps = dir.path().join("ps");
        let pci = dir.path().join("pci");
        for (name, kind, file, value) in [
            ("AC", "Mains", "online", "1\n"),
            ("BAT0", "Battery", "capacity", "87\n"),
            ("ucsi", "USB", "online", "0\n"),
        ] {
            fs::create_dir_all(ps.join(name)).unwrap();
            fs::write(ps.join(name).join("type"), kind).unwrap();
            fs::write(ps.join(name).join(file), value).unwrap();
        }
        for (name, vendor) in [("0000:00:02.0", "0x8086\n"), ("0000:01:00.0", "0x10de\n")] {
            fs::create_dir_all(pci.join(name).join("power")).unwrap();
            fs::write(pci.join(name).join("vendor"), vendor).unwrap();
            fs::write(pci.join(name).join("power/runtime_status"), "suspended\n").unwrap();
        }
        let sensors = Sensors::find(&ps, &pci);
        assert_eq!(sensors.ac(), Some(true));
        assert_eq!(sensors.battery_pct(), Some(87));
        assert_eq!(
            sensors.nvidia_status(),
            [("0000:01:00.0".to_owned(), "suspended".to_owned())]
        );
        assert_eq!(Sensors::default().ac(), None);
    }

    #[test]
    fn power_changes_become_events() {
        let before = (Some(true), vec![("g".to_owned(), "suspended".to_owned())]);
        let after = (Some(false), vec![("g".to_owned(), "active".to_owned())]);
        assert_eq!(
            power_changes(&before, &after),
            [
                "AC unplugged",
                "nvidia g runtime_status suspended -> active"
            ]
        );
        assert!(power_changes(&after, &after).is_empty());
        assert!(power_changes(&(None, vec![]), &after).is_empty());
    }

    #[test]
    fn resize_and_display_events_are_short() {
        assert_eq!(
            describe_resize((800.0, 600.0, 1.0), (800.0, 600.0, 1.0)),
            None
        );
        assert_eq!(
            describe_resize((800.0, 600.0, 1.0), (1024.0, 700.4, 1.0)).as_deref(),
            Some("window resized to 1024x700")
        );
        assert_eq!(
            describe_resize((800.0, 600.0, 1.0), (800.0, 600.0, 1.5)).as_deref(),
            Some("window scale 1 -> 1.5 (800x600)")
        );
        assert_eq!(
            describe_display(DisplayEvent::Removed(gpui::DisplayId::new(3))),
            "display 3 removed"
        );
    }

    #[test]
    fn a_failed_child_is_recorded_with_its_code_and_stderr_and_a_clean_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let script = |text| roomia_platform::shell::script(text).unwrap();
        assert_eq!(watch(script("exit 0"), Some(dir.path())).unwrap(), 0);
        assert!(!dir.path().join("crashes").exists());
        let failing = script("echo boom >&2; exit 3");
        assert_eq!(watch(failing, Some(dir.path())).unwrap(), 3);
        let entry = fs::read_dir(dir.path().join("crashes"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let text = fs::read_to_string(entry.path()).unwrap();
        assert!(text.contains("- Ended: exit code 3"), "{text}");
        assert!(text.contains("boom"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_sigkill_is_recorded_and_reaches_the_stale_report() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("app-run.json");
        let mut command = roomia_platform::shell::script(
            r#"printf '{"pid":%s}' $$ > "$1"; echo last words >&2; kill -9 $$"#,
        )
        .unwrap();
        command.arg("sh").arg(&marker);
        assert_eq!(watch(command, Some(dir.path())).unwrap(), 128 + 9);
        let run: Value = serde_json::from_str(&fs::read_to_string(&marker).unwrap()).unwrap();
        let end = fs::read_to_string(json_str(&run, "end_report").unwrap()).unwrap();
        assert!(end.contains("- Ended: signal SIGKILL (9)"), "{end}");
        assert!(end.contains("last words"), "{end}");
        let stale = check_stale_marker(
            &marker,
            &dir.path().join("none.json"),
            &dir.path().join("crashes"),
            |_| false,
            Local::now(),
            None,
        )
        .unwrap();
        let text = fs::read_to_string(stale.path).unwrap();
        assert!(!text.contains("journal"));
        assert!(text.contains("- Ended: signal SIGKILL (9)"), "{text}");
        assert!(
            text.contains("The run ended with signal SIGKILL (9)"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_does_not_stay_for_a_process_that_holds_stderr() {
        let started = Instant::now();
        let command = roomia_platform::shell::script("sleep 20 >/dev/null & exit 0").unwrap();
        assert_eq!(watch(command, None).unwrap(), 0);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_stderr_tail_keeps_the_last_bytes() {
        let mut tail = Vec::new();
        keep_tail(&mut tail, b"abc", 4);
        keep_tail(&mut tail, b"defgh", 4);
        assert_eq!(tail, b"efgh");
    }

    #[test]
    fn the_report_renders_every_field() {
        let report = Report {
            title: "panic".into(),
            message: "boom".into(),
            location: "src/x.rs:1:2".into(),
            thread: "main".into(),
            backtrace: "0: frame".into(),
            step: "job finished".into(),
            version: "1.2.3".into(),
            uptime_s: 61,
            room: "/p/room".into(),
            loadavg: "0.1 0.2 0.3".into(),
            rss_kib: Some(2048),
            mem_available_kib: None,
            realtime_limit: "soft unlimited, hard unlimited".into(),
            when: "now".into(),
            events: vec!["+5 ms: room reload".into()],
        };
        let text = render(&report);
        for want in [
            "# roomia-app crash report: panic",
            "- Message: boom",
            "- Location: src/x.rs:1:2",
            "- Thread: main",
            "- App step: job finished",
            "- Version: 1.2.3",
            "- Uptime: 61 s",
            "- Room: /p/room",
            "- Load average: 0.1 0.2 0.3",
            "- RSS: 2048 KiB",
            "- Memory available: unknown",
            "- Realtime CPU limit: soft unlimited, hard unlimited",
            "0: frame",
            "- +5 ms: room reload",
            "## Last 40 events",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
    }

    #[test]
    fn proc_files_parse() {
        assert_eq!(parse_statm_rss_kib("100 25 3 0 0 0 0", 4096), Some(100));
        assert_eq!(
            parse_mem_available_kib("MemTotal: 9 kB\nMemAvailable: 1234 kB\n"),
            Some(1234)
        );
        assert_eq!(parse_statm_rss_kib("", 4096), None);
    }
}
