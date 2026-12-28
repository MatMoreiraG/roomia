//! Host resource snapshots and admission decisions for concurrent jobs.

use roomia_platform::fs::FileLock as _;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use roomia_platform::process::{birth, pid_is_running};

use crate::jobs::{current_boot, from_earlier_boot};
use crate::state::UnlockOnDrop;

#[derive(Debug, PartialEq)]
pub struct Snapshot {
    pub mem_available_mb: u64,
    pub cpu_pressure_avg10: f64,
    pub mem_pressure_avg10: f64,
}

impl Snapshot {
    #[cfg(target_os = "linux")]
    pub fn read() -> io::Result<Self> {
        let [meminfo, cpu, mem] = crate::platform::linux::read_resource_counters()?;
        Self::parse(&meminfo, &cpu, &mem)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn read() -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "resource snapshots require Linux",
        ))
    }

    pub fn parse(meminfo: &str, cpu: &str, mem: &str) -> io::Result<Self> {
        let mem_available_kb = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid or missing MemAvailable",
                )
            })?;

        Ok(Self {
            mem_available_mb: mem_available_kb / 1024,
            cpu_pressure_avg10: pressure_avg10(cpu),
            mem_pressure_avg10: pressure_avg10(mem),
        })
    }
}

fn pressure_avg10(pressure: &str) -> f64 {
    pressure
        .lines()
        .map(str::split_whitespace)
        .find_map(|mut fields| {
            if fields.next() == Some("some") {
                fields.find_map(|field| field.strip_prefix("avg10="))
            } else {
                None
            }
        })
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| (0.0..=100.0).contains(value))
        .unwrap_or(0.0)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Cost {
    pub peak_mb: u64,
    /// How many measured runs the number comes from; 0 for a language default.
    pub learned_runs: usize,
}

pub fn default_cost(language: &str) -> Cost {
    let peak_mb = match language.to_ascii_lowercase().as_str() {
        "rust" => 4096,
        "python" => 1024,
        "go" => 2048,
        "java" => 3072,
        _ => 1536, // Node and all other languages.
    };
    Cost {
        peak_mb,
        learned_runs: 0,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub reserve_desktop_mb: u64,
    pub max_cpu_pressure: f64,
    pub max_mem_pressure: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            reserve_desktop_mb: 3072,
            max_cpu_pressure: 40.0,
            max_mem_pressure: 10.0,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Admit,
    Wait { reason: String },
}

pub fn admit(
    snapshot: &Snapshot,
    reserved_mb: u64,
    cost: &Cost,
    policy: &Policy,
    running: usize,
) -> Decision {
    // Let the first job start even when the host is below the configured limits.
    if running == 0 {
        return Decision::Admit;
    }

    let free_mb = snapshot
        .mem_available_mb
        .saturating_sub(policy.reserve_desktop_mb)
        .saturating_sub(reserved_mb);
    if free_mb < cost.peak_mb {
        let held = match reserved_mb {
            0 => String::new(),
            mb => format!(", {mb} MB held by other test runs"),
        };
        let learned = match cost.learned_runs {
            0 => String::new(),
            runs => format!(", learned from {runs} runs"),
        };
        return Decision::Wait {
            reason: format!(
                "waiting for memory: needs {} MB; {} MB available, {} MB kept for the desktop{held}{learned}",
                cost.peak_mb, snapshot.mem_available_mb, policy.reserve_desktop_mb
            ),
        };
    }

    for (resource, pressure, limit) in [
        ("CPU", snapshot.cpu_pressure_avg10, policy.max_cpu_pressure),
        (
            "memory",
            snapshot.mem_pressure_avg10,
            policy.max_mem_pressure,
        ),
    ] {
        if pressure < limit {
            continue;
        }
        return Decision::Wait {
            reason: format!("waiting for {resource} pressure, {pressure}% avg10, limit {limit}%"),
        };
    }

    Decision::Admit
}

/// The language of a gate command, for [`default_cost`]: the first word that names a tool.
pub fn command_language(command: &str) -> &'static str {
    command
        .split(|c: char| c.is_whitespace() || ";&|()".contains(c))
        .filter_map(|word| word.rsplit('/').next())
        .find_map(|word| match word {
            "cargo" => Some("rust"),
            "npm" | "npx" | "pnpm" | "yarn" | "node" => Some("node"),
            "pytest" | "python" | "python3" => Some("python"),
            "go" => Some("go"),
            _ => None,
        })
        .unwrap_or("other")
}

/// Where the gates of one room (separate processes) record what they reserved, and the limits
/// they share.
#[derive(Clone, Debug, PartialEq)]
pub struct Gate {
    pub dir: PathBuf,
    pub policy: Policy,
    /// Most gates that may hold a slot at once across the room; 0 means no cap. A gate takes
    /// its slot under the ledger lock and keeps it for its whole run, so the cap counts gates,
    /// not commands (issue 268).
    pub max_parallel: usize,
    /// Whether this gate gives way to a waiting one that does not: `roomia check` yields, the
    /// merge gate does not (#342). Gates that yield also take turns among themselves, oldest
    /// first.
    pub yields: bool,
}

impl Gate {
    /// The room state folder the ledger lives in, where the learned costs are kept too.
    pub fn room_state(&self) -> Option<&Path> {
        self.dir.parent()
    }
}

/// The wait between two asks starts at the first and doubles up to the second.
pub const MIN_BACKOFF: Duration = Duration::from_secs(2);
pub const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// How often a waiting gate looks for a cancel.
const POLL: Duration = Duration::from_millis(100);

/// One running gate's entry in the ledger. The file `<pid>` holds
/// `RESERVED_MB START_UNIX_SECS PROCESS_BIRTH boot=BOOT`. A dash means the birth time was
/// unavailable. Entries of older versions, and of systems that name no boot, have no `boot=`.
/// Dropping it removes the file.
#[derive(Debug)]
pub struct Reservation {
    path: PathBuf,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug)]
pub enum Admission {
    /// The command may start. Hold the reservation until it ends; there is none when the ledger
    /// could not be used.
    Admitted(Option<Reservation>),
    Cancelled,
}

/// The extension of the file `<pid>.waiting`, by which a gate that does not yield says it
/// waits. It holds `PEAK_MB UNIX_SECS PROCESS_BIRTH boot=BOOT`, like a ledger entry.
const WAITING: &str = "waiting";

/// The extension of the file `<pid>.queued`, by which a gate that yields keeps its place while
/// it waits. It holds `PEAK_MB UNIX_SECS PROCESS_BIRTH ARRIVAL_NANOS boot=BOOT`.
const QUEUED: &str = "queued";

/// The extension of the file `<pid>.slot`, by which a gate holds its parallel-gate slot for the
/// whole run. It holds `0 UNIX_SECS PROCESS_BIRTH boot=BOOT`, like a ledger entry with no
/// reserved memory. One process runs one gate at a time, so the pid names the gate.
const SLOT: &str = "slot";

