//! The leaders running in each room, wherever started.
//!
//! `roomia lead` writes one record per run under `$XDG_STATE_HOME/roomia/leaders/` (default
//! `~/.local/state/roomia/leaders/`) and removes it when its CLI exits. A record names the room, account and program,
//! the CLI's process id and start time, and the session id when reported or recoverable from the program's session
//! store. The CLI also gets a random run id ([`RUN_VAR`]); a process is the recorded leader only if its start time
//! matches and its environment carries that run id, so a reused process id is never taken for the leader. A record
//! whose process is gone is stale: readers ignore it and the next `roomia lead` removes it.
//!
//! [`end`] signals a leader only after that check, via a process file descriptor opened before the check, so the
//! signal never reaches a process that took the id afterwards. macOS and Windows differ: see [`end`].

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{registry::RoomPaths, state};

mod leftovers;
pub use leftovers::{
    Leftovers, ProcessDetails, Resume, check_leftovers, end_and_check, end_for_resume,
    filter_leftovers,
};
mod history;
pub use history::{
    HistoryMoveJournal, LastSession, commit_history_move, forget_history_located, last_session,
    last_session_located, remember_exit, remember_start, repair_history_located,
    rollback_history_move, saved_rooms_located, sessions_for, sessions_for_located,
    stage_history_move,
};

/// The environment variable that carries a leader run's id into its CLI.
pub const RUN_VAR: &str = "ROOMIA_LEADER_RUN";

/// Larger files are not records written here.
const MAX_RECORD_BYTES: u64 = 64 * 1024;

/// One running leader, as `roomia lead` recorded it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The room folder (canonical).
    pub room: PathBuf,
    /// The account, as the user named it to `roomia lead`.
    pub account: String,
    /// The program (`claude`, `codex`...).
    pub program: String,
    /// The CLI's process.
    pub pid: u32,
    /// The CLI's start time in clock ticks after boot (`/proc/PID/stat` field 22).
    pub birth: Option<u64>,
    /// The `roomia lead` process that waits for the CLI and removes this record.
    pub wrapper: u32,
    /// The run id in the CLI's environment ([`RUN_VAR`]).
    pub run: String,
    /// The program's session id, when roomia set it, the program reported it, or roomia
    /// recovered it.
    #[serde(default)]
    pub session: Option<String>,
    /// The session's transcript, when the program reported it (Claude Code's status line).
    #[serde(default)]
    pub transcript: Option<PathBuf>,
    /// The folder the CLI runs in.
    pub workspace: PathBuf,
    pub started: DateTime<Utc>,
    /// The session this run resumed, if any, and whether it is a branch of it.
    #[serde(default)]
    pub resumed: Option<String>,
    #[serde(default)]
    pub fork: bool,
    /// Whether this run resumed a session picked in the program's own list (`--resume` without
    /// an id), so roomia does not know which one it is.
    #[serde(default)]
    pub picked: bool,
    /// The room's identity marker when the leader started, so the record still names the room
    /// after its folder moves.
    #[serde(default)]
    pub room_id: Option<String>,
}

/// What a record's process is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Liveness {
    /// The recorded process runs: same start time, and its environment carries the run id.
    Running,
    /// The process exited, or its id now belongs to another process.
    Gone,
    /// A process with the recorded id and start time runs but its environment cannot be read
    /// (another user, or a system without `/proc`); never signalled.
    Unverified(String),
}

/// A record with its file and what its process is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    pub record: Record,
    pub liveness: Liveness,
}

/// The folder under the state directory where leader records are kept.
pub fn directory() -> Result<PathBuf> {
    Ok(state::base_path()?.join("leaders"))
}

fn room_key(room: &Path) -> String {
    state::path_digest(&canonical(room))[..32].to_owned()
}

fn canonical(path: &Path) -> PathBuf {
    roomia_platform::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The file for `record` in `dir`.
pub fn record_path(dir: &Path, record: &Record) -> PathBuf {
    dir.join(format!("{}-{}.json", room_key(&record.room), record.run))
}

/// Write `record` in `dir` (created private if missing). Returns its file.
pub fn write(dir: &Path, record: &Record) -> Result<PathBuf> {
    private_dir(dir)?;
    let path = record_path(dir, record);
    crate::room::atomic_write(&path, &serde_json::to_vec_pretty(record)?)?;
    Ok(path)
}

fn private_dir(dir: &Path) -> Result<()> {
    roomia_platform::fs::create_private_dir(dir)
        .with_context(|| format!("could not create {}", dir.display()))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Every record in `dir`, with its liveness. Reads only.
pub fn all_in(dir: &Path) -> Vec<Found> {
    let mut found: Vec<Found> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| {
            let record = read_json::<Record>(&path)?;
            let liveness = liveness(&record);
            Some(Found {
                path,
                record,
                liveness,
            })
        })
        .collect();
    found.sort_by(|a, b| (a.record.started, &a.record.run).cmp(&(b.record.started, &b.record.run)));
    found
}

/// The leaders of each room whose process still runs (verified or not), oldest first. Reads
/// only; stale records are left out, not removed.
pub fn running_in(dir: &Path) -> BTreeMap<PathBuf, Vec<Found>> {
    running(dir, None)
}

/// Running leaders indexed by verified current rooms, with their launch folders resolved.
pub fn running_located(dir: &Path, paths: &RoomPaths) -> BTreeMap<PathBuf, Vec<Found>> {
    running(dir, Some(paths))
}

fn running(dir: &Path, paths: Option<&RoomPaths>) -> BTreeMap<PathBuf, Vec<Found>> {
    let mut rooms: BTreeMap<PathBuf, Vec<Found>> = BTreeMap::new();
    for mut found in all_in(dir)
        .into_iter()
        .filter(|found| found.liveness != Liveness::Gone)
    {
        if let Some(paths) = paths {
            match paths.saved(&found.record.room) {
                Ok(Some(location)) => {
                    found.record.workspace = location.remap_path(&found.record.workspace);
                    found.record.room = location.room;
                }
                Ok(None) => found.record.room = canonical(&found.record.room),
                Err(_) => continue,
            }
        }
        rooms
            .entry(found.record.room.clone())
            .or_default()
            .push(found);
    }
    rooms
}

/// The running leaders of `room` in `dir`, oldest first.
pub fn running_for(dir: &Path, room: &Path) -> Vec<Found> {
    let room = canonical(room);
    all_in(dir)
        .into_iter()
        .filter(|found| found.liveness != Liveness::Gone && canonical(&found.record.room) == room)
        .collect()
}

/// A leader that keeps a room from being renamed: its process still runs, verified or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockingLeader {
    pub pid: u32,
    pub wrapper: u32,
    pub account: String,
    pub program: String,
    pub run: String,
    pub session: Option<String>,
    pub workspace: PathBuf,
    pub liveness: Liveness,
}

/// Whether `record` belongs to the room now at `room` (canonical). When both the record and the
/// room name a room id they must agree; a record with no room id still matches by path. The same
/// room id, the same path, or a recorded path the room registry maps to it.
fn same_room(record: &Record, room: &Path, room_id: Option<&str>, paths: &RoomPaths) -> bool {
    let current = room_id
        .map(str::to_owned)
        .or_else(|| paths.current(room).map(|location| location.id.to_string()));
    if let (Some(current), Some(saved)) = (current.as_deref(), record.room_id.as_deref()) {
        return current == saved;
    }
    if canonical(&record.room) == room {
        return true;
    }
    matches!(paths.saved(&record.room), Ok(Some(location)) if location.room == room)
}

/// `found` with its room and folder as they are now, when the registry knows the room moved.
fn locate_found(mut found: Found, room: &Path, paths: &RoomPaths) -> Found {
    if let Ok(Some(location)) = paths.saved(&found.record.room) {
        found.record.workspace = location.remap_path(&found.record.workspace);
        found.record.room = location.room;
    } else if canonical(&found.record.room) != room {
        found.record.room = room.to_owned();
    }
    found
}

/// The running leaders of the room now at `room`, including those that started before it
/// moved, with their room and folder as they are now. Oldest first.
pub fn running_for_located(
    dir: &Path,
    room: &Path,
    room_id: Option<&str>,
    paths: &RoomPaths,
) -> Vec<Found> {
    let room = canonical(room);
    all_in(dir)
        .into_iter()
        .filter(|found| found.liveness != Liveness::Gone)
        .filter(|found| same_room(&found.record, &room, room_id, paths))
        .map(|found| locate_found(found, &room, paths))
        .collect()
}

/// The record of run `run` in the room now at `room`, running or not.
pub fn find_run_located(
    dir: &Path,
    room: &Path,
    room_id: Option<&str>,
    run: &str,
    paths: &RoomPaths,
) -> Option<Found> {
    let room = canonical(room);
    all_in(dir)
        .into_iter()
        .find(|found| found.record.run == run && same_room(&found.record, &room, room_id, paths))
        .map(|found| locate_found(found, &room, paths))
}

/// Where the room a leader recorded as `room` (with `room_id`, when known) is now, by its
/// recorded path or its identity.
pub fn locate_room(
    room: &Path,
    room_id: Option<&str>,
    paths: &RoomPaths,
) -> Option<crate::room_locator::RoomLocation> {
    if let Ok(Some(location)) = paths.saved(room) {
        return Some(location);
    }
    let id = crate::room_identity::RoomId::parse(room_id?)?;
    paths.locate(&id).ok()
}

