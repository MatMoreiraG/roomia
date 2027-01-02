use std::{
    sync::{Mutex, mpsc},
    time::SystemTime,
};

use chrono::DateTime;

use super::*;

/// Up to `max_lines` trailing lines of `text`, then at most [`EXCERPT_CHARS`] trailing
/// characters. The flag says whether anything was cut.
pub fn excerpt(text: &str, max_lines: usize) -> (String, bool) {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut out = lines[start..].join("\n");
    let mut truncated = start > 0;
    let chars = out.chars().count();
    if chars > EXCERPT_CHARS {
        let cut = out
            .char_indices()
            .nth(chars - EXCERPT_CHARS)
            .map_or(out.len(), |(index, _)| index);
        out.drain(..cut);
        truncated = true;
    }
    (out, truncated)
}

pub(super) fn state_name(state: TestState) -> &'static str {
    match state {
        TestState::Passed => "passed",
        TestState::PassedOnRetry => "passed_on_retry",
        TestState::Failed => "failed",
        TestState::TimedOut => "timed_out",
        TestState::Skipped => "skipped",
        TestState::Unverified => "unverified",
    }
}

pub(super) fn describe(candidate: &Candidate) -> String {
    match candidate {
        Candidate::UpToDate => "up to date".into(),
        Candidate::FastForward(sha) => format!("fast-forward to {sha}"),
        Candidate::Merge(sha) => format!("merge commit {sha}"),
        Candidate::Conflict(paths) => format!("conflict in {}", paths.join(", ")),
    }
}

pub(super) fn testing_phase(cmd: &TestCmd) -> String {
    let detail = if cmd.folder.as_os_str().is_empty() || cmd.folder == Path::new(".") {
        std::borrow::Cow::Borrowed(cmd.command.as_str())
    } else {
        cmd.folder.to_string_lossy()
    };
    let detail: String = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    if detail.is_empty() {
        "testing".into()
    } else {
        format!("testing {detail}")
    }
}

pub(super) fn display_folder(folder: &Path) -> String {
    if folder.as_os_str().is_empty() {
        ".".into()
    } else {
        folder.display().to_string()
    }
}

pub(super) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Job ids as `Jobs` accepts them, so an id never escapes the queue or jobs directory.
pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Cancellation of the job whose entry is being handled: the job record says cancelled
/// (`Jobs::cancel` on a merging job), or, for the process's own job, the runner got the stop
/// signal. For an adopted entry (`own` is false) it is also the leader closing or dismissing the
/// job (#343); a process's own job can read as done because a recovery landed it.
pub(super) struct Cancel<'a> {
    pub(super) room: &'a Path,
    pub(super) id: &'a str,
    pub(super) own: bool,
}

impl Cancel<'_> {
    pub(super) fn requested(&self) -> bool {
        (self.own && jobs::cancellable() && jobs::check_cancelled().is_err())
            || jobs::cancelled_record(self.room, self.id)
            || (!self.own && jobs::closed_record(self.room, self.id))
    }
}

/// `jobs/<id>.merge.log` in the job's room: every step, and the output of each test command.
pub(super) struct MergeLog {
    pub(super) path: PathBuf,
}

impl MergeLog {
    pub(super) fn new(room: &Room, id: &str) -> Self {
        Self::at(room.path(), id)
    }

    /// [`MergeLog::new`] for a room folder that cannot be opened as a room.
    pub(super) fn at(room: &Path, id: &str) -> Self {
        let name = if valid_id(id) { id } else { "invalid-id" };
        Self {
            path: room.join("jobs").join(format!("{name}.merge.log")),
        }
    }

    pub(super) fn line(&self, text: impl AsRef<str>) {
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        self.raw(&format!("{stamp} {}\n", text.as_ref()));
    }

    pub(super) fn raw(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let _ = (|| -> io::Result<()> {
            if let Some(parent) = self.path.parent() {
                roomia_platform::fs::create_private_dir(parent)?;
            }
            let mut file = roomia_platform::fs::open_private_append(&self.path, true)?;
            file.write_all(text.as_bytes())?;
            if !text.ends_with('\n') {
                file.write_all(b"\n")?;
            }
            Ok(())
        })();
    }
}

/// The reason files of the merges this `job-run` process holds; empty in every other process.
static HELD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// A recorded reason is cut to this many characters.
const REASON_CHARS: usize = 500;
/// How often a process touches its queue entry to say it is alive.
const BEAT: Duration = Duration::from_secs(10);

/// `jobs/<id>.end.log`, beside the merge log: one `runner PID why` line for each thing known
/// about the end of a runner of the job. The recovery of its queue entry quotes them.
fn end_path(room: &Path, id: &str) -> PathBuf {
    let name = if valid_id(id) { id } else { "invalid-id" };
    room.join("jobs").join(format!("{name}.end.log"))
}

fn append_end(path: PathBuf, pid: u32, why: &str) {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let why: String = why.chars().take(REASON_CHARS).collect();
    MergeLog { path }.raw(&format!("runner {pid} {why}\n"));
}

/// Records why the runner `pid` of job `id` ended, as someone else saw it.
pub(crate) fn note_runner_end(room: &Path, id: &str, pid: u32, why: &str) {
    append_end(end_path(room, id), pid, why);
}

/// What was recorded about the end of runner `pid` of job `id`.
pub(super) fn recorded_end(room: &Path, id: &str, pid: u32) -> Option<String> {
    let text = fs::read_to_string(end_path(room, id)).ok()?;
    let prefix = format!("runner {pid} ");
    let lines: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .collect();
    (!lines.is_empty()).then(|| lines.join("; "))
}

fn hold(held: &mut Vec<PathBuf>, path: PathBuf) {
    // Best effort: without the handlers the parent still records the signal.
    let _ = roomia_platform::process::record_fatal_signals(&path);
    held.push(path);
}

/// Called once by the `job-run` process of job `id`: from now on a panic, a catchable signal
/// and [`runner_ended`] are recorded for the merges it holds.
pub fn watch_runner(room: &Room, id: &str) {
    if let Ok(mut held) = HELD.lock() {
        hold(&mut held, end_path(room.path(), id));
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        runner_ended(&format!("panicked: {info}"));
        previous(info);
    }));
}

/// A watched runner took over the entry of job `id`, so its end is recorded for that job too.
pub(super) fn also_watch(room: &Room, id: &str) {
    let path = end_path(room.path(), id);
    if let Ok(mut held) = HELD.lock()
        && !held.is_empty()
        && !held.contains(&path)
    {
        hold(&mut held, path);
    }
}

/// Records why this runner is ending. It never waits, and does nothing unless watched.
pub fn runner_ended(why: &str) {
    if let Ok(held) = HELD.try_lock() {
        for path in held.iter() {
            append_end(path.clone(), process::id(), why);
        }
    }
}

/// Sets the modification time of the queue entry at `path`; a removed entry is not created.
pub(super) fn touch(path: &Path, time: SystemTime) {
    let _ = OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(time));
}

/// Touches the entry at `path` every [`BEAT`] on a thread of its own until the returned sender
/// is dropped, so whoever recovers it can say when its owner was last alive.
pub(super) fn heartbeat(path: PathBuf) -> mpsc::Sender<()> {
    let (stop, stopped) = mpsc::channel::<()>();
    thread::spawn(move || {
        while stopped.recv_timeout(BEAT) == Err(mpsc::RecvTimeoutError::Timeout) {
            touch(&path, SystemTime::now());
        }
    });
    stop
}

/// When the owner of the entry at `path` last wrote or touched it.
pub(super) fn last_seen(path: &Path) -> Option<String> {
    let time = fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Secs, true))
}