/// A mark not rewritten for this long no longer counts, so a waiter that stopped asking without
/// removing it (cancelled between asks, hung) cannot hold others back for good. It is well over
/// [`MAX_BACKOFF`], the longest a waiter goes between two asks.
const MARK_STALE: Duration = Duration::from_secs(60);

/// The peak of a mark whose cost is not known yet: nothing that yields may start.
const UNKNOWN_PEAK: u64 = u64::MAX;

fn mark_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.{WAITING}"))
}

fn queued_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.{QUEUED}"))
}

fn slot_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.{SLOT}"))
}

/// When a waiter arrived; a lower number is older.
pub fn arrival_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
        })
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The text of this process's ledger entry or waiting mark; a queue mark also says when it
/// arrived. The boot comes last, where older versions do not look.
fn own_record(mb: u64, arrived: Option<u64>) -> String {
    let process_birth =
        birth(std::process::id()).map_or_else(|| "-".to_owned(), |value| value.to_string());
    let mut record = format!("{mb} {} {process_birth}", unix_secs());
    if let Some(arrived) = arrived {
        record.push_str(&format!(" {arrived}"));
    }
    if let Some(boot) = current_boot() {
        record.push_str(&format!(" {BOOT_FIELD}{boot}"));
    }
    record.push('\n');
    record
}

const BOOT_FIELD: &str = "boot=";

/// Whether a ledger entry or mark was written before the last reboot.
fn written_before_reboot(text: &str) -> bool {
    let boot = text
        .split_whitespace()
        .find_map(|field| field.strip_prefix(BOOT_FIELD))
        .and_then(|boot| boot.parse().ok());
    from_earlier_boot(boot)
}

/// A live, fresh mark of another process.
struct Mark {
    pid: u32,
    peak_mb: u64,
    /// Only queue marks have it.
    arrived: Option<u64>,
}

/// The live, fresh marks with `extension` left by other processes. Marks of dead or reused pids
/// and stale ones are deleted. This process's own mark does not count.
fn live_marks(
    dir: &Path,
    extension: &str,
    process_birth: impl Fn(u32) -> Option<u64>,
) -> io::Result<Vec<Mark>> {
    let mut marks = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|found| found != extension) {
            continue;
        }
        let pid = path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<u32>().ok());
        if pid == Some(std::process::id()) {
            continue;
        }
        let text = fs::read_to_string(&path).ok();
        if let (Some(pid), Some(text)) = (pid, text) {
            let mut fields = text
                .split_whitespace()
                .filter(|field| !field.starts_with(BOOT_FIELD));
            let mut number = || fields.next().map(|field| field.parse::<u64>().ok());
            let (mb, written, recorded_birth, arrived) = (
                number().flatten(),
                number().flatten(),
                number().flatten(),
                number().flatten(),
            );
            if let (Some(peak_mb), Some(written)) = (mb, written)
                && unix_secs().abs_diff(written) < MARK_STALE.as_secs()
                && !written_before_reboot(&text)
                && pid_is_running(pid)
                && recorded_birth.is_none_or(|recorded| {
                    process_birth(pid).is_none_or(|current| current == recorded)
                })
            {
                marks.push(Mark {
                    pid,
                    peak_mb,
                    arrived,
                });
                continue;
            }
        }
        let _ = fs::remove_file(&path);
    }
    Ok(marks)
}

/// Whether starting now would delay the gates ahead, which need `ahead_mb` and `ahead_slots`:
/// starting is fine only when they and this one all still fit, in slots and in memory.
#[allow(clippy::too_many_arguments)]
fn would_delay(
    ahead_mb: u64,
    ahead_slots: usize,
    snapshot: Option<&Snapshot>,
    reserved_mb: u64,
    cost: &Cost,
    policy: &Policy,
    running: usize,
    max_parallel: usize,
) -> bool {
    let no_slot = max_parallel > 0 && running + ahead_slots >= max_parallel;
    let no_memory = snapshot.is_some_and(|snapshot| {
        snapshot
            .mem_available_mb
            .saturating_sub(policy.reserve_desktop_mb)
            .saturating_sub(reserved_mb)
            < ahead_mb.saturating_add(cost.peak_mb)
    });
    ahead_mb == UNKNOWN_PEAK || no_slot || no_memory
}

/// Why a gate that yields and arrived at `arrived` must wait for others: first a waiting gate
/// that does not yield, then the yielding ones that arrived before it. Marks that cannot be
/// scanned count as none, so the caller still records what it admits.
fn turn_refusal(
    gate: &Gate,
    snapshot: Option<&Snapshot>,
    reserved_mb: u64,
    cost: &Cost,
    running: usize,
    arrived: u64,
) -> Option<String> {
    // Once this gate holds a slot, its command takes no new slot, and yielding to a waiter
    // that has no slot yet could deadlock if that waiter needs this gate's own slot.
    let holds_slot = slot_path(&gate.dir, std::process::id()).exists();
    let max_parallel = if holds_slot { 0 } else { gate.max_parallel };
    let counts = |mark: &Mark| !holds_slot || slot_path(&gate.dir, mark.pid).exists();
    let delays = |ahead_mb, ahead_slots| {
        would_delay(
            ahead_mb,
            ahead_slots,
            snapshot,
            reserved_mb,
            cost,
            &gate.policy,
            running,
            max_parallel,
        )
    };
    let merge_mb = live_marks(&gate.dir, WAITING, birth)
        .unwrap_or_default()
        .iter()
        .filter(|mark| counts(mark))
        .map(|mark| mark.peak_mb)
        .max();
    if let Some(peak_mb) = merge_mb
        && delays(peak_mb, 1)
    {
        return Some("waiting for the merge gate, which is waiting to start".to_owned());
    }
    let me = (arrived, std::process::id());
    let older: Vec<u64> = live_marks(&gate.dir, QUEUED, birth)
        .unwrap_or_default()
        .iter()
        .filter(|mark| counts(mark) && mark.arrived.is_some_and(|then| (then, mark.pid) < me))
        .map(|mark| mark.peak_mb)
        .collect();
    if older.is_empty() {
        return None;
    }
    let ahead_mb = older
        .iter()
        .fold(merge_mb.unwrap_or(0), |sum, mb| sum.saturating_add(*mb));
    let ahead_slots = older.len() + usize::from(merge_mb.is_some());
    delays(ahead_mb, ahead_slots).then(|| {
        format!(
            "waiting for its turn: {} older `roomia check` runs wait to start",
            older.len()
        )
    })
}

/// The reserved MB of a live ledger record written by `pid`: written this boot, the pid still
/// runs and its birth matches the recorded one. `None` for a dead, reused or earlier-boot pid.
fn live_record(pid: u32, text: &str, process_birth: impl Fn(u32) -> Option<u64>) -> Option<u64> {
    let mut fields = text.split_whitespace();
    let mb = fields.next()?.parse::<u64>().ok()?;
    let recorded_birth = fields.nth(1).and_then(|field| field.parse::<u64>().ok());
    (!written_before_reboot(text)
        && pid_is_running(pid)
        && recorded_birth
            .is_none_or(|recorded| process_birth(pid).is_none_or(|current| current == recorded)))
    .then_some(mb)
}