/// Every leader whose process still runs (verified or not) in the room now at `room`. A managed
/// rename refuses to start while this is not empty, and leaves the records as they are.
pub fn blocking_for(
    dir: &Path,
    room: &Path,
    room_id: Option<&str>,
    paths: &RoomPaths,
) -> Vec<BlockingLeader> {
    running_for_located(dir, room, room_id, paths)
        .into_iter()
        .map(|found| BlockingLeader {
            pid: found.record.pid,
            wrapper: found.record.wrapper,
            account: found.record.account,
            program: found.record.program,
            run: found.record.run,
            session: found.record.session,
            workspace: found.record.workspace,
            liveness: found.liveness,
        })
        .collect()
}

/// The folder a leader of `room` runs in. The root is the room's verified workspace binding
/// (the room folder itself for a room without a workspace); a room whose configured workspace
/// is not its verified binding is refused. `candidate` (a saved or current folder, which may lie
/// outside the workspace, as a leader starts wherever its shell is) is moved across the verified
/// old and new workspace roots only, and must exist. Without a candidate, the root.
pub fn resolve_leader_cwd(
    room: &crate::room::Room,
    candidate: Option<&Path>,
    paths: Option<&RoomPaths>,
) -> Result<PathBuf> {
    let read;
    let paths = match paths {
        Some(paths) => paths,
        None => {
            read = RoomPaths::read();
            &read
        }
    };
    let room_path = canonical(room.path());
    let configured = canonical(&room.workspace());
    let (root, previous) = match paths.current(&room_path) {
        Some(location) => {
            anyhow::ensure!(
                configured == location.workspace || configured == location.recorded_workspace,
                "the room's workspace {} is not its verified workspace {}; the workspace binding \
                 is unverified",
                configured.display(),
                location.workspace.display()
            );
            (location.workspace, Some(location.recorded_workspace))
        }
        // A room without a workspace runs its leader in the room folder.
        None if configured == room_path => (room_path, None),
        // A room the registry has no binding for (made before room identities): its configured
        // workspace, which must exist.
        None => {
            anyhow::ensure!(
                configured.is_dir(),
                "the room's workspace {} is missing or inaccessible",
                configured.display()
            );
            (configured, None)
        }
    };
    let Some(candidate) = candidate else {
        return Ok(root);
    };
    let mut candidate = candidate.to_owned();
    if let Some(old) = previous.filter(|old| *old != root)
        && !candidate.starts_with(&root)
        && let Ok(relative) = candidate.strip_prefix(&old)
    {
        candidate = root.join(relative);
    }
    let resolved = roomia_platform::fs::canonicalize(&candidate).with_context(|| {
        format!(
            "the leader's folder {} is missing or inaccessible",
            candidate.display()
        )
    })?;
    anyhow::ensure!(
        resolved.is_dir(),
        "the leader's folder {} is not a folder",
        resolved.display()
    );
    Ok(resolved)
}

/// Remove the records in `dir` whose process is gone. Returns how many were removed.
pub fn sweep(dir: &Path) -> usize {
    all_in(dir)
        .into_iter()
        .filter(|found| found.liveness == Liveness::Gone)
        .filter(|found| fs::remove_file(&found.path).is_ok())
        .count()
}

/// Whether `record`'s process still runs, checked by start time and run id.
pub fn liveness(record: &Record) -> Liveness {
    process::liveness(record.pid, record.birth, &record.run)
}

/// The start time of `pid`, for a new record.
pub fn birth(pid: u32) -> Option<u64> {
    crate::jobs::process_birth(pid)
}

/// Wait up to `limit` until a process just started with `run` in its environment shows it, so
/// its record can be checked at once. Returns whether it does.
pub fn wait_started(pid: u32, birth: Option<u64>, run: &str, limit: Duration) -> bool {
    if birth.is_none() || run.is_empty() {
        return false;
    }
    let mut verified = false;
    wait_until(limit, || {
        // During exec, /proc can expose a nonempty environment before the new marker is visible.
        // Keep waiting while the same process exists, and use the successful observation itself.
        verified = process::liveness(pid, birth, run) == Liveness::Running;
        verified || self::birth(pid) != birth
    });
    verified
}

/// A new random run id (32 hex digits).
pub fn new_run_id() -> String {
    let mut bytes = [0_u8; 16];
    random_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A new random (version 4) UUID, for a program that takes its session id from the caller.
pub fn new_session_uuid() -> String {
    let mut bytes = [0_u8; 16];
    random_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn random_bytes(bytes: &mut [u8]) {
    if roomia_platform::random::fill(bytes).is_ok() {
        return;
    }
    // Without a system random source: the clock and process id, enough to tell runs apart.
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default()
        ^ (u128::from(std::process::id()) << 64);
    for (ix, byte) in bytes.iter_mut().enumerate() {
        *byte = (seed >> ((ix % 16) * 8)) as u8 ^ (ix as u8).wrapping_mul(151);
    }
}

/// Record a session change the program reported (Claude Code's status line) for the running
/// leader that is an ancestor of `pid`. Also saves the last session if it has not been recorded
/// yet. Returns whether the running record or its history was updated.
pub fn report_session(
    dir: &Path,
    pid: u32,
    session: &str,
    transcript: Option<&Path>,
) -> Result<bool> {
    let ancestors = process::ancestors(pid);
    for found in all_in(dir) {
        if found.liveness != Liveness::Running || !ancestors.contains(&found.record.pid) {
            continue;
        }
        return history::report(dir, found, session, transcript);
    }
    Ok(false)
}

/// Whether a leader looks in the middle of a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    /// It looks busy, with the evidence.
    Busy(String),
    /// Nothing suggests it is replying, with what was checked.
    Idle(String),
    /// Neither could be read.
    Unknown(String),
}

/// Share of the sample time the leader's processes must use for it to count as busy.
const BUSY_CPU_PERCENT: u64 = 10;
/// A transcript written this recently means a reply is likely in progress.
const BUSY_TRANSCRIPT: Duration = Duration::from_secs(15);

/// Look at `record`'s leader for `sample`: the processor time its process tree uses, and the
/// age of its transcript when known. An estimate: a leader waiting on its model's first token
/// uses little processor time.
pub fn activity(record: &Record, sample: Duration) -> Activity {
    if liveness(record) == Liveness::Gone {
        return Activity::Idle("it is no longer running".into());
    }
    let transcript_age = record
        .transcript
        .as_deref()
        .and_then(|path| fs::metadata(path).ok()?.modified().ok()?.elapsed().ok());
    if let Some(age) = transcript_age.filter(|age| *age < BUSY_TRANSCRIPT) {
        return Activity::Busy(format!(
            "its conversation file changed {} s ago",
            age.as_secs()
        ));
    }
    let before = process::tree_cpu_ms(record.pid);
    thread::sleep(sample);
    let after = process::tree_cpu_ms(record.pid);
    let sample_ms = sample.as_millis().max(1) as u64;
    match (before, after) {
        (Some(before), Some(after)) => {
            let used = after.saturating_sub(before);
            if used * 100 >= sample_ms * BUSY_CPU_PERCENT {
                Activity::Busy(format!(
                    "it used {used} ms of processor time in the last {sample_ms} ms"
                ))
            } else {
                let file = match transcript_age {
                    Some(age) => format!(", conversation file unchanged for {} s", age.as_secs()),
                    None => String::new(),
                };
                Activity::Idle(format!(
                    "{used} ms of processor time in the last {sample_ms} ms{file}"
                ))
            }
        }
        _ => Activity::Unknown("its processor use could not be read".into()),
    }
}

/// Timing of [`end`].
#[derive(Clone, Copy, Debug)]
pub struct Grace {
    /// After `SIGHUP` (a terminal closing), before `SIGTERM`.
    pub hangup: Duration,
    /// After `SIGTERM`, before `SIGKILL`.
    pub term: Duration,
    /// After `SIGKILL`.
    pub kill: Duration,
    /// For the processes the leader started that still carry its run id.
    pub children: Duration,
}

impl Default for Grace {
    fn default() -> Self {
        Self {
            hangup: Duration::from_secs(3),
            term: Duration::from_secs(3),
            kill: Duration::from_secs(2),
            children: Duration::from_secs(3),
        }
    }
}

/// How [`end`] went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The leader is gone and no remaining processes need attention.
    Gone { signals: Vec<&'static str> },
    /// The leader is gone. These processes still carry its run id and were left running.
    LeftOver {
        signals: Vec<&'static str>,
        processes: Vec<LeftoverProcess>,
    },
}

/// Why a leftover process is listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftoverReason {
    /// Its parent chain reaches the old leader's pid.
    OldLeader,
    /// It carries the run id, but its parent chain does not reach the old leader.
    Other,
}

/// A process still carrying a leader's run id after the leader exited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftoverProcess {
    pub pid: u32,
    pub name: String,
    pub reason: LeftoverReason,
}

