//! Crash evidence at near-zero cost: a panic hook, a run marker, a heartbeat, a rotated log,
//! signal handlers and an exit hook. Everything lands in `$XDG_STATE_HOME/roomia` (default
//! `~/.local/state/roomia`). See `docs/crash-report.md` for the report format.
//!
//! Call [`init`] once from `main`, after `gpu::prepare` (which must run before any thread
//! starts), and [`finish`] on a clean exit. Other code calls [`event`], [`set_room`], [`frame`],
//! [`tick`] and [`watch_window`].

use std::{
    collections::VecDeque,
    ffi::CString,
    fs,
    io::{Read, Write},
    os::fd::FromRawFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, TimeZone, Utc};
use gpui::{Context, DisplayEvent, Window};
use serde_json::Value;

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
    items: VecDeque<(u64, String)>,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            items: VecDeque::with_capacity(cap),
        }
    }

    pub fn push(&mut self, at_ms: u64, text: &str) {
        if self.items.len() == self.cap {
            self.items.pop_front();
        }
        self.items.push_back((at_ms, text.to_owned()));
    }

    pub fn last(&self) -> Option<&str> {
        self.items.back().map(|(_, text)| text.as_str())
    }

    pub fn snapshot(&self) -> Vec<(u64, String)> {
        self.items.iter().cloned().collect()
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
    pub when: String,
    pub events: Vec<(u64, String)>,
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
    out.push_str("\n## Backtrace\n\n```\n");
    out.push_str(report.backtrace.trim_end());
    out.push_str("\n```\n");
    out.push_str(&format!("\n## Last {RING_EVENTS} events\n\n"));
    if report.events.is_empty() {
        out.push_str("(none)\n");
    }
    let skip = report.events.len().saturating_sub(RING_EVENTS);
    for (at, text) in &report.events[skip..] {
        out.push_str(&format!("- +{at} ms: {text}\n"));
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
            "No signal, panic or exit report: the process got SIGKILL (OOM killer, kill -9, a session or compositor teardown) or called _exit. The kernel and journal lines below may name the killer."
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
    let beat_text = fs::read_to_string(heartbeat).ok();
    let beat: Option<Value> = beat_text
        .as_deref()
        .and_then(|t| serde_json::from_str(t).ok());
    let beat_time = beat
        .as_ref()
        .and_then(|b| json_str(b, "time"))
        .and_then(parse_time)
        // A heartbeat left by an older run does not count.
        .filter(|_| beat.as_ref().and_then(marker_pid) == pid);
    let since = beat_time.or_else(|| json_str(&run, "started").and_then(parse_time));
    let boot_then = json_str(&run, "boot_id");
    let rebooted = boot_then.zip(boot_now).map(|(a, b)| a != b);
    let signal_text = json_str(&run, "signal_report")
        .map(Path::new)
        .and_then(|p| read_capped(p, 64 * 1024));
    let exit_path = json_str(&run, "exit_report").filter(|p| Path::new(p).exists());

    let mut body =
        String::from("# roomia-app crash report: previous run ended without a clean exit\n\n");
    body.push_str(&format!("- When found: {}\n", now.to_rfc3339()));
    body.push_str(&format!(
        "- Run: pid {}, started {}, version {}\n",
        pid.map_or("unknown".to_owned(), |p| p.to_string()),
        json_str(&run, "started").unwrap_or("unknown"),
        json_str(&run, "version").unwrap_or("unknown"),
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
    body.push_str("\n## Likely cause\n\n");
    for line in verdict(
        signal_text.as_deref(),
        exit_path.is_some(),
        rebooted,
        beat.as_ref().and_then(ui_quiet_s),
    ) {
        body.push_str(&format!("- {line}\n"));
    }
    body.push_str("\n## Last heartbeat\n\n");
    match (&beat, &beat_text) {
        (Some(beat), _) => body.push_str(&render_heartbeat(beat)),
        (None, Some(raw)) => body.push_str(&format!("```\n{}\n```\n", raw.trim())),
        (None, None) => body.push_str("(no heartbeat file)\n"),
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

/// Lines that contain any of `words` (case-insensitive), at most `cap`, and how many matched.
pub fn filter_lines<'a>(text: &'a str, words: &[&str], cap: usize) -> (Vec<&'a str>, usize) {
    let mut kept = Vec::new();
    let mut total = 0;
    for line in text.lines() {
        let lower = line.to_lowercase();
        if words.is_empty() || words.iter().any(|w| lower.contains(w)) {
            total += 1;
            if kept.len() < cap {
                kept.push(line);
            }
        }
    }
    (kept, total)
}

/// One probe's Markdown section: the command, then its matching lines or one line on failure.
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
        Err(problem) => out.push_str(&format!("{problem}\n")),
        Ok(text) => {
            let (lines, total) = filter_lines(text, words, cap);
            if lines.is_empty() {
                out.push_str("(no matching lines)\n");
            } else {
                out.push_str("```\n");
                for line in &lines {
                    out.push_str(line);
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

/// Runs a command with a timeout and returns its stdout, or one line saying what went wrong.
fn run_capped(program: &str, args: &[String], timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(program)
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
    match stale.since {
        None => out.push_str("\n## Kernel log and journal\n\nNo heartbeat or start time in the run marker, so there is no time window.\n"),
        Some(since) => {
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

fn loadavg() -> String {
    fs::read_to_string("/proc/loadavg")
        .map(|t| t.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn page_bytes() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(size).ok().filter(|s| *s > 0).unwrap_or(4096)
}

fn rss_kib() -> Option<u64> {
    parse_statm_rss_kib(&fs::read_to_string("/proc/self/statm").ok()?, page_bytes())
}

fn mem_available_kib() -> Option<u64> {
    parse_mem_available_kib(&fs::read_to_string("/proc/meminfo").ok()?)
}

fn boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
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

struct Global {
    dir: PathBuf,
    start: Instant,
    ring: Mutex<Ring>,
    room: Mutex<String>,
}

static GLOBAL: OnceLock<Global> = OnceLock::new();
/// Signal-handler data, built before install.
static SIGNAL_DATA: OnceLock<SignalData> = OnceLock::new();
/// Where the exit hook writes, set before install.
static EXIT_PATH: OnceLock<PathBuf> = OnceLock::new();
/// Set by [`finish`]; the exit hook stays quiet then.
static CLEAN: AtomicBool = AtomicBool::new(false);
/// Unix milliseconds of the last UI render and the last UI poll tick; 0 for none yet.
static LAST_FRAME_MS: AtomicI64 = AtomicI64::new(0);
static LAST_TICK_MS: AtomicI64 = AtomicI64::new(0);

struct SignalData {
    /// NUL-terminated crash file path.
    path: CString,
    /// NUL-terminated heartbeat file path.
    heartbeat: CString,
}

fn state_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
    };
    Some(base.join("roomia"))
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
        *room = path.display().to_string();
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
    sensors: Sensors,
    cpu: Option<(u64, u64)>,
    power: (Option<bool>, Vec<(String, String)>),
}

fn heartbeat_json(global: &Global, beat: &mut Beat) -> String {
    let cpu = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|t| parse_cpu_times(&t));
    let cpu_pct = beat.cpu.zip(cpu).and_then(|(a, b)| cpu_pct(a, b));
    beat.cpu = cpu.or(beat.cpu);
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
        Ok(ring) => (
            ring.last().map(str::to_owned),
            ring.snapshot()
                .into_iter()
                .map(|(at, text)| format!("+{at} ms: {text}"))
                .collect(),
        ),
        Err(_) => (None, Vec::new()),
    };
    let json = serde_json::json!({
        "pid": std::process::id(),
        "time": Utc::now().to_rfc3339(),
        "uptime_s": global.start.elapsed().as_secs(),
        "rss_kib": rss_kib(),
        "cpu_pct": cpu_pct,
        "loadavg": loadavg(),
        "ac": power.0,
        "battery_pct": beat.sensors.battery_pct(),
        "nvidia": nvidia,
        "last_frame": ms_to_rfc3339(LAST_FRAME_MS.load(Ordering::Relaxed)),
        "last_tick": ms_to_rfc3339(LAST_TICK_MS.load(Ordering::Relaxed)),
        "last_event": last_event,
        "events": events,
    })
    .to_string();
    beat.power = power;
    json
}

fn pid_alive(pid: u32) -> bool {
    pid != std::process::id() && Path::new("/proc").join(pid.to_string()).exists()
}

/// Installs everything. Does nothing on a second call or without a state folder.
pub fn init() {
    let Some(dir) = state_dir() else {
        return;
    };
    let crashes = dir.join("crashes");
    let _ = fs::create_dir_all(&crashes);
    let global = Global {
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
    let boot = boot_id();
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
    let signal_file = crashes.join(format!("{}-signal.md", stamp(now)));
    let exit_file = crashes.join(format!("{}-exit.md", stamp(now)));
    let _ = fs::write(
        &marker,
        serde_json::json!({
            "pid": std::process::id(),
            "started": Utc::now().to_rfc3339(),
            "version": env!("CARGO_PKG_VERSION"),
            "boot_id": boot,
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
    install_signals(&signal_file, &heartbeat);
    if EXIT_PATH.set(exit_file).is_ok() {
        // SAFETY: registers a plain extern "C" function with no arguments.
        unsafe { libc::atexit(on_exit) };
    }

    let _ = std::thread::Builder::new()
        .name("heartbeat".into())
        .spawn(move || {
            let mut beat = Beat {
                sensors: Sensors::find(
                    Path::new("/sys/class/power_supply"),
                    Path::new("/sys/bus/pci/devices"),
                ),
                cpu: None,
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

/// Points fd 2 at a pipe; a thread copies it to the real stderr and to `app.log`, rotating at
/// 5 MB. On any failure stderr is left alone.
fn redirect_stderr(log: &Path) {
    let mut fds = [0; 2];
    // SAFETY: plain libc calls on fds we own; failure paths return before any change sticks.
    let (read_end, saved) = unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        let saved = libc::dup(2);
        if saved < 0 || libc::dup2(fds[1], 2) < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            if saved >= 0 {
                libc::close(saved);
            }
            return;
        }
        libc::close(fds[1]);
        (fds[0], saved)
    };
    let log = log.to_owned();
    let spawned = std::thread::Builder::new()
        .name("stderr-log".into())
        .spawn(move || {
            // SAFETY: both fds were created above and are owned only by this thread now.
            let (mut input, mut terminal) = unsafe {
                (
                    fs::File::from_raw_fd(read_end),
                    fs::File::from_raw_fd(saved),
                )
            };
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
    if spawned.is_err() {
        // SAFETY: put the original stderr back.
        unsafe { libc::dup2(saved, 2) };
    }
}

fn open_log(path: &Path) -> Option<fs::File> {
    rotate(path, LOG_LIMIT);
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Signals that mean the app is broken: report, then die the default way.
const FATAL_SIGNALS: [libc::c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGABRT,
    libc::SIGILL,
    libc::SIGFPE,
];
/// Signals that ask the app to stop: report, then die the default way so the exit status is
/// what the sender expects.
const STOP_SIGNALS: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];

fn install_signals(file: &Path, heartbeat: &Path) {
    let (Ok(path), Ok(beat)) = (
        CString::new(file.as_os_str().as_encoded_bytes()),
        CString::new(heartbeat.as_os_str().as_encoded_bytes()),
    ) else {
        return;
    };
    if SIGNAL_DATA
        .set(SignalData {
            path,
            heartbeat: beat,
        })
        .is_err()
    {
        return;
    }
    // An alternate stack lets the handler run after a stack overflow (main thread only).
    let stack = Box::leak(vec![0u8; 64 * 1024].into_boxed_slice());
    // SAFETY: sigaltstack and sigaction with a zeroed struct that is then filled in.
    unsafe {
        let ss = libc::stack_t {
            ss_sp: stack.as_mut_ptr().cast(),
            ss_flags: 0,
            ss_size: stack.len(),
        };
        libc::sigaltstack(&ss, std::ptr::null_mut());
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal
            as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
            as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESETHAND | libc::SA_ONSTACK;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in FATAL_SIGNALS.iter().chain(&STOP_SIGNALS) {
            libc::sigaction(*signal, &action, std::ptr::null_mut());
        }
    }
}

/// What the signal handler knows, copied out of `siginfo_t`.
#[derive(Debug, Clone, Copy)]
pub struct SignalFacts {
    pub signal: libc::c_int,
    pub code: libc::c_int,
    /// Sender (pid, uid) when a process sent the signal (si_code <= 0).
    pub sender: Option<(libc::pid_t, libc::uid_t)>,
    /// Fault address for SIGSEGV, SIGBUS, SIGILL and SIGFPE raised by the CPU (si_code > 0).
    pub addr: Option<usize>,
    pub own_pid: libc::pid_t,
    pub unix_s: i64,
}

fn signal_name(signal: libc::c_int) -> &'static [u8] {
    match signal {
        libc::SIGSEGV => b"SIGSEGV",
        libc::SIGBUS => b"SIGBUS",
        libc::SIGABRT => b"SIGABRT",
        libc::SIGILL => b"SIGILL",
        libc::SIGFPE => b"SIGFPE",
        libc::SIGTERM => b"SIGTERM",
        libc::SIGHUP => b"SIGHUP",
        libc::SIGINT => b"SIGINT",
        libc::SIGQUIT => b"SIGQUIT",
        _ => b"signal",
    }
}

fn code_name(signal: libc::c_int, code: libc::c_int) -> &'static [u8] {
    match (signal, code) {
        (_, libc::SI_USER) => b"SI_USER, sent with kill()",
        (_, libc::SI_QUEUE) => b"SI_QUEUE, sent with sigqueue()",
        (_, libc::SI_TKILL) => b"SI_TKILL, sent with tgkill() (raise or abort)",
        (_, libc::SI_KERNEL) => b"SI_KERNEL, sent by the kernel",
        (libc::SIGSEGV, 1) => b"SEGV_MAPERR, address not mapped",
        (libc::SIGSEGV, 2) => b"SEGV_ACCERR, no permission for the address",
        (libc::SIGBUS, 1) => b"BUS_ADRALN, misaligned address",
        (libc::SIGBUS, 2) => b"BUS_ADRERR, no such physical address",
        (libc::SIGBUS, 3) => b"BUS_OBJERR, hardware error on a mapped object",
        (libc::SIGFPE, 1) => b"FPE_INTDIV, integer divide by zero",
        (libc::SIGILL, 1) => b"ILL_ILLOPC, illegal opcode",
        _ => b"",
    }
}

/// Writes `n` in decimal into `buf` and returns the digits. No allocation.
pub fn format_dec(n: i64, buf: &mut [u8; 24]) -> &[u8] {
    let mut i = buf.len();
    let mut v = n.unsigned_abs();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

/// Writes `n` as `0x…` hex into `buf` and returns it. No allocation.
pub fn format_hex(n: u64, buf: &mut [u8; 24]) -> &[u8] {
    let mut i = buf.len();
    let mut v = n;
    loop {
        i -= 1;
        buf[i] = b"0123456789abcdef"[(v & 0xf) as usize];
        v >>= 4;
        if v == 0 {
            break;
        }
    }
    i -= 2;
    buf[i] = b'0';
    buf[i + 1] = b'x';
    &buf[i..]
}

/// The signal report's head. Async-signal-safe: no allocation, only `put` calls. `comm` is the
/// sender's process name, empty when unknown.
pub fn write_signal_report(put: &mut dyn FnMut(&[u8]), facts: &SignalFacts, comm: &[u8]) {
    let mut buf = [0u8; 24];
    let stop = STOP_SIGNALS.contains(&facts.signal);
    put(if stop {
        b"# roomia-app crash report: stopped by a signal\n\n- Signal: "
    } else {
        b"# roomia-app crash report: fatal signal\n\n- Signal: "
    });
    put(signal_name(facts.signal));
    put(b" (");
    put(format_dec(i64::from(facts.signal), &mut buf));
    put(b")\n- si_code: ");
    put(format_dec(i64::from(facts.code), &mut buf));
    let meaning = code_name(facts.signal, facts.code);
    if !meaning.is_empty() {
        put(b" (");
        put(meaning);
        put(b")");
    }
    put(b"\n- Sender: ");
    match facts.sender {
        Some((pid, uid)) => {
            put(b"pid ");
            put(format_dec(i64::from(pid), &mut buf));
            if pid == facts.own_pid {
                put(b" (this process)");
            } else if !comm.is_empty() {
                put(b" (");
                put(comm);
                put(b")");
            }
            put(b", uid ");
            put(format_dec(i64::from(uid), &mut buf));
        }
        None => put(b"none, raised by the kernel"),
    }
    if let Some(addr) = facts.addr {
        put(b"\n- Fault address: ");
        put(format_hex(addr as u64, &mut buf));
    }
    put(b"\n- Unix time: ");
    put(format_dec(facts.unix_s, &mut buf));
    put(b"\n");
}

/// Reads `/proc/<pid>/comm` into `out` with open and read only; returns the name without the
/// newline, or an empty slice.
fn read_comm(pid: libc::pid_t, out: &mut [u8; 64]) -> &[u8] {
    let mut path = [0u8; 48];
    let mut digits = [0u8; 24];
    let mut len = 0;
    for part in [
        b"/proc/".as_slice(),
        format_dec(i64::from(pid), &mut digits),
        b"/comm\0",
    ] {
        path[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    }
    // SAFETY: `path` is NUL-terminated; `out` outlives the read.
    let n = unsafe {
        let fd = libc::open(path.as_ptr().cast(), libc::O_RDONLY);
        if fd < 0 {
            return &[];
        }
        let n = libc::read(fd, out.as_mut_ptr().cast(), out.len());
        libc::close(fd);
        n
    };
    let n = usize::try_from(n).unwrap_or(0);
    let end = out[..n].iter().position(|b| *b == b'\n').unwrap_or(n);
    &out[..end]
}

/// Async-signal-safe: only open, read, write, close, clock_gettime, sigaction and raise, plus
/// reads of data built before install.
extern "C" fn on_signal(signal: libc::c_int, info: *mut libc::siginfo_t, _ctx: *mut libc::c_void) {
    if let Some(data) = SIGNAL_DATA.get() {
        // SAFETY: the kernel passes a valid siginfo_t with SA_SIGINFO; the union field read
        // matches si_code (a sender for codes <= 0, a fault address for CPU faults).
        let (code, sender, addr) = unsafe {
            if info.is_null() {
                (0, None, None)
            } else {
                let code = (*info).si_code;
                let fault = FATAL_SIGNALS.contains(&signal) && signal != libc::SIGABRT;
                let sender = (code <= 0).then(|| ((*info).si_pid(), (*info).si_uid()));
                let addr = (code > 0 && code != libc::SI_KERNEL && fault)
                    .then(|| (*info).si_addr() as usize);
                (code, sender, addr)
            }
        };
        let mut now: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: clock_gettime is async-signal-safe and writes into `now`.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) };
        let facts = SignalFacts {
            signal,
            code,
            sender,
            addr,
            // SAFETY: getpid is async-signal-safe.
            own_pid: unsafe { libc::getpid() },
            unix_s: now.tv_sec,
        };
        let mut comm_buf = [0u8; 64];
        let comm = match sender {
            Some((pid, _)) if pid > 0 && pid != facts.own_pid => read_comm(pid, &mut comm_buf),
            _ => &[],
        };
        // SAFETY: paths are NUL-terminated; each buffer outlives its write call.
        unsafe {
            let fd = libc::open(
                data.path.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o644,
            );
            if fd >= 0 {
                let mut put = |bytes: &[u8]| {
                    libc::write(fd, bytes.as_ptr().cast(), bytes.len());
                };
                write_signal_report(&mut put, &facts, comm);
                put(b"- Heartbeat file: ");
                put(data.heartbeat.as_bytes());
                put(b"\n\n## Last heartbeat\n\n```json\n");
                let beat = libc::open(data.heartbeat.as_ptr(), libc::O_RDONLY);
                if beat >= 0 {
                    let mut chunk = [0u8; 1024];
                    for _ in 0..32 {
                        let n = libc::read(beat, chunk.as_mut_ptr().cast(), chunk.len());
                        if n <= 0 {
                            break;
                        }
                        put(&chunk[..n as usize]);
                    }
                    libc::close(beat);
                }
                put(b"\n```\n");
                libc::close(fd);
            }
        }
    }
    // SAFETY: sigaction and raise are async-signal-safe. SA_RESETHAND already restored the
    // default action; setting it again makes that explicit for the stop signals. The raise then
    // ends the process the usual way, with the usual exit status.
    unsafe {
        if STOP_SIGNALS.contains(&signal) {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        libc::raise(signal);
    }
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
        let names: Vec<_> = ring.snapshot().into_iter().map(|(_, t)| t).collect();
        assert_eq!(names, ["c", "d", "e"]);
        assert_eq!(ring.last(), Some("e"));
        assert_eq!(Ring::new(2).last(), None);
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
            r#"{"pid":4242,"started":"2026-12-12T10:00:00+00:00","version":"0.1","boot_id":"b1"}"#,
        )
        .unwrap();
        fs::write(
            &beat,
            r#"{"pid":4242,"time":"2026-12-12T10:05:00+00:00","last_event":"room reload","ac":false,"nvidia":{"0000:01:00.0":"suspended"},"events":["+5 ms: start"]}"#,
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
        assert!(text.contains("- NVIDIA runtime_status: 0000:01:00.0 suspended"));
        assert!(text.contains("- +5 ms: start"));
        assert!(text.contains("- Boot: same boot as now"));
        assert!(text.contains("got SIGKILL"));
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
        assert!(text.contains("(no heartbeat file)"));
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
        assert!(empty.contains("(no matching lines)"));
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
    fn numbers_format_without_allocation() {
        let mut buf = [0u8; 24];
        assert_eq!(format_dec(0, &mut buf), b"0");
        assert_eq!(format_dec(-6, &mut buf), b"-6");
        assert_eq!(format_dec(i64::MIN, &mut buf), b"-9223372036854775808");
        assert_eq!(format_hex(0, &mut buf), b"0x0");
        assert_eq!(format_hex(u64::MAX, &mut buf), b"0xffffffffffffffff");
    }

    #[test]
    fn the_signal_report_names_sender_and_code() {
        let mut out = Vec::new();
        let facts = SignalFacts {
            signal: libc::SIGTERM,
            code: libc::SI_USER,
            sender: Some((1234, 1000)),
            addr: None,
            own_pid: 99,
            unix_s: 1_700_000_000,
        };
        write_signal_report(&mut |b| out.extend_from_slice(b), &facts, b"Hyprland");
        let text = String::from_utf8(out).unwrap();
        for want in [
            "# roomia-app crash report: stopped by a signal",
            "- Signal: SIGTERM (15)",
            "- si_code: 0 (SI_USER, sent with kill())",
            "- Sender: pid 1234 (Hyprland), uid 1000",
            "- Unix time: 1700000000",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
        let mut out = Vec::new();
        let facts = SignalFacts {
            signal: libc::SIGSEGV,
            code: 1,
            sender: None,
            addr: Some(0x10),
            ..facts
        };
        write_signal_report(&mut |b| out.extend_from_slice(b), &facts, b"");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("crash report: fatal signal"));
        assert!(text.contains("- si_code: 1 (SEGV_MAPERR, address not mapped)"));
        assert!(text.contains("- Sender: none, raised by the kernel"));
        assert!(text.contains("- Fault address: 0x10"));
    }

    #[test]
    fn read_comm_reads_this_process_name() {
        let mut buf = [0u8; 64];
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() };
        assert!(!read_comm(pid, &mut buf).is_empty());
        assert!(read_comm(-1, &mut buf).is_empty());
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
            when: "now".into(),
            events: vec![(5, "room reload".into())],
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
