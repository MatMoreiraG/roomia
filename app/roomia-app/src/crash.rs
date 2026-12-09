//! Crash evidence at near-zero cost: a panic hook, a run marker, a heartbeat, a rotated log and
//! fatal-signal handlers. Everything lands in `$XDG_STATE_HOME/roomia` (default
//! `~/.local/state/roomia`). See `docs/crash-report.md` for the report format.
//!
//! Call [`init`] once from `main`, after `gpu::prepare` (which must run before any thread
//! starts), and [`finish`] on a clean exit. Other code calls [`event`] and [`set_room`].

use std::{
    collections::VecDeque,
    ffi::CString,
    fs,
    io::{Read, Write},
    os::fd::FromRawFd,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, Utc};

const RING_EVENTS: usize = 50;
const KEEP_CRASHES: usize = 20;
const LOG_LIMIT: u64 = 5 * 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(5);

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
    for (at, text) in &report.events {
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
fn marker_pid(text: &str) -> Option<u32> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()?
        .get("pid")?
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
}

/// If `marker` names a dead process, writes a crash file under `crashes` and returns its path.
/// The marker is left for the caller to overwrite.
pub fn check_stale_marker(
    marker: &Path,
    heartbeat: &Path,
    crashes: &Path,
    alive: impl Fn(u32) -> bool,
    now: DateTime<Local>,
) -> Option<PathBuf> {
    let text = fs::read_to_string(marker).ok()?;
    let pid = marker_pid(&text);
    if pid.is_some_and(&alive) {
        return None;
    }
    let beat = fs::read_to_string(heartbeat).unwrap_or_else(|_| "no heartbeat file".to_owned());
    let mut body =
        String::from("# roomia-app crash report: previous run ended without a clean exit\n\n");
    body.push_str(&format!("- When found: {}\n", now.to_rfc3339()));
    body.push_str(&format!("- Run marker: {}\n", text.trim()));
    body.push_str(&format!("- Last heartbeat: {}\n", beat.trim()));
    body.push_str(
        "\nNo panic was recorded, so this was likely a kill, a power loss or a fatal signal.\n",
    );
    let _ = fs::create_dir_all(crashes);
    let path = crashes.join(format!("{}-stale.md", stamp(now)));
    fs::write(&path, body).ok()?;
    prune(crashes, KEEP_CRASHES);
    Some(path)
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

struct Global {
    dir: PathBuf,
    start: Instant,
    ring: Mutex<Ring>,
    room: Mutex<String>,
}

static GLOBAL: OnceLock<Global> = OnceLock::new();
/// Signal-handler data (NUL-terminated crash file path, message tail), built before install.
static SIGNAL_PATHS: OnceLock<(CString, Vec<u8>)> = OnceLock::new();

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

fn heartbeat_json(global: &Global) -> String {
    serde_json::json!({
        "pid": std::process::id(),
        "time": Utc::now().to_rfc3339(),
        "uptime_s": global.start.elapsed().as_secs(),
        "rss_kib": rss_kib(),
        "last_event": global.ring.try_lock().ok().and_then(|r| r.last().map(str::to_owned)),
    })
    .to_string()
}

fn pid_alive(pid: u32) -> bool {
    pid != std::process::id() && Path::new("/proc").join(pid.to_string()).exists()
}

/// Installs everything. Does nothing on a second call or without a state folder.
pub fn init() {
    let Some(dir) = state_dir() else {
        return;
    };
    let _ = fs::create_dir_all(dir.join("crashes"));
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
    check_stale_marker(
        &marker,
        &heartbeat,
        &dir.join("crashes"),
        pid_alive,
        Local::now(),
    );
    let _ = fs::write(
        &marker,
        serde_json::json!({
            "pid": std::process::id(),
            "started": Utc::now().to_rfc3339(),
            "version": env!("CARGO_PKG_VERSION"),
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
    install_signals(&dir, &heartbeat);

    let _ = std::thread::Builder::new()
        .name("heartbeat".into())
        .spawn(move || {
            loop {
                let _ = fs::write(&heartbeat, heartbeat_json(global));
                std::thread::sleep(HEARTBEAT);
            }
        });
}

/// Call on a clean exit: removes the run marker.
pub fn finish() {
    event("clean exit");
    if let Some(global) = GLOBAL.get() {
        let _ = fs::remove_file(global.dir.join("app-run.json"));
    }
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

fn install_signals(dir: &Path, heartbeat: &Path) {
    let file = dir
        .join("crashes")
        .join(format!("{}-signal.md", stamp(Local::now())));
    let (Ok(path), Some(beat)) = (
        CString::new(file.as_os_str().as_encoded_bytes()),
        heartbeat.to_str(),
    ) else {
        return;
    };
    let mut tail = b"\n- Last heartbeat file: ".to_vec();
    tail.extend_from_slice(beat.as_bytes());
    tail.extend_from_slice(b"\n");
    if SIGNAL_PATHS.set((path, tail)).is_err() {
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
        action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESETHAND | libc::SA_ONSTACK;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Async-signal-safe: only open, write, close and raise, plus reads of data built before install.
extern "C" fn on_signal(signal: libc::c_int) {
    if let Some((path, tail)) = SIGNAL_PATHS.get() {
        let name: &[u8] = match signal {
            libc::SIGSEGV => b"SIGSEGV",
            libc::SIGBUS => b"SIGBUS",
            _ => b"SIGABRT",
        };
        // SAFETY: the path is NUL-terminated; each buffer outlives its write call.
        unsafe {
            let fd = libc::open(
                path.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o644,
            );
            if fd >= 0 {
                let put = |bytes: &[u8]| {
                    libc::write(fd, bytes.as_ptr().cast(), bytes.len());
                };
                put(b"# roomia-app crash report: fatal signal\n\n- Signal: ");
                put(name);
                put(tail);
                libc::close(fd);
            }
        }
    }
    // SA_RESETHAND restored the default action, so this ends the process the usual way.
    // SAFETY: raise is async-signal-safe.
    unsafe { libc::raise(signal) };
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
        fs::write(&marker, r#"{"pid":4242,"started":"t","version":"0.1"}"#).unwrap();
        fs::write(&beat, r#"{"last_event":"room reload"}"#).unwrap();
        let path = check_stale_marker(&marker, &beat, &crashes, |_| false, Local::now()).unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("previous run ended without a clean exit"));
        assert!(text.contains("room reload"));
    }

    #[test]
    fn a_live_pid_or_no_marker_gives_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("app-run.json");
        let beat = dir.path().join("hb.json");
        let crashes = dir.path().join("crashes");
        assert!(check_stale_marker(&marker, &beat, &crashes, |_| false, Local::now()).is_none());
        fs::write(&marker, r#"{"pid":7}"#).unwrap();
        assert!(check_stale_marker(&marker, &beat, &crashes, |p| p == 7, Local::now()).is_none());
        assert!(!crashes.exists());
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