/// End `record`'s leader: `SIGHUP`, then `SIGTERM`, then `SIGKILL`, each only after checking
/// that the process is still the recorded leader (start time and run id), each sent through a
/// process file descriptor opened before that check. A successful result confirms the leader
/// exited. Other processes carrying its run id get a grace period, except known clipboard helpers.
///
/// macOS has no such descriptor: the start time is read again right before each signal.
/// Windows has no signals: the leader, checked by start time, and the processes under it are
/// ended at once, apart from the runners of the room's jobs.
pub fn end(record: &Record, grace: Grace) -> Result<Ended> {
    let spare: Vec<u32> = if cfg!(windows) {
        crate::jobs::statusline_jobs(&record.room)
            .into_iter()
            .filter_map(|job| job.pid)
            .collect()
    } else {
        Vec::new()
    };
    let mut signals = Vec::new();
    for (signal, wait) in [
        (process::Signal::Hangup, grace.hangup),
        (process::Signal::Terminate, grace.term),
        (process::Signal::Kill, grace.kill),
    ] {
        match process::signal_verified(record.pid, record.birth, &record.run, signal, &spare)? {
            process::Sent::Gone => break,
            process::Sent::Sent => signals.push(signal.name()),
        }
        if wait_until(wait, || {
            process::exited(record.pid, record.birth).unwrap_or(false)
        }) {
            break;
        }
    }
    if !process::exited(record.pid, record.birth)? {
        anyhow::bail!("the leader (process {}) has not exited", record.pid);
    }
    let left = wait_for_leftovers(&record.run, record.pid, grace.children);
    Ok(if left.is_empty() {
        Ended::Gone { signals }
    } else {
        Ended::LeftOver {
            signals,
            processes: left,
        }
    })
}

/// Wait for processes still carrying the run id after a leader exits. This only reads processes.
pub fn wait_for_leftovers(run: &str, old_leader: u32, wait: Duration) -> Vec<LeftoverProcess> {
    wait_for_leftovers_filtered(run, old_leader, wait, |leftovers| !leftovers.is_empty())
}

/// Wait while `should_wait` finds a leftover that still needs attention, returning all processes
/// carrying the run id at the end so callers can display processes they chose not to wait for.
pub fn wait_for_leftovers_filtered(
    run: &str,
    old_leader: u32,
    wait: Duration,
    mut should_wait: impl FnMut(&[LeftoverProcess]) -> bool,
) -> Vec<LeftoverProcess> {
    let mut left = Vec::new();
    wait_until(wait, || {
        left = process::carrying(run, old_leader);
        !should_wait(&left)
    });
    left
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if done() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Whether walking `ppid` links from `pid` reaches `target`. Guards against cycles and treats
/// `target == 0` as unreachable.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parent_chain_reaches(parents: &BTreeMap<u32, u32>, pid: u32, target: u32) -> bool {
    if target == 0 {
        return false;
    }
    let mut cur = pid;
    let mut visited = BTreeSet::new();
    loop {
        if cur == target {
            return true;
        }
        if !visited.insert(cur) {
            return false;
        }
        let Some(&parent) = parents.get(&cur) else {
            return false;
        };
        if parent == 0 {
            return false;
        }
        cur = parent;
    }
}

/// Drop `app_pid` and its descendants by walking `parents`, then classify each remaining
/// `(pid, ppid, name)` candidate by whether its parent chain reaches `old_leader`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn filter_leftover_candidates(
    parents: &BTreeMap<u32, u32>,
    candidates: &[(u32, u32, String)],
    app_pid: u32,
    old_leader: u32,
) -> Vec<LeftoverProcess> {
    let mut processes: Vec<LeftoverProcess> = candidates
        .iter()
        .filter(|(pid, _, _)| !parent_chain_reaches(parents, *pid, app_pid))
        .map(|(pid, _, name)| {
            let reason = if parent_chain_reaches(parents, *pid, old_leader) {
                LeftoverReason::OldLeader
            } else {
                LeftoverReason::Other
            };
            LeftoverProcess {
                pid: *pid,
                name: name.clone(),
                reason,
            }
        })
        .collect();
    processes.sort_by_key(|process| process.pid);
    processes
}

/// Filter a `(pid, ppid, name)` process table without reading `/proc`.
#[cfg(all(test, unix))]
fn filter_process_table(
    table: &[(u32, u32, String)],
    app_pid: u32,
    old_leader: u32,
) -> Vec<LeftoverProcess> {
    let parents: BTreeMap<u32, u32> = table.iter().map(|&(pid, ppid, _)| (pid, ppid)).collect();
    filter_leftover_candidates(&parents, table, app_pid, old_leader)
}

#[cfg(target_os = "linux")]
mod process {
    use anyhow::{Result, bail};
    use roomia_platform::process::{self as os, Check, Stop};

    use super::{LeftoverProcess, Liveness};

    /// Check the process itself, even if it has since exec'd with a different environment.
    pub(super) fn exited(pid: u32, birth: Option<u64>) -> Result<bool> {
        Ok(os::exited(pid, birth)?)
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) enum Signal {
        Hangup,
        Terminate,
        Kill,
    }

    impl Signal {
        pub(super) fn name(self) -> &'static str {
            match self {
                Self::Hangup => "SIGHUP",
                Self::Terminate => "SIGTERM",
                Self::Kill => "SIGKILL",
            }
        }

        fn stop(self) -> Stop {
            match self {
                Self::Hangup => Stop::Hangup,
                Self::Terminate => Stop::Terminate,
                Self::Kill => Stop::Kill,
            }
        }
    }

    pub(super) enum Sent {
        Sent,
        Gone,
    }

    fn marker(run: &str) -> Vec<u8> {
        format!("{}={run}", super::RUN_VAR).into_bytes()
    }

    pub(super) fn liveness(pid: u32, birth: Option<u64>, run: &str) -> Liveness {
        if pid == 0 || run.is_empty() {
            return Liveness::Gone;
        }
        let Some(current) = crate::jobs::process_birth(pid) else {
            return Liveness::Gone;
        };
        if birth.is_some_and(|birth| birth != current) {
            return Liveness::Gone;
        }
        match os::environ_has(pid, &marker(run)) {
            Ok(Some(true)) if birth.is_some() => Liveness::Running,
            // Without a recorded start time the run id alone is not enough to signal it.
            Ok(Some(true)) => Liveness::Unverified("no start time was recorded".into()),
            Ok(Some(false)) => Liveness::Gone,
            Ok(None) => Liveness::Unverified("its environment is empty (still starting?)".into()),
            Err(error) if os::process_gone(&error) => Liveness::Gone,
            Err(error) => Liveness::Unverified(format!("its environment cannot be read: {error}")),
        }
    }

    /// Signal `pid` only if it is the recorded leader. The process file descriptor is opened
    /// first and the check made after, so a process that takes the id later cannot get it.
    pub(super) fn signal_verified(
        pid: u32,
        birth: Option<u64>,
        run: &str,
        signal: Signal,
        _spare: &[u32],
    ) -> Result<Sent> {
        let mut unverified = None;
        let sent = os::signal_checked(
            pid,
            || match liveness(pid, birth, run) {
                Liveness::Running => Check::Verified,
                Liveness::Gone => Check::Gone,
                Liveness::Unverified(why) => {
                    unverified = Some(why.clone());
                    Check::Unverified(why)
                }
            },
            signal.stop(),
        );
        if let Some(why) = unverified {
            bail!("process {pid} is not verified as the recorded leader ({why}); not signalled")
        }
        match sent {
            Ok(true) => Ok(Sent::Sent),
            Ok(false) => Ok(Sent::Gone),
            Err(error) => Err(error.into()),
        }
    }

    /// Processor time used by `pid` and its live descendants, in milliseconds.
    pub(super) fn tree_cpu_ms(pid: u32) -> Option<u64> {
        os::tree_cpu_ms(pid)
    }

    /// `pid` and its ancestors.
    pub(super) fn ancestors(pid: u32) -> Vec<u32> {
        os::ancestors(pid)
    }

    /// Live processes carrying the run id, apart from the current process tree and known clipboard
    /// helpers.
    pub(super) fn carrying(run: &str, old_leader: u32) -> Vec<LeftoverProcess> {
        if run.is_empty() {
            return Vec::new();
        }
        let marker = marker(run);
        let all = os::list();
        let parents: std::collections::BTreeMap<u32, u32> =
            all.iter().map(|info| (info.pid, info.parent)).collect();
        let app_pid = std::process::id();
        let candidates: Vec<(u32, u32, String)> = all
            .into_iter()
            .filter(|info| {
                !info.exited && !super::parent_chain_reaches(&parents, info.pid, app_pid)
            })
            .filter(|info| matches!(os::environ_has(info.pid, &marker), Ok(Some(true))))
            .filter_map(|info| {
                let pid = info.pid;
                let name = os::exe_name(pid);
                if matches!(name.as_deref(), Some("wl-copy" | "xclip" | "xsel")) {
                    return None;
                }
                let name = name
                    .map(|name| name.chars().filter(|c| !c.is_control()).collect())
                    .unwrap_or_else(|| "unknown process".into());
                Some((pid, info.parent, name))
            })
            .collect();
        super::filter_leftover_candidates(&parents, &candidates, app_pid, old_leader)
    }
}

/// The leader's processes on macOS and Windows; other systems refuse to end one.
///
/// Windows: the start time is checked and the process ended through one open handle, so a
/// reused id is never reached. Its environment is not read, so the run id is not checked.
/// macOS: the start time and run id are checked, but there is no process handle to signal
/// through, so the start time is read once more right before each signal.
#[cfg(not(target_os = "linux"))]
mod process {
    use std::{collections::BTreeMap, ffi::OsString, path::Path};