/// The sum and count of live ledger entries. Entries for dead or reused pids are deleted.
fn live_entries(
    dir: &Path,
    process_birth: impl Fn(u32) -> Option<u64>,
) -> io::Result<(u64, usize)> {
    let (mut reserved_mb, mut running) = (0, 0);
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        // Marks and slots are not running commands; `live_marks` and `live_slots` read them.
        if path.extension().is_some_and(|extension| {
            extension == WAITING || extension == QUEUED || extension == SLOT
        }) {
            continue;
        }
        let pid = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<u32>().ok());
        let text = fs::read_to_string(&path).ok();
        let live = pid
            .zip(text)
            .and_then(|(pid, text)| live_record(pid, &text, &process_birth));
        if let Some(mb) = live {
            reserved_mb += mb;
            running += 1;
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    Ok((reserved_mb, running))
}

/// How many gate slots are held now: live `<pid>.slot` files, the caller's own included.
/// Slots of dead or reused pids are deleted.
fn live_slots(dir: &Path, process_birth: impl Fn(u32) -> Option<u64>) -> io::Result<usize> {
    let mut held = 0;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != SLOT) {
            continue;
        }
        let pid = path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<u32>().ok());
        let text = fs::read_to_string(&path).ok();
        let live = pid
            .zip(text)
            .and_then(|(pid, text)| live_record(pid, &text, &process_birth));
        if live.is_some() {
            held += 1;
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(held)
}

/// How many gate commands run now under the room's ledger (dead entries are cleaned). A ledger
/// that cannot be used counts as none.
#[cfg(test)]
pub fn running_gates(gate: &Gate) -> usize {
    let count = || -> io::Result<usize> {
        fs::create_dir_all(&gate.dir)?;
        let lock = roomia_platform::fs::open_dir_lock(&gate.dir)?;
        lock.lock_file()?;
        let _lock = UnlockOnDrop(lock);
        if !gate.yields {
            let mark = mark_path(&gate.dir, std::process::id());
            let _ = fs::write(mark, own_record(UNKNOWN_PEAK, None));
        }
        Ok(live_entries(&gate.dir, birth)?.1)
    };
    count().unwrap_or(0)
}

/// How many gate slots are held now under the room's ledger (dead holders are cleaned), the
/// caller's own included once it took one. Like `running_gates`, each ask of a gate that
/// does not yield also leaves its waiting mark. A ledger that cannot be used counts as none.
pub fn gate_slots(gate: &Gate) -> usize {
    let count = || -> io::Result<usize> {
        fs::create_dir_all(&gate.dir)?;
        let lock = roomia_platform::fs::open_dir_lock(&gate.dir)?;
        lock.lock_file()?;
        let _lock = UnlockOnDrop(lock);
        if !gate.yields {
            let mark = mark_path(&gate.dir, std::process::id());
            let _ = fs::write(mark, own_record(UNKNOWN_PEAK, None));
        }
        live_slots(&gate.dir, birth)
    };
    count().unwrap_or(0)
}

/// The gate slots held now, the caller's own included; unlike [`gate_slots`] it leaves no
/// waiting mark. A ledger that cannot be used counts as none.
pub(crate) fn held_gate_slots(gate: &Gate) -> usize {
    let count = || -> io::Result<usize> {
        let lock = roomia_platform::fs::open_dir_lock(&gate.dir)?;
        lock.lock_file()?;
        let _lock = UnlockOnDrop(lock);
        live_slots(&gate.dir, birth)
    };
    count().unwrap_or(0)
}

/// Removes this process's waiting mark when dropped, for a gate that does not yield.
pub(crate) fn waiting_guard(gate: &Gate) -> Option<Reservation> {
    (!gate.yields).then(|| Reservation {
        path: mark_path(&gate.dir, std::process::id()),
    })
}

/// Removes this process's queue mark when dropped, for a gate that yields.
pub(crate) fn queued_guard(gate: &Gate) -> Option<Reservation> {
    gate.yields.then(|| Reservation {
        path: queued_path(&gate.dir, std::process::id()),
    })
}

/// Reads the ledger, decides and writes this process's entry while holding the ledger lock, so
/// two gates cannot both pass the check. The parallel cap is enforced even without a snapshot;
/// with no snapshot, memory and pressure checks are skipped.
///
/// A gate that yields is also refused when it would delay a waiting one that does not, or one
/// that yields and arrived before `arrived`. Each leaves its mark here when refused.
fn try_admit(
    gate: &Gate,
    snapshot: Option<&Snapshot>,
    cost: &Cost,
    arrived: u64,
) -> io::Result<Result<Reservation, String>> {
    let Gate {
        dir,
        policy,
        max_parallel,
        yields,
    } = gate;
    let max_parallel = *max_parallel;
    fs::create_dir_all(dir)?;
    let lock = roomia_platform::fs::open_dir_lock(dir)?;
    lock.lock_file()?;
    let _lock = UnlockOnDrop(lock);
    let (reserved_mb, running) = live_entries(dir, birth)?;
    let refusal = if max_parallel > 0 && running > 0 && running >= max_parallel {
        Some(format!(
            "waiting for a gate slot, {running} running, limit {max_parallel}"
        ))
    } else if let Some(snapshot) = snapshot
        && let Decision::Wait { reason } = admit(snapshot, reserved_mb, cost, policy, running)
    {
        Some(reason)
    } else if *yields {
        turn_refusal(gate, snapshot, reserved_mb, cost, running, arrived)
    } else {
        None
    };
    let pid = std::process::id();
    if let Some(reason) = refusal {
        // Best effort: an error here would read as an unusable ledger and admit the gate.
        let _ = if *yields {
            let record = own_record(cost.peak_mb, Some(arrived));
            fs::write(queued_path(dir, pid), record)
        } else {
            fs::write(mark_path(dir, pid), own_record(cost.peak_mb, None))
        };
        return Ok(Err(reason));
    }
    let path = dir.join(pid.to_string());
    fs::write(&path, own_record(cost.peak_mb, None))?;
    let _ = fs::remove_file(if *yields {
        queued_path(dir, pid)
    } else {
        mark_path(dir, pid)
    });
    Ok(Ok(Reservation { path }))
}