    use anyhow::{Result, bail};
    use roomia_platform::process as os;

    use super::{LeftoverProcess, Liveness};

    #[cfg(windows)]
    pub(super) fn exited(pid: u32, birth: Option<u64>) -> Result<bool> {
        Ok(os::exited(pid, birth)?)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn exited(pid: u32, birth: Option<u64>) -> Result<bool> {
        Ok(!os::is_running(os::Identity { pid, birth }))
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn exited(_pid: u32, _birth: Option<u64>) -> Result<bool> {
        bail!("checking whether the leader exited needs Linux, macOS or Windows")
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) enum Signal {
        Hangup,
        Terminate,
        Kill,
    }

    impl Signal {
        pub(super) fn name(self) -> &'static str {
            // Windows has no signals: the first step already ends the process.
            if cfg!(windows) {
                return "terminate";
            }
            match self {
                Self::Hangup => "SIGHUP",
                Self::Terminate => "SIGTERM",
                Self::Kill => "SIGKILL",
            }
        }

        #[cfg(target_os = "macos")]
        fn stop(self) -> os::Stop {
            match self {
                Self::Hangup => os::Stop::Hangup,
                Self::Terminate => os::Stop::Terminate,
                Self::Kill => os::Stop::Kill,
            }
        }
    }

    #[cfg_attr(
        not(any(windows, target_os = "macos")),
        expect(dead_code, reason = "this system cannot signal another leader")
    )]
    pub(super) enum Sent {
        Sent,
        Gone,
    }

    /// A gone process is gone anywhere. A live one is verified by its start time alone on
    /// Windows, and on macOS also by the run id in its environment.
    pub(super) fn liveness(pid: u32, birth: Option<u64>, run: &str) -> Liveness {
        if pid == 0 || run.is_empty() {
            return Liveness::Gone;
        }
        let Some(current) = os::birth(pid) else {
            return Liveness::Gone;
        };
        if birth.is_some_and(|birth| birth != current) {
            return Liveness::Gone;
        }
        if cfg!(windows) {
            return match birth {
                Some(_) => Liveness::Running,
                None => Liveness::Unverified("no start time was recorded".into()),
            };
        }
        let marker = OsString::from(format!("{}={run}", super::RUN_VAR));
        match os::environment(pid) {
            Ok(env) if env.is_empty() => Liveness::Unverified(
                "its environment is empty (still starting, or hidden by the system)".into(),
            ),
            Ok(env) if !env.contains(&marker) => Liveness::Gone,
            Ok(_) if birth.is_some() => Liveness::Running,
            Ok(_) => Liveness::Unverified("no start time was recorded".into()),
            Err(error) => Liveness::Unverified(format!("its environment cannot be read: {error}")),
        }
    }

    /// Stop `pid` only if it is the recorded leader. On Windows this ends its whole process
    /// tree at once, apart from the processes in `spare`.
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn signal_verified(
        pid: u32,
        birth: Option<u64>,
        run: &str,
        signal: Signal,
        spare: &[u32],
    ) -> Result<Sent> {
        match liveness(pid, birth, run) {
            Liveness::Running => {}
            Liveness::Gone => return Ok(Sent::Gone),
            Liveness::Unverified(why) => {
                bail!("process {pid} is not verified as the recorded leader ({why}); not signalled")
            }
        }
        let Some(birth) = birth else {
            bail!("no start time was recorded for process {pid}; not signalled");
        };
        #[cfg(windows)]
        {
            let _ = signal;
            match os::end_tree(pid, birth, spare) {
                Ok(true) => Ok(Sent::Sent),
                Ok(false) => Ok(Sent::Gone),
                Err(error) => bail!("could not end the leader (process {pid}): {error}"),
            }
        }
        #[cfg(target_os = "macos")]
        {
            // Only the recorded process is signalled, as on Linux.
            let _ = spare;
            if os::birth(pid) != Some(birth) {
                return Ok(Sent::Gone);
            }
            if os::stop_process(pid, signal.stop()) {
                return Ok(Sent::Sent);
            }
            let error = std::io::Error::last_os_error();
            if exited(pid, Some(birth))? {
                Ok(Sent::Gone)
            } else {
                bail!("could not signal process {pid}: {error}")
            }
        }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn signal_verified(
        _pid: u32,
        _birth: Option<u64>,
        _run: &str,
        _signal: Signal,
        _spare: &[u32],
    ) -> Result<Sent> {
        bail!("ending another leader needs Linux, macOS or Windows")
    }

    pub(super) fn tree_cpu_ms(_pid: u32) -> Option<u64> {
        None
    }

    fn parents(all: &[os::ProcInfo]) -> BTreeMap<u32, u32> {
        all.iter().map(|info| (info.pid, info.parent)).collect()
    }

    /// `pid` and its ancestors.
    pub(super) fn ancestors(pid: u32) -> Vec<u32> {
        super::ancestor_chain(pid, &parents(&os::list()), os::birth)
    }

    /// Live processes carrying the run id, apart from the current process tree and known
    /// clipboard helpers. Empty on Windows, where environments are not read.
    pub(super) fn carrying(run: &str, old_leader: u32) -> Vec<LeftoverProcess> {
        if cfg!(windows) || run.is_empty() {
            return Vec::new();
        }
        let marker = OsString::from(format!("{}={run}", super::RUN_VAR));
        let all = os::list();
        let parents = parents(&all);
        let app_pid = std::process::id();
        let candidates: Vec<(u32, u32, String)> = all
            .into_iter()
            .filter(|info| {
                !info.exited && !super::parent_chain_reaches(&parents, info.pid, app_pid)
            })
            .filter(|info| os::environment(info.pid).is_ok_and(|env| env.contains(&marker)))
            .filter_map(|info| {
                let name = os::command_line(info.pid).and_then(|args| {
                    let name = Path::new(args.first()?).file_name()?;
                    Some(name.to_string_lossy().into_owned())
                });
                if matches!(name.as_deref(), Some("wl-copy" | "xclip" | "xsel")) {
                    return None;
                }
                let name = name
                    .map(|name| name.chars().filter(|c| !c.is_control()).collect())
                    .unwrap_or_else(|| "unknown process".into());
                Some((info.pid, info.parent, name))
            })
            .collect();
        super::filter_leftover_candidates(&parents, &candidates, app_pid, old_leader)
    }
}

/// `pid` and its ancestors by `parents`. A parent id can outlive its process and be reused,
/// so a parent counts only when it is known to have started no later than its child.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn ancestor_chain(
    pid: u32,
    parents: &BTreeMap<u32, u32>,
    birth: impl Fn(u32) -> Option<u64>,
) -> Vec<u32> {
    let mut found = vec![pid];
    let mut current = pid;
    while current > 1 && found.len() < 64 {
        let Some(&parent) = parents.get(&current) else {
            break;
        };
        let older = birth(parent)
            .zip(birth(current))
            .is_some_and(|(parent, child)| parent <= child);
        if parent == 0 || found.contains(&parent) || !older {
            break;
        }
        found.push(parent);
        current = parent;
    }
    found
}

/// What a program lets roomia do with a running leader's session. Each program's facts live in
/// its adapter (`adapters/<program>.rs`, `LEAD_SESSIONS`); the support table is in
/// `crates/NOTES.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionSupport {
    /// roomia picks the session id and passes it at start, so it is known.
    pub sets_session_id: bool,
    /// The program can resume a session by id.
    pub resume_by_id: bool,
    /// The program can resume from its own list of sessions (no id needed).
    pub resume_picker: bool,
    /// The program can resume a copy under a new id, leaving the original as it is.
    pub fork_by_id: bool,
    /// The program can fork from its own list of sessions.
    pub fork_picker: bool,
    /// Where these facts were checked.
    pub checked: &'static str,
}

impl SessionSupport {
    /// The support facts for a program `roomia lead` cannot start.
    pub const NONE: Self = Self {
        sets_session_id: false,
        resume_by_id: false,
        resume_picker: false,
        fork_by_id: false,
        fork_picker: false,
        checked: "roomia lead cannot start this program",
    };
}

/// The session support of `program`.
pub fn support(program: &str) -> SessionSupport {
    use crate::adapters;
    match program {
        "claude" => adapters::claude::LEAD_SESSIONS,
        "codex" => adapters::codex::LEAD_SESSIONS,
        "opencode" => adapters::opencode::LEAD_SESSIONS,
        "copilot" => adapters::copilot::LEAD_SESSIONS,
        "agy" => adapters::agy::LEAD_SESSIONS,
        "devin" => adapters::devin::LEAD_SESSIONS,
        _ => SessionSupport::NONE,
    }
}

/// How roomia can wake a leader client when mail or a finished job arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeClass {
    /// A persistent channel delivers the wake: Claude Code's finished-job channel, and the
    /// clients the Roomia app can reach (Codex, and OpenCode once its adapter exists).
    Persistent,
    /// A background shell that finishes after the turn ended starts a new turn, so the wait is
    /// a recurring background shell (agy, Copilot; off unless configured).
    Recurring,
    /// Only a finished background subagent or job starts a new turn (Devin).
    CompletionBased,
    /// Nothing roomia starts reaches an idle leader.
    Unavailable,
}

/// The wake class of the leader `program` runs (`claude`, `codex`, `opencode`, `copilot`,
/// `agy`, `devin`); anything else is [`WakeClass::Unavailable`].
pub fn wake_class(program: &str) -> WakeClass {
    match program {
        "claude" | "codex" | "opencode" => WakeClass::Persistent,
        "agy" | "copilot" => WakeClass::Recurring,
        "devin" => WakeClass::CompletionBased,
        _ => WakeClass::Unavailable,
    }
}

/// The waiting instruction matching `program`'s [`WakeClass`]: what the leader does so mail and
/// finished jobs reach it. An unwakeable client is told to poll instead of waiting.
pub fn wake_instruction(program: &str) -> &'static str {
    match wake_class(program) {
        WakeClass::Persistent => match program {
            "claude" => {
                "The finished-job channel wakes you; run readmail when a channel notice, \
                         awaitmail, or `roomia mail await` says `mail N`. Without a mail channel, \
                         run `roomia mail await` in a background shell while jobs run and start \
                         it again after reading mail or a timeout while jobs run."
            }
            "opencode" => {
                "A background shell that finishes after your turn ended starts a new turn: \
                  run `roomia mail await` in a background shell while jobs run and start it \
                  again after reading mail or after a timeout while jobs run."
            }
            _ => {
                "A background shell does not wake you; run the blocking awaitmail or \
                  `roomia mail await` in the foreground while you wait. The app will deliver \
                  wakes later."
            }
        },
        WakeClass::Recurring => {
            "A background shell that finishes after your turn ended starts a \
                                new turn: run `roomia mail await` in a background shell while jobs \
                                run and start it again after reading mail or after a timeout while \
                                jobs run."
        }
        WakeClass::CompletionBased => {
            "A background shell does not wake you; only a background \
                                      subagent finishing does. Start one background subagent \
                                      whose only task is a foreground `roomia mail await` (or \
                                      awaitmail), and start a new one after each wake while work \
                                      remains; keep the subagent to one wait."
        }
        WakeClass::Unavailable => {
            "Roomia cannot wake this client; poll room_status and inbox for \
                                  mail and finished jobs instead of waiting."
        }
    }
}

/// How a running leader's session can be taken over elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TakeOver {
    /// Resume this session id.
    ById(String),
    /// The program shows its own list of sessions to pick from.
    Picker,
    /// Not possible, with the reason to show.
    No(String),
}

/// Whether `record`'s session can be resumed in place of it (after it is ended).
pub fn resume_choice(record: &Record) -> TakeOver {
    resume_for(&record.program, record.session.as_deref())
}

fn resume_for(program: &str, id: Option<&str>) -> TakeOver {
    let support = support(program);
    match id {
        Some(id) if support.resume_by_id => TakeOver::ById(id.to_owned()),
        _ if support.resume_picker => TakeOver::Picker,
        None if support.resume_by_id => TakeOver::No(format!(
            "{program} does not report its session id to roomia, so this session cannot be named \
             for resuming"
        )),
        _ => TakeOver::No(format!("{program} cannot resume a session")),
    }
}

/// Whether `record`'s session can be resumed as a branch while it keeps running.
pub fn fork_choice(record: &Record) -> TakeOver {
    let support = support(&record.program);
    match &record.session {
        Some(id) if support.fork_by_id => TakeOver::ById(id.clone()),
        _ if support.fork_picker => TakeOver::Picker,
        None if support.fork_by_id => TakeOver::No(format!(
            "{} does not report its session id to roomia, so this session cannot be named for \
             a branch",
            record.program
        )),
        _ => TakeOver::No(format!(
            "{} has no way to branch a session (no fork option)",
            record.program
        )),
    }
}

#[cfg(test)]
mod wake_tests {
    use super::{WakeClass, wake_class, wake_instruction};

    #[test]
    fn each_program_has_its_wake_class() {
        assert_eq!(wake_class("claude"), WakeClass::Persistent);
        assert_eq!(wake_class("codex"), WakeClass::Persistent);
        assert_eq!(wake_class("opencode"), WakeClass::Persistent);
        assert_eq!(wake_class("agy"), WakeClass::Recurring);
        assert_eq!(wake_class("copilot"), WakeClass::Recurring);
        assert_eq!(wake_class("devin"), WakeClass::CompletionBased);
        assert_eq!(wake_class("cursor"), WakeClass::Unavailable);
        assert_eq!(wake_class("something-else"), WakeClass::Unavailable);
    }

    #[test]
    fn each_program_has_its_waiting_instruction() {
        assert!(wake_instruction("claude").contains("channel"));
        assert!(wake_instruction("claude").contains("background shell"));
        let program = "codex";
        let text = wake_instruction(program);
        assert!(text.contains("foreground"), "{program}: {text}");
        assert!(text.contains("app will deliver"), "{program}: {text}");
        for program in ["agy", "copilot", "opencode"] {
            let text = wake_instruction(program);
            assert!(text.contains("background shell"), "{program}: {text}");
            assert!(text.contains("new turn"), "{program}: {text}");
        }
        let devin = wake_instruction("devin");
        assert!(devin.contains("subagent"), "{devin}");
        assert!(devin.contains("one wait"), "{devin}");
        assert!(!wake_instruction("cursor").is_empty());
        assert!(!wake_instruction("something-else").is_empty());
    }
}