/// Why a gate that yields must wait for its slot: taking it would leave none for a gate that
/// does not yield and waits, or for the gates that yield and arrived before `arrived`. While
/// slots remain for all of them there is no wait; memory is not counted here, the commands'
/// own admission checks it.
fn slot_turn_refusal(gate: &Gate, held: usize, arrived: u64) -> Option<String> {
    let Gate {
        dir, max_parallel, ..
    } = gate;
    if *max_parallel == 0 {
        return None;
    }
    // A waiter that already holds a slot is already counted in `held`.
    let needs_slot = |mark: &Mark| !slot_path(dir, mark.pid).exists();
    let merge_waiting = live_marks(dir, WAITING, birth)
        .unwrap_or_default()
        .iter()
        .any(needs_slot);
    if merge_waiting && held + 1 >= *max_parallel {
        return Some("waiting for the merge gate, which is waiting to start".to_owned());
    }
    let me = (arrived, std::process::id());
    let older = live_marks(dir, QUEUED, birth)
        .unwrap_or_default()
        .iter()
        .filter(|mark| needs_slot(mark) && mark.arrived.is_some_and(|then| (then, mark.pid) < me))
        .count();
    let ahead = older + usize::from(merge_waiting);
    (held + ahead >= *max_parallel)
        .then(|| format!("waiting for its turn: {older} older `roomia check` runs wait to start"))
}

/// Takes this process's gate slot under the ledger lock when fewer than `max_parallel` gates
/// hold one (`0` takes it unconditionally) and writes `<pid>.slot`, so the count and the take
/// are atomic: gates cannot all see a free slot before any of them registers (issue 268). The
/// slot is kept until the reservation drops, for the gate's whole run rather than one command,
/// and a dead holder's slot is freed by the ledger's pid checks. A gate that yields refuses
/// the slot its take would leave none for the gates ahead of it. Each refusal leaves this
/// process's mark like [`try_admit`]. A ledger that cannot be used admits with no reservation.
fn try_slot(gate: &Gate, arrived: u64) -> io::Result<Result<Reservation, String>> {
    let Gate {
        dir,
        max_parallel,
        yields,
        ..
    } = gate;
    fs::create_dir_all(dir)?;
    let lock = roomia_platform::fs::open_dir_lock(dir)?;
    lock.lock_file()?;
    let _lock = UnlockOnDrop(lock);
    let held = live_slots(dir, birth)?;
    let refusal = if *max_parallel > 0 && held >= *max_parallel {
        Some(format!(
            "waiting for a gate slot, {held} gates running, limit {max_parallel}"
        ))
    } else if *yields {
        slot_turn_refusal(gate, held, arrived)
    } else {
        None
    };
    let pid = std::process::id();
    if let Some(reason) = refusal {
        // Best effort: an error here would read as an unusable ledger and admit the gate.
        let _ = if *yields {
            fs::write(
                queued_path(dir, pid),
                own_record(UNKNOWN_PEAK, Some(arrived)),
            )
        } else {
            fs::write(mark_path(dir, pid), own_record(UNKNOWN_PEAK, None))
        };
        return Ok(Err(reason));
    }
    let path = slot_path(dir, pid);
    fs::write(&path, own_record(0, None))?;
    let _ = fs::remove_file(if *yields {
        queued_path(dir, pid)
    } else {
        mark_path(dir, pid)
    });
    Ok(Ok(Reservation { path }))
}

/// Waits until a command that costs `cost` may start under the room's ledger, and reserves its
/// memory. The caller picks the cost: [`default_cost`] of [`command_language`], or what the room
/// learned (`admission_costs::cost_for`).
///
/// Gates that yield are admitted in the order of `arrived` ([`arrival_now`], taken once per run
/// so its later commands keep the run's place): a younger one starts first only when it and
/// every older waiter fit together.
///
/// Each refusal is passed to `waiting` (the job phase); the wait between asks doubles from
/// `backoff.0` up to `backoff.1`. `cancelled` is checked while waiting. A host without a
/// snapshot, or a ledger that cannot be used, admits at once.
pub fn acquire(
    gate: &Gate,
    cost: &Cost,
    arrived: u64,
    snapshot: impl Fn() -> io::Result<Snapshot>,
    waiting: impl Fn(&str),
    cancelled: impl Fn() -> bool,
    backoff: (Duration, Duration),
) -> Admission {
    // Removes this gate's mark however the wait ends.
    let _mark = waiting_guard(gate);
    let _place = gate.yields.then(|| Reservation {
        path: queued_path(&gate.dir, std::process::id()),
    });
    let mut delay = backoff.0;
    loop {
        if cancelled() {
            return Admission::Cancelled;
        }
        let snapshot = snapshot().ok();
        match try_admit(gate, snapshot.as_ref(), cost, arrived) {
            Ok(Ok(reservation)) => return Admission::Admitted(Some(reservation)),
            Ok(Err(reason)) => waiting(&reason),
            Err(_) => return Admission::Admitted(None),
        }
        let until = Instant::now() + delay;
        while !cancelled() && Instant::now() < until {
            std::thread::sleep(until.saturating_duration_since(Instant::now()).min(POLL));
        }
        delay = (delay * 2).min(backoff.1);
    }
}