/// Ending a leader on every system that can. The stand-in leader is this test binary, since
/// macOS may hide the environment of its own programs and Windows has no `sleep`.
#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod takeover_tests {
    use std::process::{Child, Command, Stdio};

    use roomia_platform::process as os;

    use super::*;

    const ROLE: &str = "ROOMIA_TEST_STAND_IN";
    const REPORT: &str = "ROOMIA_TEST_STAND_IN_REPORT";

    /// Not a test by itself: what a stand-in process runs. It writes its helper's process id
    /// (0 without one) once it runs, then waits to be ended.
    #[test]
    fn stand_in_leader_process() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        let report = PathBuf::from(std::env::var_os(REPORT).unwrap());
        let helper = (role == "parent").then(|| spawn("child", &report.with_extension("child")));
        let id = helper.as_ref().map_or(0, Child::id);
        // Appended, not `with_extension`: the helper's report is `ready.child`, and both
        // processes would stage into `ready.new`, so one could rename the other's file away.
        let mut staged = report.clone().into_os_string();
        staged.push(".new");
        fs::write(&staged, id.to_string()).unwrap();
        fs::rename(staged, &report).unwrap();
        thread::sleep(Duration::from_secs(30));
    }

    /// Start a stand-in that inherits this process's run id, if it has one.
    fn spawn(role: &str, report: &Path) -> Child {
        command(role, report).spawn().unwrap()
    }

    fn command(role: &str, report: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["stand_in_leader_process", "--nocapture"])
            .env(ROLE, role)
            .env(REPORT, report)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// A started stand-in leader, its record and its helper's process id. Dropping it kills
    /// the leader.
    struct StandIn {
        child: Child,
        record: Record,
        helper: u32,
        /// The helper's start time, read while its parent still ran, so the id was its own.
        helper_birth: Option<u64>,
        _dir: tempfile::TempDir,
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            if self.helper != 0 {
                // The helper is no child of this process and its parent is gone, so it is
                // signalled only with the recorded start time and run id.
                let _ = process::signal_verified(
                    self.helper,
                    self.helper_birth,
                    &self.record.run,
                    process::Signal::Kill,
                    &[],
                );
            }
        }
    }

    fn stand_in(role: &str) -> StandIn {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("ready");
        let run = new_run_id();
        let child = command(role, &report).env(RUN_VAR, &run).spawn().unwrap();
        assert!(wait_until(Duration::from_secs(30), || report.exists()));
        let helper = fs::read_to_string(&report).unwrap().parse().unwrap();
        let record = Record {
            room: dir.path().to_owned(),
            account: "work".into(),
            program: "claude".into(),
            pid: child.id(),
            birth: birth(child.id()),
            wrapper: std::process::id(),
            run,
            session: None,
            transcript: None,
            workspace: dir.path().to_owned(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: None,
        };
        let stand_in = StandIn {
            child,
            record,
            helper,
            helper_birth: os::birth(helper),
            _dir: dir,
        };
        let record = &stand_in.record;
        assert!(wait_started(
            record.pid,
            record.birth,
            &record.run,
            Duration::from_secs(5)
        ));
        stand_in
    }

    #[test]
    fn only_the_process_with_the_recorded_start_time_is_ended() {
        let mut leader = stand_in("child");
        let record = leader.record.clone();

        // The id now belongs to "another" process: nothing is signalled.
        let reused = Record {
            birth: record.birth.map(|birth| birth + 1),
            ..record.clone()
        };
        assert_eq!(
            end(&reused, Grace::default()).unwrap(),
            Ended::Gone { signals: vec![] }
        );
        assert!(leader.child.try_wait().unwrap().is_none(), "it was ended");

        let unknown = Record {
            birth: None,
            ..record.clone()
        };
        let error = end(&unknown, Grace::default()).unwrap_err();
        assert!(error.to_string().contains("not verified"), "{error:#}");
        assert!(leader.child.try_wait().unwrap().is_none(), "it was ended");

        let ended = end(&record, Grace::default()).unwrap();
        assert!(
            matches!(&ended, Ended::Gone { signals } if !signals.is_empty()),
            "{ended:?}"
        );
        leader.child.wait().unwrap();
        assert_eq!(liveness(&record), Liveness::Gone);
    }

    #[cfg(not(windows))]
    #[test]
    fn what_the_leader_started_is_reported_not_signalled() {
        let leader = stand_in("parent");
        let ended = end(
            &leader.record,
            Grace {
                children: Duration::from_millis(200),
                ..Grace::default()
            },
        )
        .unwrap();
        let Ended::LeftOver { processes, .. } = &ended else {
            panic!("expected a left-over helper, got {ended:?}");
        };
        assert_eq!(processes.len(), 1, "{processes:?}");
        assert_eq!(processes[0].pid, leader.helper);
        assert!(os::birth(leader.helper).is_some(), "it was signalled");
    }

    #[cfg(windows)]
    #[test]
    fn ending_a_leader_ends_what_it_started() {
        let leader = stand_in("parent");
        assert!(os::birth(leader.helper).is_some());
        assert!(matches!(
            end(&leader.record, Grace::default()).unwrap(),
            Ended::Gone { .. }
        ));
        assert_eq!(os::birth(leader.helper), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_spared_process_outlives_the_tree() {
        let leader = stand_in("parent");
        let record = &leader.record;
        let birth = record.birth.unwrap();
        assert!(os::end_tree(record.pid, birth, &[leader.helper]).unwrap());
        assert!(os::exited(record.pid, record.birth).unwrap());
        assert!(os::birth(leader.helper).is_some(), "it was ended");
    }

    #[test]
    fn a_reused_parent_id_is_not_an_ancestor() {
        // 30 -> 20 -> 10, where the id 10 now belongs to a process younger than 20.
        let parents = BTreeMap::from([(30, 20), (20, 10), (10, 1)]);
        let chain = |ten| {
            ancestor_chain(30, &parents, |pid| match pid {
                30 => Some(300),
                20 => Some(200),
                10 => Some(ten),
                _ => None,
            })
        };
        assert_eq!(chain(100), [30, 20, 10]);
        assert_eq!(chain(250), [30, 20]);
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::{
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };

    use super::*;

    fn record(room: &Path, pid: u32, run: &str) -> Record {
        Record {
            room: room.to_owned(),
            account: "work".into(),
            program: "claude".into(),
            pid,
            birth: birth(pid),
            wrapper: std::process::id(),
            run: run.into(),
            session: Some("s1".into()),
            transcript: None,
            workspace: room.to_owned(),
            started: Utc::now(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: None,
        }
    }

    /// A child this test starts, with the run id in its environment.
    /// Spawn the final executable directly when possible: a shell's later `exec` can briefly
    /// empty `/proc/PID/environ` after this helper has already verified the shell's run id.
    fn marked_child(run: &str, program: &str, args: &[&str]) -> std::process::Child {
        let child = Command::new(program)
            .args(args)
            .env(RUN_VAR, run)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let marker = format!("{RUN_VAR}={run}");
        assert!(wait_until(Duration::from_secs(5), || {
            fs::read(format!("/proc/{}/environ", child.id()))
                .is_ok_and(|env| env.split(|b| *b == 0).any(|item| item == marker.as_bytes()))
        }));
        child
    }

    /// Owns a child and kills and reaps it on drop, so a panic or early return cleans up too.
    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn sleeper_with_default_hup(run: &str, script: &str) -> std::process::Child {
        let mut command = roomia_platform::shell::posix();
        command
            .args(["-c", script])
            .env(RUN_VAR, run)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // The test runner may ignore SIGHUP; exec'd children inherit that disposition unless it
        // is explicitly reset before the test process starts the shell.
        // SAFETY: the hook only resets one signal disposition before exec.
        unsafe {
            command.pre_exec(|| {
                if nix::libc::signal(nix::libc::SIGHUP, nix::libc::SIG_DFL) == nix::libc::SIG_ERR {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = command.spawn().unwrap();
        let pid = child.id();
        assert!(wait_until(Duration::from_secs(5), || {
            fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name.trim() == "sleep")
                && process::liveness(pid, birth(pid), run) == Liveness::Running
        }));
        child
    }

    #[test]
    fn uuids_and_run_ids_have_their_shape() {
        let uuid = new_session_uuid();
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4");
        assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(new_run_id(), new_run_id());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn a_record_is_running_only_with_its_start_time_and_run_id() {
        let dir = tempfile::tempdir().unwrap();
        let run = new_run_id();
        let mut child = marked_child(&run, "sleep", &["30"]);
        let pid = child.id();
        let rec = record(dir.path(), pid, &run);
        let path = write(dir.path(), &rec).unwrap();
        assert_eq!(liveness(&rec), Liveness::Running);
        assert_eq!(running_for(dir.path(), dir.path()).len(), 1);

        // Same pid, another start time: a reused process id.
        let reused = Record {
            birth: rec.birth.map(|birth| birth + 1),
            ..rec.clone()
        };
        assert_eq!(liveness(&reused), Liveness::Gone);
        // Same pid and start time, another run id: not this leader.
        let other = Record {
            run: new_run_id(),
            ..rec.clone()
        };
        assert_eq!(liveness(&other), Liveness::Gone);
        // No start time recorded: never signalled.
        let unknown = Record {
            birth: None,
            ..rec.clone()
        };
        assert!(matches!(liveness(&unknown), Liveness::Unverified(_)));
        assert!(end(&unknown, Grace::default()).is_err());
        assert_eq!(liveness(&rec), Liveness::Running, "nothing was signalled");

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(liveness(&rec), Liveness::Gone);
        assert!(running_in(dir.path()).is_empty());
        assert_eq!(all_in(dir.path()).len(), 1, "readers do not remove it");
        assert_eq!(sweep(dir.path()), 1);
        assert!(!path.exists());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn live_leader_blocks_managed_rename_and_keeps_chair() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("leaders");
        let moved = root.path().join("moved");
        fs::create_dir(&moved).unwrap();
        let run = new_run_id();
        let child = ChildGuard(marked_child(&run, "sleep", &["30"]));
        // Recorded under the room's old path, which no longer exists; the room id still names it.
        let mut rec = record(&root.path().join("old"), child.0.id(), &run);
        rec.room_id = Some("room-1".into());
        let path = write(&dir, &rec).unwrap();
        let paths = RoomPaths::default();

        assert!(blocking_for(&dir, &moved, None, &paths).is_empty());
        let blocking = blocking_for(&dir, &moved, Some("room-1"), &paths);
        assert_eq!(blocking.len(), 1, "{blocking:?}");
        let leader = &blocking[0];
        assert_eq!(leader.pid, child.0.id());
        assert_eq!(leader.account, "work");
        assert_eq!(leader.program, "claude");
        assert_eq!(leader.run, run);
        assert_eq!(leader.liveness, Liveness::Running);
        let found = find_run_located(&dir, &moved, Some("room-1"), &run, &paths).unwrap();
        assert_eq!(
            found.record.room,
            roomia_platform::fs::canonicalize(&moved).unwrap()
        );

        // Checking leaves the record and its process as they were.
        assert!(path.exists());
        assert_eq!(read_json::<Record>(&path).unwrap(), rec);
        assert_eq!(liveness(&rec), Liveness::Running);
        drop(child);
        assert!(blocking_for(&dir, &moved, Some("room-1"), &paths).is_empty());
    }

    #[test]
    fn same_room_refuses_a_different_room_id_on_the_same_path() {
        let room = Path::new("/room");
        let paths = RoomPaths::default();
        let mut rec = record(room, 0, "run");
        rec.room_id = Some("room-a".into());
        assert!(!same_room(&rec, room, Some("room-b"), &paths));
        rec.room_id = None;
        assert!(same_room(&rec, room, Some("room-b"), &paths));
        rec.room_id = Some("room-a".into());
        assert!(same_room(&rec, room, None, &paths));
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn ending_a_leader_waits_for_it_and_for_what_carries_its_run_id() {
        let dir = tempfile::tempdir().unwrap();
        let run = new_run_id();
        // The leader ignores SIGHUP, so SIGTERM is needed; its helper exits soon after it.
        let ready = dir.path().join("ready");
        let mut child = marked_child(
            &run,
            "/bin/sh",
            &[
                "-c",
                &format!(
                    "trap '' HUP; (trap '' HUP TERM; sleep 0.3) & : > '{}'; exec sleep 30",
                    ready.display()
                ),
            ],
        );
        assert!(wait_until(Duration::from_secs(5), || ready.exists()));
        let rec = record(dir.path(), child.id(), &run);
        let reaper = thread::spawn(move || child.wait());
        let ended = end(
            &rec,
            Grace {
                hangup: Duration::from_millis(300),
                term: Duration::from_secs(3),
                kill: Duration::from_secs(1),
                children: Duration::from_secs(5),
            },
        )
        .unwrap();
        reaper.join().unwrap().unwrap();
        assert_eq!(
            ended,
            Ended::Gone {
                signals: vec!["SIGHUP", "SIGTERM"]
            }
        );
        assert_eq!(liveness(&rec), Liveness::Gone);
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn a_child_left_with_the_run_id_is_reported_not_signalled() {
        let run = new_run_id();
        let dir = tempfile::tempdir().unwrap();
        // The helper can outlive the leader only if it is left alone.
        let ready = dir.path().join("ready");
        let mut child = sleeper_with_default_hup(
            &run,
            &format!(
                "(trap '' HUP; : > '{}'; exec sleep 4) & exec sleep 30",
                ready.display()
            ),
        );
        assert!(wait_until(Duration::from_secs(5), || ready.exists()));
        let rec = record(dir.path(), child.id(), &run);
        let reaper = thread::spawn(move || child.wait());
        let ended = end(
            &rec,
            Grace {
                hangup: Duration::from_secs(3),
                term: Duration::from_secs(1),
                kill: Duration::from_secs(1),
                children: Duration::from_millis(200),
            },
        )
        .unwrap();
        reaper.join().unwrap().unwrap();
        let Ended::LeftOver { signals, processes } = &ended else {
            panic!("expected a left-over helper, got {ended:?}");
        };
        assert_eq!(signals, &["SIGHUP"]);
        assert_eq!(processes.len(), 1);
        assert_eq!(processes[0].name, "sleep");
        assert_eq!(liveness(&rec), Liveness::Gone);
        // It is still running: it was not signalled. It exits on its own.
        assert_eq!(&process::carrying(&run, rec.pid), processes);
        // The helper sleeps 4 s; give the loaded-machine margin room to see it exit.
        assert!(wait_until(Duration::from_secs(15), || process::carrying(
            &run, rec.pid
        )
        .is_empty()));
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn clipboard_helpers_can_outlive_a_verified_leader() {
        let dir = tempfile::tempdir().unwrap();
        let run = new_run_id();
        let mut clipboards = [None, Some("--primary")].map(|selection| {
            let helper_dir = dir.path().join(if selection.is_some() {
                "primary"
            } else {
                "regular"
            });
            fs::create_dir(&helper_dir).unwrap();
            let helper = helper_dir.join("wl-copy");
            let staged_helper = helper_dir.join("wl-copy.new");
            fs::copy("/bin/sh", &staged_helper).unwrap();
            fs::rename(staged_helper, &helper).unwrap();
            let mut cmd = Command::new(&helper);
            cmd.args(["-c", "read -r line", "wl-copy"])
                .args(selection)
                .env(RUN_VAR, &run)
                .stdin(Stdio::piped());
            // Concurrent test threads spawning children can briefly hold a writable fd across
            // fork before execve closes it, triggering ETXTBSY on a freshly copied binary.
            let clipboard = (0..50)
                .find_map(|_| match cmd.spawn() {
                    Ok(child) => Some(Ok(child)),
                    Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                        thread::sleep(Duration::from_millis(5));
                        None
                    }
                    Err(err) => Some(Err(err)),
                })
                .unwrap_or_else(|| cmd.spawn())
                .unwrap();
            let mut clipboard = ChildGuard(clipboard);
            let pid = clipboard.0.id();
            let mut started = None;
            assert!(
                wait_until(Duration::from_secs(5), || {
                    // An immediate liveness read can report Gone while the child is alive.
                    // Keep the first observed start time and require a verified run marker.
                    started = started.or_else(|| birth(pid));
                    wait_started(pid, started, &run, Duration::ZERO)
                }),
                "wl-copy {selection:?} startup: {:?}, status: {:?}",
                process::liveness(pid, started, &run),
                clipboard.0.try_wait()
            );
            clipboard
        });
        let mut leader = sleeper_with_default_hup(&run, "exec sleep 30");
        let rec = record(dir.path(), leader.id(), &run);
        let result = end(&rec, Grace::default());
        if result.is_err() {
            let _ = leader.kill();
        }
        leader.wait().unwrap();
        for clipboard in &mut clipboards {
            let running = clipboard.0.try_wait().unwrap().is_none();
            drop(clipboard.0.stdin.take());
            clipboard.0.wait().unwrap();
            assert!(running);
        }
        assert_eq!(
            result.unwrap(),
            Ended::Gone {
                signals: vec!["SIGHUP"]
            }
        );
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn losing_the_run_marker_does_not_confirm_exit() {
        let dir = tempfile::tempdir().unwrap();
        let run = new_run_id();
        let mut leader = roomia_platform::shell::posix()
            .args([
                "-c",
                "read -r line; exec /usr/bin/env -u ROOMIA_LEADER_RUN /bin/sleep 30",
            ])
            .env(RUN_VAR, &run)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let rec = record(dir.path(), leader.id(), &run);
        assert!(wait_started(
            rec.pid,
            rec.birth,
            &run,
            Duration::from_secs(5)
        ));
        use std::io::Write;
        leader.stdin.take().unwrap().write_all(b"exec\n").unwrap();
        assert!(wait_until(Duration::from_secs(5), || liveness(&rec) == Liveness::Gone));
        let result = end(&rec, Grace::default());
        let running = leader.try_wait().unwrap().is_none();
        if running {
            leader.kill().unwrap();
            leader.wait().unwrap();
        }
        assert!(running);
        assert!(result.unwrap_err().to_string().contains("has not exited"));
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn a_gone_leader_is_not_signalled() {
        let run = new_run_id();
        let mut child = roomia_platform::shell::posix()
            .args(["-c", "exit 0"])
            .env(RUN_VAR, &run)
            .spawn()
            .unwrap();
        let pid = child.id();
        let birth = birth(pid);
        child.wait().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let rec = Record {
            birth: birth.or(Some(1)),
            ..record(dir.path(), pid, &run)
        };
        assert_eq!(
            end(&rec, Grace::default()).unwrap(),
            Ended::Gone { signals: vec![] }
        );
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn activity_sees_processor_use_and_a_fresh_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let run = new_run_id();
        let idle = ChildGuard(marked_child(&run, "sleep", &["30"]));
        let mut rec = record(dir.path(), idle.0.id(), &run);
        assert!(matches!(
            activity(&rec, Duration::from_millis(300)),
            Activity::Idle(_)
        ));
        let transcript = dir.path().join("t.jsonl");
        fs::write(&transcript, "{}\n").unwrap();
        rec.transcript = Some(transcript);
        assert!(matches!(
            activity(&rec, Duration::from_millis(10)),
            Activity::Busy(text) if text.contains("conversation file")
        ));
        drop(idle);

        let busy_run = new_run_id();
        // Ends on its own after about 20 seconds, so a killed test leaves nothing behind for long.
        let busy = ChildGuard(marked_child(
            &busy_run,
            "/bin/sh",
            &["-c", "i=0; while [ $i -lt 20000000 ]; do i=$((i+1)); done"],
        ));
        let rec = record(dir.path(), busy.0.id(), &busy_run);
        let seen = activity(&rec, Duration::from_secs(1));
        drop(busy);
        assert!(matches!(seen, Activity::Busy(_)), "{seen:?}");
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn the_rooms_index_lists_a_room_that_only_has_a_leader() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let room = project.join(".roomia");
        fs::create_dir_all(&project).unwrap();
        let fixture = crate::room::Room::init_with_workspace(&room, Some(&project)).unwrap();
        let room = fixture.path().to_owned();
        let dir = root.path().join("leaders");
        let run = new_run_id();
        let mut child = marked_child(&run, "sleep", &["30"]);
        write(&dir, &record(&room, child.id(), &run)).unwrap();
        // A stale record of the same room is left out.
        write(&dir, &record(&room, u32::MAX - 1, &new_run_id())).unwrap();
        let registry = root.path().join("rooms");
        let index = crate::view::RoomsIndex::read_in(&registry, &dir).unwrap();
        crate::registry::mark_temporary(&fixture).unwrap();
        let hidden = crate::view::RoomsIndex::read_in(&registry, &dir).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(hidden.rooms.is_empty());
        assert_eq!(index.rooms.len(), 1, "{index:?}");
        let entry = &index.rooms[0];
        assert_eq!(entry.room, room);
        assert!(entry.exists);
        assert_eq!(entry.live_jobs, 0);
        assert_eq!(entry.leaders.len(), 1, "{entry:?}");
        assert_eq!(entry.leaders[0].account, "work");
        assert!(entry.leaders[0].verified, "{entry:?}");
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "verifying a leader's process needs Linux for now"
    )]
    fn a_status_line_report_updates_the_ancestor_leader() {
        let dir = tempfile::tempdir().unwrap();
        let run = new_run_id();
        let mut child = marked_child(&run, "sleep", &["30"]);
        let rec = record(dir.path(), child.id(), &run);
        // A running record made by an older binary has no saved session yet.
        let path = write(dir.path(), &rec).unwrap();
        assert!(sessions_for(dir.path(), dir.path()).is_empty());
        assert!(report_session(dir.path(), child.id(), "s1", None).unwrap());
        assert_eq!(
            sessions_for(dir.path(), dir.path())[0].session.as_deref(),
            Some("s1")
        );
        // The child is the leader; it is its own ancestor list's first entry.
        let transcript = dir.path().join("s2.jsonl");
        fs::write(&transcript, "{}\n").unwrap();
        assert!(report_session(dir.path(), child.id(), "s2", Some(&transcript)).unwrap());
        assert!(!report_session(dir.path(), child.id(), "s2", Some(&transcript)).unwrap());
        assert!(!report_session(dir.path(), child.id(), "s2", None).unwrap());
        // This test process is not under the leader.
        assert!(!report_session(dir.path(), std::process::id(), "s3", None).unwrap());
        let saved: Record = read_json(&path).unwrap();
        assert_eq!(saved.session.as_deref(), Some("s2"));
        assert_eq!(saved.transcript.as_deref(), Some(transcript.as_path()));
        assert!(last_session(dir.path(), dir.path()).is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(sweep(dir.path()), 1);
        let saved = last_session(dir.path(), dir.path()).unwrap();
        assert_eq!(saved.session.as_deref(), Some("s2"));
        saved.check_resume(dir.path()).unwrap();
        fs::remove_file(transcript).unwrap();
        let error = saved.check_resume(dir.path()).unwrap_err();
        assert!(error.to_string().contains("session no longer exists"));
    }

    #[test]
    fn last_session_is_kept_per_room_and_account_after_exit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace)?;
        let records = root.path().join("leaders");
        let room = root.path().join("room");
        let mut first = record(&room, 0, "first");
        first.workspace = workspace.clone();
        remember_start(&records, &first, None)?;
        let mut second = record(&room, 0, "second");
        second.account = "codex".into();
        second.program = "codex".into();
        second.session = None;
        second.workspace = workspace.clone();
        remember_start(&records, &second, None)?;
        remember_exit(&records, &second)?;
        assert_eq!(sessions_for(&records, &room).len(), 2);
        assert!(sessions_for(&records, &workspace).is_empty());
        let saved = last_session(&records, &room).unwrap();
        assert_eq!(saved.account, "codex");
        assert_eq!(saved.resume_choice(), TakeOver::Picker);
        assert_eq!(saved.workspace, workspace);
        saved.check_resume(&records)?;
        fs::remove_dir(&workspace)?;
        assert!(
            saved
                .check_resume(&records)
                .unwrap_err()
                .to_string()
                .contains("starting folder")
        );

        let mut latest = record(&room, 0, "third");
        latest.account = first.account.clone();
        latest.program = "opencode".into();
        latest.session = None;
        remember_start(&records, &latest, None)?;
        remember_exit(&records, &first)?;
        assert_eq!(sessions_for(&records, &room).len(), 2);
        assert!(last_session(&records, &room).is_none());
        Ok(())
    }

    #[test]
    fn agy_session_is_saved_checked_and_ordered_with_claude() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace)?;
        let room = root.path().join("room");
        fs::create_dir(&room)?;
        let records = root.path().join("leaders");
        let store = root.path().join("conversations");
        fs::create_dir(&store)?;
        let base = Utc::now();

        let mut claude = record(&room, 0, "claude-run");
        claude.account = "claude".into();
        claude.workspace = workspace.clone();
        claude.started = base - chrono::Duration::seconds(1);
        remember_start(&records, &claude, None)?;

        let mut agy = record(&room, 0, "agy-run");
        agy.account = "agy".into();
        agy.program = "agy".into();
        agy.session = None;
        agy.workspace = workspace.clone();
        agy.started = base;
        remember_start(&records, &agy, Some(store.clone()))?;
        let session_id = "agy-conversation";
        fs::write(store.join(format!("{session_id}.db")), b"")?;
        let mut exited_agy = agy.clone();
        exited_agy.session = Some(session_id.into());
        remember_exit(&records, &exited_agy)?;

        let saved = last_session(&records, &room).unwrap();
        assert_eq!(saved.account, "agy");
        assert_eq!(saved.session.as_deref(), Some(session_id));
        assert_eq!(saved.resume_choice(), TakeOver::ById(session_id.into()));
        saved.check_resume(&records)?;
        fs::remove_file(store.join(format!("{session_id}.db")))?;
        assert!(
            saved
                .check_resume(&records)
                .unwrap_err()
                .to_string()
                .contains("session no longer exists")
        );

        claude.run = "claude-newer-run".into();
        claude.started = base + chrono::Duration::seconds(2);
        remember_start(&records, &claude, None)?;
        remember_exit(&records, &claude)?;
        assert_eq!(last_session(&records, &room).unwrap().account, "claude");
        Ok(())
    }

    #[test]
    fn choices_follow_each_programs_support() {
        let dir = Path::new("/r");
        let mut rec = record(dir, 0, "x");
        assert_eq!(resume_choice(&rec), TakeOver::ById("s1".into()));
        assert_eq!(fork_choice(&rec), TakeOver::ById("s1".into()));
        rec.program = "codex".into();
        rec.session = None;
        assert_eq!(resume_choice(&rec), TakeOver::Picker);
        assert_eq!(fork_choice(&rec), TakeOver::Picker);
        rec.program = "copilot".into();
        rec.session = Some("u".into());
        assert_eq!(resume_choice(&rec), TakeOver::ById("u".into()));
        assert!(matches!(fork_choice(&rec), TakeOver::No(_)));
        rec.program = "opencode".into();
        rec.session = None;
        assert!(
            matches!(resume_choice(&rec), TakeOver::No(text) if text.contains("does not report"))
        );
        assert!(matches!(fork_choice(&rec), TakeOver::No(_)));
        rec.program = "agy".into();
        assert!(matches!(resume_choice(&rec), TakeOver::No(_)));
        rec.program = "devin".into();
        assert!(
            matches!(resume_choice(&rec), TakeOver::No(text) if text.contains("does not report"))
        );
        assert!(matches!(fork_choice(&rec), TakeOver::No(_)));
        rec.session = Some("marked-article".into());
        assert_eq!(resume_choice(&rec), TakeOver::ById("marked-article".into()));
        assert!(matches!(fork_choice(&rec), TakeOver::No(_)));
        rec.session = None;
        rec.program = "cursor".into();
        assert!(matches!(resume_choice(&rec), TakeOver::No(_)));
    }

    #[test]
    fn filter_process_table_drops_app_tree_and_groups_remaining() {
        let table = vec![
            (103, 102, "roomia".into()),    // new session's MCP server (under app)
            (102, 101, "claude".into()),    // new session CLI (under app)
            (101, 100, "sh".into()),        // child of app
            (100, 50, "roomia-app".into()), // app itself
            (202, 201, "cargo".into()),     // grandchild of old leader (200)
            (201, 200, "sh".into()),        // child of old leader (200)
            (300, 1, "sleep".into()),       // unrelated process
            (301, 1, "roomia (deleted)".into()), // replaced binary, unrelated
            (203, 201, "roomia (deleted)".into()), // replaced binary, under old leader
        ];
        let result = filter_process_table(&table, 100, 200);
        assert_eq!(
            result,
            vec![
                LeftoverProcess {
                    pid: 201,
                    name: "sh".into(),
                    reason: LeftoverReason::OldLeader,
                },
                LeftoverProcess {
                    pid: 202,
                    name: "cargo".into(),
                    reason: LeftoverReason::OldLeader,
                },
                LeftoverProcess {
                    pid: 203,
                    name: "roomia (deleted)".into(),
                    reason: LeftoverReason::OldLeader,
                },
                LeftoverProcess {
                    pid: 300,
                    name: "sleep".into(),
                    reason: LeftoverReason::Other,
                },
                LeftoverProcess {
                    pid: 301,
                    name: "roomia (deleted)".into(),
                    reason: LeftoverReason::Other,
                },
            ]
        );
    }

    /// Once the old leader (200) has exited, its child belongs to init, so the parent chain no
    /// longer shows where it came from. The app's text for `Other` must allow for that.
    #[test]
    fn filter_process_table_lists_a_reparented_child_as_other() {
        let table = vec![(201, 1, "sh".into()), (202, 201, "sleep".into())];
        let result = filter_process_table(&table, 100, 200);
        assert_eq!(result.len(), 2);
        assert!(
            result
                .iter()
                .all(|process| process.reason == LeftoverReason::Other)
        );
    }

    #[test]
    fn filter_process_table_handles_cycles_and_missing_pids() {
        let table = vec![
            (5, 5, "self-loop".into()),
            (10, 11, "cycle-a".into()),
            (11, 10, "cycle-b".into()),
            (20, 1, "unrelated".into()),
        ];
        // Missing app_pid drops nothing; cycles do not hang and land in Other.
        let result = filter_process_table(&table, 999, 0);
        assert_eq!(
            result,
            vec![
                LeftoverProcess {
                    pid: 5,
                    name: "self-loop".into(),
                    reason: LeftoverReason::Other,
                },
                LeftoverProcess {
                    pid: 10,
                    name: "cycle-a".into(),
                    reason: LeftoverReason::Other,
                },
                LeftoverProcess {
                    pid: 11,
                    name: "cycle-b".into(),
                    reason: LeftoverReason::Other,
                },
                LeftoverProcess {
                    pid: 20,
                    name: "unrelated".into(),
                    reason: LeftoverReason::Other,
                },
            ]
        );
        // When app_pid is part of a cycle, the whole cycle is dropped.
        let result = filter_process_table(&table, 10, 0);
        assert_eq!(
            result,
            vec![
                LeftoverProcess {
                    pid: 5,
                    name: "self-loop".into(),
                    reason: LeftoverReason::Other,
                },
                LeftoverProcess {
                    pid: 20,
                    name: "unrelated".into(),
                    reason: LeftoverReason::Other,
                },
            ]
        );
    }
}