/// Waits until this process may hold a gate slot and takes it for the gate's whole run, not
/// one command: the parallel cap counts gates (issue 268). The slot is kept until the returned
/// reservation drops; a dead holder's slot is freed by the ledger's pid checks, so a gate that
/// dies cannot block the others. `waiting` gets each refusal, `cancelled` ends the wait, and a
/// ledger that cannot be used admits at once with no reservation.
pub fn acquire_slot(
    gate: &Gate,
    arrived: u64,
    waiting: impl Fn(&str),
    cancelled: impl Fn() -> bool,
    backoff: (Duration, Duration),
) -> Admission {
    // Removes this gate's mark however the wait ends.
    let _mark = waiting_guard(gate);
    let _place = queued_guard(gate);
    let mut delay = backoff.0;
    loop {
        if cancelled() {
            return Admission::Cancelled;
        }
        match try_slot(gate, arrived) {
            Ok(Ok(reservation)) => return Admission::Admitted(Some(reservation)),
            Ok(Err(reason)) => waiting(&reason),
            Err(_) => return Admission::Admitted(None),
        }
        let until = Instant::now() + delay;
        while !cancelled() && Instant::now() < until {
            std::thread::sleep(until.saturating_duration_since(Instant::now()).min(POLL));
        }
        delay = (delay * 2).min(backoff.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mem_available_and_some_avg10() {
        let snapshot = Snapshot::parse(
            "MemTotal: 16777216 kB\nMemFree: 1024 kB\nMemAvailable: 6291457 kB\n",
            "full avg10=99.00 avg60=0.00 total=37\nsome avg10=12.34 avg60=1.00 total=42\n",
            "some avg10=5.67 avg60=2.00 total=15\nfull avg10=3.00 avg60=0.00 total=12\n",
        )
        .unwrap();
        assert_eq!(snapshot.mem_available_mb, 6144);
        assert_eq!(snapshot.cpu_pressure_avg10, 12.34);
        assert_eq!(snapshot.mem_pressure_avg10, 5.67);
    }

    #[test]
    fn missing_pressure_defaults_to_zero_and_missing_mem_available_is_an_error() {
        let snapshot = Snapshot::parse("MemAvailable: 1024 kB\n", "", "").unwrap();
        assert_eq!(snapshot.cpu_pressure_avg10, 0.0);
        assert_eq!(snapshot.mem_pressure_avg10, 0.0);
        assert!(Snapshot::parse("MemFree: 1024 kB\n", "", "").is_err());
    }

    #[test]
    fn defaults_by_language() {
        for (language, peak_mb) in [
            ("Rust", 4096),
            ("Node", 1536),
            ("Python", 1024),
            ("Go", 2048),
            ("Java", 3072),
            ("other", 1536),
        ] {
            assert_eq!(
                default_cost(language),
                Cost {
                    peak_mb,
                    learned_runs: 0
                },
                "{language}"
            );
        }
    }

    #[test]
    fn admits_when_idle() {
        let snapshot = Snapshot {
            mem_available_mb: 0,
            cpu_pressure_avg10: 100.0,
            mem_pressure_avg10: 100.0,
        };
        assert_eq!(
            admit(
                &snapshot,
                4096,
                &default_cost("rust"),
                &Policy::default(),
                0
            ),
            Decision::Admit
        );
    }

    #[test]
    fn refuses_at_max_parallel_cap_and_admits_when_uncapped() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate(dir.path());
        let snapshot = Snapshot {
            mem_available_mb: 32_768,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        let cost = default_cost("rust");
        let (mut first, _) = other_gate(&gate, 1024);
        let (mut second, _) = other_gate(&gate, 1024);

        let capped = Gate {
            max_parallel: 2,
            ..gate.clone()
        };
        let refused = try_admit(&capped, Some(&snapshot), &cost, 0).unwrap();
        let uncapped = try_admit(&gate, Some(&snapshot), &cost, 0).unwrap();

        first.kill().unwrap();
        first.wait().unwrap();
        second.kill().unwrap();
        second.wait().unwrap();

        let reason = refused.unwrap_err();
        assert!(reason.contains("gate slot"), "{reason}");
        assert!(uncapped.is_ok());
    }

    #[test]
    fn admits_first_command_regardless_of_cap() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate(dir.path());
        let tight = Snapshot {
            mem_available_mb: 0,
            cpu_pressure_avg10: 100.0,
            mem_pressure_avg10: 100.0,
        };
        let capped = Gate {
            max_parallel: 1,
            ..gate
        };
        let admitted = try_admit(&capped, Some(&tight), &default_cost("rust"), 0).unwrap();
        assert!(admitted.is_ok());
    }

    #[test]
    fn waits_for_memory() {
        let snapshot = Snapshot {
            mem_available_mb: 6172,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        assert_eq!(
            admit(
                &snapshot,
                0,
                &Cost {
                    peak_mb: 4500,
                    learned_runs: 0
                },
                &Policy::default(),
                1
            ),
            Decision::Wait {
                reason: "waiting for memory: needs 4500 MB; 6172 MB available, 3072 MB kept for the desktop"
                    .to_owned(),
            }
        );
    }

    #[test]
    fn says_when_the_cost_was_learned() {
        let snapshot = Snapshot {
            mem_available_mb: 6172,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        let cost = Cost {
            peak_mb: 4500,
            learned_runs: 7,
        };
        assert_eq!(
            admit(&snapshot, 0, &cost, &Policy::default(), 1),
            Decision::Wait {
                reason: "waiting for memory: needs 4500 MB; 6172 MB available, 3072 MB kept for the desktop, learned from 7 runs"
                    .to_owned(),
            }
        );
    }

    #[test]
    fn says_when_the_free_memory_clamps_to_zero() {
        let snapshot = Snapshot {
            mem_available_mb: 1000,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        let cost = Cost {
            peak_mb: 4096,
            learned_runs: 0,
        };
        assert_eq!(
            admit(&snapshot, 4096, &cost, &Policy::default(), 1),
            Decision::Wait {
                reason: "waiting for memory: needs 4096 MB; 1000 MB available, 3072 MB kept for the desktop, 4096 MB held by other test runs"
                    .to_owned(),
            }
        );
    }

    #[test]
    fn waits_at_pressure_limits() {
        let mut snapshot = Snapshot {
            mem_available_mb: 8192,
            cpu_pressure_avg10: 40.0,
            mem_pressure_avg10: 0.0,
        };
        let policy = Policy::default();
        let cost = default_cost("rust");
        assert_eq!(
            admit(&snapshot, 0, &cost, &policy, 1),
            Decision::Wait {
                reason: "waiting for CPU pressure, 40% avg10, limit 40%".to_owned(),
            }
        );

        snapshot.cpu_pressure_avg10 = 39.9;
        snapshot.mem_pressure_avg10 = 10.0;
        assert_eq!(
            admit(&snapshot, 0, &cost, &policy, 1),
            Decision::Wait {
                reason: "waiting for memory pressure, 10% avg10, limit 10%".to_owned(),
            }
        );
    }

    #[test]
    fn counts_reserved_memory() {
        let snapshot = Snapshot {
            mem_available_mb: 8192,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        let policy = Policy::default();
        let cost = default_cost("rust");
        assert_eq!(admit(&snapshot, 1024, &cost, &policy, 1), Decision::Admit);
        assert_eq!(
            admit(&snapshot, 1025, &cost, &policy, 1),
            Decision::Wait {
                reason: "waiting for memory: needs 4096 MB; 8192 MB available, 3072 MB kept for the desktop, 1025 MB held by other test runs"
                    .to_owned(),
            }
        );
    }

    use std::{
        process::{Child, Command},
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    const FAST: (Duration, Duration) = (Duration::from_millis(10), Duration::from_millis(20));

    fn roomy() -> io::Result<Snapshot> {
        Ok(Snapshot {
            mem_available_mb: 8192,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        })
    }

    fn gate(dir: &Path) -> Gate {
        Gate {
            dir: dir.join("admission"),
            policy: Policy::default(),
            max_parallel: 0,
            yields: false,
        }
    }

    fn roomia_check(dir: &Path) -> Gate {
        Gate {
            yields: true,
            ..gate(dir)
        }
    }

    /// A live process other than the test, with a waiting mark written `age` seconds ago.
    fn other_waiter(gate: &Gate, peak_mb: u64, age: u64) -> (Child, PathBuf) {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        fs::create_dir_all(&gate.dir).unwrap();
        let path = mark_path(&gate.dir, child.id());
        fs::write(&path, format!("{peak_mb} {} -\n", unix_secs() - age)).unwrap();
        (child, path)
    }

    fn end(mut child: Child) {
        child.kill().unwrap();
        child.wait().unwrap();
    }

    fn ask(gate: &Gate, mem_available_mb: u64) -> Result<Reservation, String> {
        let snapshot = Snapshot {
            mem_available_mb,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        try_admit(gate, Some(&snapshot), &default_cost("rust"), 100).unwrap()
    }

    /// A live process other than the test, queued since `arrived`.
    fn other_queued(gate: &Gate, peak_mb: u64, arrived: u64) -> (Child, PathBuf) {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        fs::create_dir_all(&gate.dir).unwrap();
        let path = queued_path(&gate.dir, child.id());
        fs::write(&path, format!("{peak_mb} {} - {arrived}\n", unix_secs())).unwrap();
        (child, path)
    }

    #[test]
    fn a_roomia_check_waits_behind_an_older_one_that_needs_more() {
        let dir = tempfile::tempdir().unwrap();
        let check = roomia_check(dir.path());
        let (child, mark) = other_queued(&check, 7400, 1);
        // 3072 for the desktop, 7400 for the older one and 4096 for this one.
        let refused = ask(&check, 14_567);
        let own = queued_path(&check.dir, std::process::id());
        let queued = fs::read_to_string(&own).unwrap();
        let admitted = ask(&check, 14_568);
        end(child);
        let reason = refused.unwrap_err();
        assert!(reason.contains("1 older `roomia check` runs"), "{reason}");
        assert!(queued.starts_with("4096 "), "{queued}");
        // The arrival stays the fourth field, where older versions read it; the boot follows.
        let fields: Vec<&str> = queued.split_whitespace().collect();
        let boot = current_boot().map(|boot| format!("{BOOT_FIELD}{boot}"));
        assert_eq!(fields.get(3), Some(&"100"), "{queued}");
        assert_eq!(fields.get(4).copied(), boot.as_deref(), "{queued}");
        assert!(fields.len() <= 5 && queued.ends_with('\n'), "{queued}");
        assert!(admitted.is_ok());
        assert!(!own.exists());
        assert!(mark.exists());
    }

    #[test]
    fn every_older_waiter_counts_and_younger_ones_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let check = roomia_check(dir.path());
        let (first, _) = other_queued(&check, 4096, 1);
        let (second, _) = other_queued(&check, 4096, 2);
        let (younger, _) = other_queued(&check, 50_000, 200);
        // 3072 for the desktop and 4096 for each of the two older ones and this one.
        let refused = ask(&check, 15_359);
        let admitted = ask(&check, 15_360);
        end(first);
        end(second);
        end(younger);
        assert!(refused.is_err());
        assert!(admitted.is_ok());
    }

    #[test]
    fn the_last_slot_goes_to_the_older_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let check = Gate {
            max_parallel: 1,
            ..roomia_check(dir.path())
        };
        let (child, _mark) = other_queued(&check, 1024, 1);
        let refused = ask(&check, 64_000);
        end(child);
        assert!(refused.is_err());
    }

    #[test]
    fn a_dead_waiter_does_not_hold_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let check = roomia_check(dir.path());
        let (child, mark) = other_queued(&check, 50_000, 1);
        end(child);
        assert!(ask(&check, 8192).is_ok());
        assert!(!mark.exists());
    }

    #[test]
    fn a_merge_gate_ignores_and_keeps_queued_roomia_checks() {
        let dir = tempfile::tempdir().unwrap();
        let merge = gate(dir.path());
        let (child, mark) = other_queued(&merge, 50_000, 1);
        let admitted = ask(&merge, 8192);
        let kept = mark.exists();
        end(child);
        assert!(admitted.is_ok());
        assert!(kept);
    }

    #[test]
    fn a_roomia_check_keeps_its_place_while_it_waits_and_not_after() {
        let dir = tempfile::tempdir().unwrap();
        let check = roomia_check(dir.path());
        let (child, _entry) = other_gate(&check, 4096);
        let own = queued_path(&check.dir, std::process::id());
        let places = Mutex::new(Vec::new());
        let admission = acquire(
            &check,
            &default_cost("rust"),
            arrival_now(),
            roomy,
            |_| {
                let text = fs::read_to_string(&own).unwrap();
                places.lock().unwrap().push(text);
            },
            || places.lock().unwrap().len() >= 2,
            FAST,
        );
        end(child);
        assert!(matches!(admission, Admission::Cancelled));
        let places = places.lock().unwrap();
        let arrived = |text: &str| text.split_whitespace().nth(3).map(str::to_owned);
        assert!(arrived(&places[0]).is_some());
        assert_eq!(arrived(&places[0]), arrived(&places[1]));
        assert!(!own.exists());
    }

    #[test]
    fn a_roomia_check_waits_when_it_would_delay_a_waiting_merge_gate() {
        let dir = tempfile::tempdir().unwrap();
        let check = roomia_check(dir.path());
        let (child, mark) = other_waiter(&check, 7400, 0);
        // 3072 for the desktop, 7400 for the merge and 4096 for the check.
        let refused = ask(&check, 14_567);
        let admitted = ask(&check, 14_568);
        end(child);
        let reason = refused.unwrap_err();
        assert!(reason.contains("merge gate"), "{reason}");
        assert!(admitted.is_ok());
        assert!(mark.exists());
    }

    #[test]
    fn a_roomia_check_leaves_the_last_slot_to_a_waiting_merge_gate() {
        let dir = tempfile::tempdir().unwrap();
        let check = Gate {
            max_parallel: 1,
            ..roomia_check(dir.path())
        };
        let (child, _mark) = other_waiter(&check, 1024, 0);
        let refused = ask(&check, 64_000);
        end(child);
        assert!(refused.is_err());
    }

    #[test]
    fn a_merge_gate_does_not_yield_to_another_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let merge = gate(dir.path());
        let (child, _mark) = other_waiter(&merge, UNKNOWN_PEAK, 0);
        let admitted = ask(&merge, 8192);
        end(child);
        assert!(admitted.is_ok());
    }

    #[test]
    fn marks_of_dead_or_silent_waiters_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let check = roomia_check(dir.path());
        let (dead, dead_mark) = other_waiter(&check, UNKNOWN_PEAK, 0);
        end(dead);
        let (silent, silent_mark) = other_waiter(&check, UNKNOWN_PEAK, MARK_STALE.as_secs());
        let admitted = ask(&check, 8192);
        end(silent);
        assert!(admitted.is_ok());
        assert!(!dead_mark.exists());
        assert!(!silent_mark.exists());
    }

    #[test]
    fn a_merge_gate_is_marked_while_it_waits_and_not_after() {
        for cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let merge = gate(dir.path());
            let (child, entry) = other_gate(&merge, 4096);
            let mark = mark_path(&merge.dir, std::process::id());
            let marked = Mutex::new(Vec::new());
            let done = AtomicUsize::new(0);
            let admission = acquire(
                &merge,
                &default_cost("rust"),
                arrival_now(),
                roomy,
                |_| {
                    marked.lock().unwrap().push(fs::read_to_string(&mark).ok());
                    done.store(1, Ordering::SeqCst);
                    if !cancel {
                        fs::remove_file(&entry).unwrap();
                    }
                },
                || cancel && done.load(Ordering::SeqCst) == 1,
                FAST,
            );
            end(child);
            assert_eq!(matches!(admission, Admission::Cancelled), cancel);
            let marked = marked.lock().unwrap();
            assert!(marked[0].as_deref().unwrap().starts_with("4096 "));
            assert!(!mark.exists());
        }
    }

    #[test]
    fn counting_gates_marks_only_a_merge_gate() {
        let dir = tempfile::tempdir().unwrap();
        let mark = mark_path(&gate(dir.path()).dir, std::process::id());
        assert_eq!(running_gates(&roomia_check(dir.path())), 0);
        assert!(!mark.exists());
        assert_eq!(running_gates(&gate(dir.path())), 0);
        let text = fs::read_to_string(&mark).unwrap();
        assert!(text.starts_with(&format!("{UNKNOWN_PEAK} ")), "{text}");
        // A mark is not a running gate.
        assert_eq!(running_gates(&gate(dir.path())), 0);
    }

    #[test]
    fn try_admit_removes_waiting_mark_before_releasing_lock() {
        let dir = tempfile::tempdir().unwrap();
        let merge = gate(dir.path());
        let mark = mark_path(&merge.dir, std::process::id());
        assert_eq!(running_gates(&merge), 0);
        assert!(mark.exists());

        let reservation = try_admit(&merge, Some(&roomy().unwrap()), &default_cost("rust"), 0)
            .unwrap()
            .unwrap();
        assert!(!mark.exists());
        assert!(merge.dir.join(std::process::id().to_string()).exists());
        drop(reservation);

        // Also check when `try_admit` itself wrote the mark on an earlier refusal.
        let (child, entry) = other_gate(&merge, 4096);
        assert!(
            try_admit(&merge, Some(&roomy().unwrap()), &default_cost("rust"), 0)
                .unwrap()
                .is_err()
        );
        assert!(mark.exists());
        fs::remove_file(&entry).unwrap();
        let reservation = try_admit(&merge, Some(&roomy().unwrap()), &default_cost("rust"), 0)
            .unwrap()
            .unwrap();
        end(child);
        assert!(!mark.exists());
        drop(reservation);

        assert!(waiting_guard(&roomia_check(dir.path())).is_none());
    }

    /// A folder where the mark would be written makes the write fail; the gate stays refused.
    #[test]
    fn a_refusal_stands_when_its_mark_cannot_be_written() {
        for yields in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let gate = Gate {
                yields,
                ..gate(dir.path())
            };
            let (child, _entry) = other_gate(&gate, 4096);
            let pid = std::process::id();
            fs::create_dir(if yields {
                queued_path(&gate.dir, pid)
            } else {
                mark_path(&gate.dir, pid)
            })
            .unwrap();
            let asked = try_admit(&gate, Some(&roomy().unwrap()), &default_cost("rust"), 100);
            end(child);
            assert!(matches!(asked, Ok(Err(_))), "{asked:?}");
        }
    }

    /// A live process other than the test, to own a ledger entry.
    fn other_gate(gate: &Gate, reserved_mb: u64) -> (Child, PathBuf) {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        fs::create_dir_all(&gate.dir).unwrap();
        let path = gate.dir.join(child.id().to_string());
        fs::write(&path, format!("{reserved_mb} 0\n")).unwrap();
        (child, path)
    }

    /// A live process other than the test, holding a gate slot.
    fn other_slot(gate: &Gate) -> (Child, PathBuf) {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        fs::create_dir_all(&gate.dir).unwrap();
        let path = slot_path(&gate.dir, child.id());
        fs::write(&path, "0 0\n").unwrap();
        (child, path)
    }

    #[test]
    fn a_gate_slot_is_taken_atomically_and_a_dead_holder_frees_it() {
        let dir = tempfile::tempdir().unwrap();
        let merge = Gate {
            max_parallel: 1,
            ..gate(dir.path())
        };
        let (child, slot) = other_slot(&merge);
        // The count and the take happen under the ledger lock, so at the cap the slot is
        // refused before this process writes anything (issue 268).
        let refused = try_slot(&merge, arrival_now()).unwrap().unwrap_err();
        assert!(refused.contains("gate slot"), "{refused}");
        assert!(!slot_path(&merge.dir, std::process::id()).exists());
        end(child);
        // The dead holder's slot was cleaned, so this gate takes it and keeps it until the
        // reservation drops.
        let reservation = try_slot(&merge, arrival_now()).unwrap().unwrap();
        assert!(!slot.exists());
        assert_eq!(held_gate_slots(&merge), 1);
        assert_eq!(gate_slots(&merge), 1);
        drop(reservation);
        assert_eq!(held_gate_slots(&merge), 0);
    }

    #[test]
    fn a_check_gate_respects_the_same_slot_cap() {
        let dir = tempfile::tempdir().unwrap();
        let check = Gate {
            max_parallel: 1,
            ..roomia_check(dir.path())
        };
        let (child, _slot) = other_slot(&check);
        let refused = try_slot(&check, arrival_now()).unwrap().unwrap_err();
        end(child);
        assert!(refused.contains("gate slot"), "{refused}");
        assert!(try_slot(&check, arrival_now()).unwrap().is_ok());
        // Without a cap a slot is taken even beside other holders.
        let uncapped = roomia_check(dir.path());
        assert!(try_slot(&uncapped, arrival_now()).unwrap().is_ok());
    }

    #[test]
    fn a_check_gate_leaves_the_last_slot_to_a_waiting_merge_gate() {
        let dir = tempfile::tempdir().unwrap();
        let check = Gate {
            max_parallel: 1,
            ..roomia_check(dir.path())
        };
        let (child, _mark) = other_waiter(&check, UNKNOWN_PEAK, 0);
        let refused = try_slot(&check, arrival_now()).unwrap().unwrap_err();
        end(child);
        assert!(refused.contains("merge gate"), "{refused}");
        assert!(try_slot(&check, arrival_now()).unwrap().is_ok());
    }

    #[test]
    fn the_last_slot_goes_to_the_older_check_gate() {
        let dir = tempfile::tempdir().unwrap();
        let check = Gate {
            max_parallel: 1,
            ..roomia_check(dir.path())
        };
        let (child, _mark) = other_queued(&check, UNKNOWN_PEAK, 1);
        let refused = try_slot(&check, 100).unwrap().unwrap_err();
        end(child);
        assert!(refused.contains("its turn"), "{refused}");
        // The older waiter is gone, so the younger one takes the slot.
        assert!(try_slot(&check, 100).unwrap().is_ok());
    }

    #[test]
    fn a_merge_gate_does_not_yield_its_slot_to_waiting_gates() {
        let dir = tempfile::tempdir().unwrap();
        let merge = Gate {
            max_parallel: 1,
            ..gate(dir.path())
        };
        let (other_merge, _wait) = other_waiter(&merge, UNKNOWN_PEAK, 0);
        let (older_check, _queued) = other_queued(&merge, UNKNOWN_PEAK, 1);
        let admitted = try_slot(&merge, 100).unwrap();
        end(other_merge);
        end(older_check);
        assert!(admitted.is_ok());
    }

    #[test]
    fn a_slot_holder_does_not_deadlock_on_a_waiter_without_a_slot() {
        let dir = tempfile::tempdir().unwrap();
        let check = Gate {
            max_parallel: 1,
            ..roomia_check(dir.path())
        };
        let _own_slot = try_slot(&check, 100).unwrap().unwrap();
        // A merge gate waiting for a slot has no `.slot` file yet; yielding here would deadlock
        // because this check holds the only slot.
        let (waiting_merge, _mark) = other_waiter(&check, UNKNOWN_PEAK, 0);
        let admitted = ask(&check, 8192);
        end(waiting_merge);
        assert!(admitted.is_ok());
        drop(admitted);

        // A merge gate that already holds its own slot and waits for memory is still yielded to.
        let (slotted_merge, _mark) = other_waiter(&check, 7400, 0);
        fs::write(slot_path(&check.dir, slotted_merge.id()), "0 0\n").unwrap();
        let refused = ask(&check, 14_567);
        let fits = ask(&check, 14_568);
        end(slotted_merge);
        let reason = refused.unwrap_err();
        assert!(reason.contains("merge gate"), "{reason}");
        assert!(fits.is_ok());
    }

    #[test]
    fn names_the_language_of_a_command() {
        for (command, language) in [
            ("cargo test --workspace", "rust"),
            ("cd web && npm test", "node"),
            ("FOO=1 /usr/bin/node run.js", "node"),
            ("python3 -m pytest", "python"),
            ("go test ./...", "go"),
            ("make test", "other"),
        ] {
            assert_eq!(command_language(command), language, "{command}");
        }
    }

    #[test]
    fn admits_when_free_and_removes_the_entry_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate(dir.path());
        let waits = Mutex::new(Vec::new());
        let admission = acquire(
            &gate,
            &default_cost("rust"),
            arrival_now(),
            roomy,
            |reason| waits.lock().unwrap().push(reason.to_owned()),
            || false,
            FAST,
        );
        let Admission::Admitted(Some(reservation)) = admission else {
            panic!("not admitted");
        };
        let pid = std::process::id();
        let entry = gate.dir.join(pid.to_string());
        let text = fs::read_to_string(&entry).unwrap();
        let mut fields = text.split_whitespace();
        assert_eq!(fields.next(), Some("4096"));
        assert!(fields.next().unwrap().parse::<u64>().is_ok());
        let expected_birth = birth(pid).map_or_else(|| "-".to_owned(), |value| value.to_string());
        assert_eq!(fields.next(), Some(expected_birth.as_str()));
        let expected_boot = current_boot().map(|boot| format!("{BOOT_FIELD}{boot}"));
        assert_eq!(fields.next(), expected_boot.as_deref());
        assert_eq!(fields.next(), None);
        assert!(waits.lock().unwrap().is_empty());
        drop(reservation);
        assert!(!entry.exists());
    }

    #[cfg(unix)]
    fn write_own_entry(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join(std::process::id().to_string());
        fs::write(&path, text).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn keeps_entries_with_matching_births() {
        let dir = tempfile::tempdir().unwrap();
        let entry = write_own_entry(dir.path(), "4096 0 123\n");
        assert_eq!(live_entries(dir.path(), |_| Some(123)).unwrap(), (4096, 1));
        assert!(entry.exists());
    }

    #[cfg(unix)]
    #[test]
    fn removes_entries_with_different_births() {
        let dir = tempfile::tempdir().unwrap();
        let entry = write_own_entry(dir.path(), "4096 0 123\n");
        assert_eq!(live_entries(dir.path(), |_| Some(124)).unwrap(), (0, 0));
        assert!(!entry.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn removes_entries_of_an_earlier_boot_even_with_a_matching_birth() {
        let dir = tempfile::tempdir().unwrap();
        let current = current_boot().unwrap();
        let entry = write_own_entry(dir.path(), &format!("4096 0 123 boot={current}\n"));
        assert_eq!(live_entries(dir.path(), |_| Some(123)).unwrap(), (4096, 1));
        let earlier = current ^ 1;
        fs::write(&entry, format!("4096 0 123 boot={earlier}\n")).unwrap();
        assert_eq!(live_entries(dir.path(), |_| Some(123)).unwrap(), (0, 0));
        assert!(!entry.exists());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_old_format_entries_for_running_pids() {
        let dir = tempfile::tempdir().unwrap();
        let entry = write_own_entry(dir.path(), "4096 0\n");
        assert_eq!(live_entries(dir.path(), birth).unwrap(), (4096, 1));
        assert!(entry.exists());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_entries_when_the_current_birth_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let entry = write_own_entry(dir.path(), "4096 0 123\n");
        assert_eq!(live_entries(dir.path(), |_| None).unwrap(), (4096, 1));
        assert!(entry.exists());
    }

    #[test]
    fn waits_until_a_running_gate_ends() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate(dir.path());
        let (mut child, entry) = other_gate(&gate, 4096);
        let waits = Mutex::new(Vec::new());
        let remover = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            fs::remove_file(entry).unwrap();
        });
        let admission = acquire(
            &gate,
            &default_cost("rust"),
            arrival_now(),
            roomy,
            |reason| waits.lock().unwrap().push(reason.to_owned()),
            || false,
            FAST,
        );
        remover.join().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(admission, Admission::Admitted(Some(_))));
        let waits = waits.lock().unwrap();
        assert!(!waits.is_empty());
        assert_eq!(
            waits[0],
            "waiting for memory: needs 4096 MB; 8192 MB available, 3072 MB kept for the desktop, 4096 MB held by other test runs"
        );
    }

    #[test]
    fn ignores_and_deletes_entries_of_dead_pids() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate(dir.path());
        let (mut child, entry) = other_gate(&gate, 100_000);
        child.kill().unwrap();
        child.wait().unwrap();
        let admission = acquire(
            &gate,
            &default_cost("rust"),
            arrival_now(),
            roomy,
            |_| {},
            || false,
            FAST,
        );
        assert!(matches!(admission, Admission::Admitted(Some(_))));
        assert!(!entry.exists());
    }

    #[test]
    fn a_cancel_ends_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate(dir.path());
        let (mut child, _entry) = other_gate(&gate, 4096);
        let asked = AtomicUsize::new(0);
        let admission = acquire(
            &gate,
            &default_cost("rust"),
            arrival_now(),
            roomy,
            |_| {},
            || asked.fetch_add(1, Ordering::SeqCst) >= 5,
            FAST,
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(admission, Admission::Cancelled));
        assert!(!gate.dir.join(std::process::id().to_string()).exists());
    }

    #[test]
    fn admits_at_once_without_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let gate = gate(dir.path());
        let (mut child, _entry) = other_gate(&gate, 100_000);
        let unreadable = || Err(io::Error::from(io::ErrorKind::NotFound));
        let admission = acquire(
            &gate,
            &default_cost("rust"),
            arrival_now(),
            unreadable,
            |_| {},
            || false,
            FAST,
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(admission, Admission::Admitted(Some(_))));
    }
}
