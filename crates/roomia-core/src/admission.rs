//! Host resource snapshots and admission decisions for concurrent jobs.
pub(crate) mod ceiling;

use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeMap,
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
            cpu_pressure_avg10: pressure_avg10(cpu).unwrap_or(0.0),
            mem_pressure_avg10: pressure_avg10(mem).unwrap_or(0.0),
        })
    }
}

/// Linux PSI "some" stall percentage over ten seconds, if available.
pub fn pressure_avg10(pressure: &str) -> Option<f64> {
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
        _ => 1536, // Node, agent CLIs and all other languages.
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
    holder: &str,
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
            mb => format!(", {mb} MB held by {holder}"),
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
    /// The copy of a running command's entry in the [`machine_dir`] ledger, for the agent jobs.
    machine: Option<PathBuf>,
}

impl Reservation {
    fn of(path: PathBuf) -> Self {
        Self {
            path,
            machine: None,
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        if let Some(path) = &self.machine {
            let _ = fs::remove_file(path);
        }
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
    record_of(std::process::id(), mb, arrived)
}

/// [`own_record`] for the process `pid`.
fn record_of(pid: u32, mb: u64, arrived: Option<u64>) -> String {
    let process_birth = birth(pid).map_or_else(|| "-".to_owned(), |value| value.to_string());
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
            "waiting for its turn: {} ahead in the admission queue",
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
#[cfg(test)]
fn live_entries(
    dir: &Path,
    process_birth: impl Fn(u32) -> Option<u64>,
) -> io::Result<(u64, usize)> {
    let entries = live_reservations(dir, process_birth)?;
    Ok((entries.iter().map(|held| held.mb).sum(), entries.len()))
}

/// One live ledger entry.
struct Held {
    pid: u32,
    mb: u64,
    /// What a wait reason calls it.
    name: String,
}

/// The field of a gate's entry that says which kind of gate wrote it.
const GATE_FIELD: &str = "gate=";

/// What a wait reason calls the ledger entry in `file`, written by `pid`.
fn holder_name(file: &str, pid: u32, text: &str) -> String {
    if let Some(job) = file.strip_prefix(JOB) {
        // [`job_entry`] puts the digest of the room before the id.
        let id = job
            .split_once('-')
            .filter(|(digest, _)| digest.len() == 16)
            .map_or(job, |(_, id)| id);
        return format!("job {id} (pid {pid})");
    }
    let kind = match text
        .split_whitespace()
        .find_map(|field| field.strip_prefix(GATE_FIELD))
    {
        Some("merge") => "the merge gate",
        Some("check") => "a check run",
        // An entry of an older version.
        _ => "a test run",
    };
    format!("{kind} (pid {pid})")
}

/// The holders a wait reason names: the one that reserved most, and how many more there are.
fn holders(held: &[Held]) -> String {
    let Some(largest) = held.iter().max_by_key(|entry| entry.mb) else {
        return String::new();
    };
    match held.len() - 1 {
        0 => largest.name.clone(),
        more => format!("{} and {more} more", largest.name),
    }
}

fn pid_and_mb(held: &[Held]) -> Vec<(u32, u64)> {
    held.iter().map(|entry| (entry.pid, entry.mb)).collect()
}

/// Each live ledger entry; several can name one pid. Entries for dead or reused pids are deleted.
fn live_reservations(
    dir: &Path,
    process_birth: impl Fn(u32) -> Option<u64>,
) -> io::Result<Vec<Held>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        // Marks and slots are not running commands; `live_marks` and `live_slots` read them.
        if path.extension().is_some_and(|extension| {
            extension == WAITING || extension == QUEUED || extension == SLOT
        }) {
            continue;
        }
        let text = fs::read_to_string(&path).ok();
        let file = path.file_name().and_then(|name| name.to_str());
        let pid = file.and_then(|name| match name.strip_prefix(JOB) {
            Some(_) => text.as_deref().and_then(job_pid),
            None => name.parse::<u32>().ok(),
        });
        let live = pid
            .zip(file)
            .zip(text)
            .and_then(|((pid, file), text)| {
                live_record(pid, &text, &process_birth).map(|mb| Held {
                    pid,
                    mb,
                    name: holder_name(file, pid, &text),
                })
            });
        if let Some(entry) = live {
            entries.push(entry);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(entries)
}

/// The part of the reservations in `entries` that is not in use yet: what is in use is already
/// missing from the available memory. `used` gives the MB each process tree uses now, with no
/// process in two trees. The entries of one pid share its tree, so their sum is reduced once.
/// A pid that `used` does not name counts with all it reserved.
fn unused_mb(entries: &[(u32, u64)], used: impl Fn(&[u32]) -> BTreeMap<u32, u64>) -> u64 {
    if entries.is_empty() {
        return 0;
    }
    let mut reserved = BTreeMap::<u32, u64>::new();
    for &(pid, mb) in entries {
        let sum = reserved.entry(pid).or_default();
        *sum = sum.saturating_add(mb);
    }
    let pids: Vec<u32> = reserved.keys().copied().collect();
    let used = used(&pids);
    reserved
        .iter()
        .map(|(pid, mb)| mb.saturating_sub(used.get(pid).copied().unwrap_or(0)))
        .fold(0, u64::saturating_add)
}

/// [`unused_mb`] for the gates of one room. Every process of the machine's ledger (`others`)
/// keeps its own tree, so what a job that a gate's process started uses is not taken for that
/// gate's. Without that ledger (`None`) all that is reserved counts.
fn unused_by_gates(
    held: &[Held],
    others: Option<Vec<u32>>,
    used: impl Fn(&[u32]) -> BTreeMap<u32, u64>,
) -> u64 {
    let mut entries = pid_and_mb(held);
    let Some(others) = others else {
        return entries.iter().map(|(_, mb)| mb).sum();
    };
    if entries.is_empty() {
        return 0;
    }
    entries.extend(others.into_iter().map(|pid| (pid, 0)));
    unused_mb(&entries, used)
}

/// The live entries of the machine's ledger; `None` when it cannot be used.
fn machine_reservations() -> Option<Vec<Held>> {
    let dir = machine_dir()?;
    let _lock = lock_ledger(&dir).ok()?;
    live_reservations(&dir, birth).ok()
}

/// What a waiting job says holds most of the machine's ledger. It names what was reserved, not
/// what is in use, so it changes only when reservations do.
pub(crate) fn largest_reservation() -> Option<String> {
    let held = machine_reservations()?;
    let largest = held.iter().max_by_key(|entry| entry.mb)?;
    Some(format!(
        "largest reservation {} MB, {}",
        largest.mb, largest.name
    ))
}

/// The MB each process tree of `pids` uses now.
#[cfg(not(test))]
fn trees_in_use(pids: &[u32]) -> BTreeMap<u32, u64> {
    crate::platform::separate_trees_rss_mb(pids)
}

// Unit tests must not depend on what the test processes use; those of the wait inject it.
#[cfg(test)]
fn trees_in_use(_: &[u32]) -> BTreeMap<u32, u64> {
    BTreeMap::new()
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

/// What the phase of a job starts with while it waits for memory.
pub const MEMORY_WAIT: &str = "waiting for memory";

/// The name of an agent job's ledger entry starts with this. Its record also has `pid=PID`: one
/// process can run several jobs, so the pid cannot name the file.
const JOB: &str = "job-";
const PID_FIELD: &str = "pid=";

fn job_pid(text: &str) -> Option<u32> {
    text.split_whitespace()
        .find_map(|field| field.strip_prefix(PID_FIELD))?
        .parse()
        .ok()
}

/// The ledger of the whole machine (of this user): the memory reserved by the agent jobs of
/// every room, and a copy of what each running gate command reserved, so that a job sees both.
/// Gates still decide by the ledger of their own room: a `roomia check` inside a job must not
/// wait for the memory of that same job. The leader is no job, so it is never held here.
pub(crate) fn machine_dir() -> Option<PathBuf> {
    Some(crate::state::base_path().ok()?.join("admission"))
}

/// Opens (creating it if needed) and locks the ledger `dir`.
fn lock_ledger(dir: &Path) -> io::Result<UnlockOnDrop> {
    fs::create_dir_all(dir)?;
    let lock = roomia_platform::fs::open_dir_lock(dir)?;
    lock.lock_file()?;
    Ok(UnlockOnDrop(lock))
}

/// The ledger entry of this process's gate: [`own_record`] and which kind of gate it is.
fn gate_record(mb: u64, yields: bool) -> String {
    let kind = if yields { "check" } else { "merge" };
    format!("{} {GATE_FIELD}{kind}\n", own_record(mb, None).trim_end())
}

/// Copies this process's gate entry to the machine's ledger. Best effort: the gate has already
/// been admitted.
fn publish_gate(record: &str) -> Option<PathBuf> {
    let dir = machine_dir()?;
    let _lock = lock_ledger(&dir).ok()?;
    let path = dir.join(std::process::id().to_string());
    fs::write(&path, record).ok()?;
    Some(path)
}

/// The name of the ledger entry of job `id` of `room`.
pub(crate) fn job_entry(room: &Path, id: &str) -> String {
    format!("{JOB}{}-{id}", &crate::state::path_digest(room)[..16])
}

fn write_job(dir: &Path, entry: &str, pid: u32, cost: &Cost) -> io::Result<()> {
    let record = record_of(pid, cost.peak_mb, None);
    fs::write(
        dir.join(entry),
        format!("{} {PID_FIELD}{pid}\n", record.trim_end()),
    )
}

/// Decides whether an agent job may start and reserves its memory in the name of process `pid`,
/// under the ledger lock, so two rooms cannot both take the last memory. With nothing of roomia
/// running it always may. Memory that cannot be read is a doubt, so the job waits for the
/// running ones. Of the running ones only what they reserved and do not use yet counts; `used`
/// reads what they use ([`unused_mb`]). An error means the ledger could not be used; the caller
/// decides.
pub(crate) fn admit_job(
    gate: &Gate,
    snapshot: &io::Result<Snapshot>,
    used: impl Fn(&[u32]) -> BTreeMap<u32, u64>,
    entry: &str,
    pid: u32,
    cost: &Cost,
) -> io::Result<Decision> {
    let _lock = lock_ledger(&gate.dir)?;
    // What the job itself still had there does not count against it.
    let _ = fs::remove_file(gate.dir.join(entry));
    let entries = live_reservations(&gate.dir, birth)?;
    let running = entries.len();
    let decision = match snapshot {
        Ok(snapshot) => {
            let held_mb = unused_mb(&pid_and_mb(&entries), used);
            let holder = holders(&entries);
            admit(snapshot, held_mb, &holder, cost, &gate.policy, running)
        }
        Err(_) if running == 0 => Decision::Admit,
        Err(error) => Decision::Wait {
            reason: format!("{MEMORY_WAIT}: it cannot be read: {error}"),
        },
    };
    if decision == Decision::Admit {
        write_job(&gate.dir, entry, pid, cost)?;
    }
    Ok(decision)
}

/// Reserves the memory of a job that already runs, without asking.
pub(crate) fn reserve_job(gate: &Gate, entry: &str, pid: u32, cost: &Cost) -> io::Result<()> {
    let _lock = lock_ledger(&gate.dir)?;
    write_job(&gate.dir, entry, pid, cost)
}

/// Whether the machine's ledger holds `entry` in the name of process `pid`.
pub(crate) fn holds_job(entry: &str, pid: u32) -> bool {
    machine_dir()
        .and_then(|dir| fs::read_to_string(dir.join(entry)).ok())
        .is_some_and(|text| job_pid(&text) == Some(pid))
}

/// Gives back what `entry` reserved, if anything.
pub(crate) fn release_job(entry: &str) {
    if let Some(dir) = machine_dir() {
        let _ = fs::remove_file(dir.join(entry));
    }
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
    (!gate.yields).then(|| Reservation::of(mark_path(&gate.dir, std::process::id())))
}

/// Removes this process's queue mark when dropped, for a gate that yields.
pub(crate) fn queued_guard(gate: &Gate) -> Option<Reservation> {
    gate.yields
        .then(|| Reservation::of(queued_path(&gate.dir, std::process::id())))
}

/// Reads the ledger, decides and writes this process's entry while holding the ledger lock, so
/// two gates cannot both pass the check. The parallel cap is enforced even without a snapshot;
/// with no snapshot, memory and pressure checks are skipped.
///
/// A gate that yields is also refused when it would delay a waiting one that does not, or one
/// that yields and arrived before `arrived`. Each leaves its mark here when refused.
///
/// Of the running gates only what they reserved and do not use yet counts, since what they use
/// is already missing from the available memory; `used` reads it ([`unused_by_gates`]).
fn try_admit(
    gate: &Gate,
    snapshot: Option<&Snapshot>,
    cost: &Cost,
    arrived: u64,
    used: impl Fn(&[u32]) -> BTreeMap<u32, u64>,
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
    let entries = live_reservations(dir, birth)?;
    let running = entries.len();
    let others = machine_reservations()
        .map(|held| held.iter().map(|entry| entry.pid).collect::<Vec<_>>());
    let reserved_mb = unused_by_gates(&entries, others, used);
    let holder = holders(&entries);
    let refusal = if max_parallel > 0 && running > 0 && running >= max_parallel {
        Some(format!(
            "waiting for a gate slot, {running} running, limit {max_parallel}"
        ))
    } else if let Some(snapshot) = snapshot
        && let Decision::Wait { reason } =
            admit(snapshot, reserved_mb, &holder, cost, policy, running)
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
    let record = gate_record(cost.peak_mb, *yields);
    fs::write(&path, &record)?;
    let _ = fs::remove_file(if *yields {
        queued_path(dir, pid)
    } else {
        mark_path(dir, pid)
    });
    Ok(Ok(Reservation {
        path,
        machine: publish_gate(&record),
    }))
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
        .then(|| format!("waiting for its turn: {older} ahead in the admission queue"))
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
    Ok(Ok(Reservation::of(path)))
}

/// Waits until a command that costs `cost` may start under the room's ledger, and reserves its memory. The caller
/// picks the cost: [`default_cost`] of [`command_language`], or what the room learned (`admission_costs::cost_for`).
///
/// Gates that yield are admitted in the order of `arrived` ([`arrival_now`], taken once per run so its later
/// commands keep the run's place): a younger one starts first only when it and every older waiter fit together.
/// Each refusal is passed to `waiting` (the job phase); the wait between asks doubles from `backoff.0` up to
/// `backoff.1`. `cancelled` is checked while waiting. A host without a snapshot, or a ledger that cannot be used,
/// admits at once.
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
    let _place = queued_guard(gate);
    let mut delay = backoff.0;
    loop {
        if cancelled() {
            return Admission::Cancelled;
        }
        let snapshot = snapshot().ok();
        match try_admit(gate, snapshot.as_ref(), cost, arrived, trees_in_use) {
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
                "other test runs",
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
        let refused = try_admit(&capped, Some(&snapshot), &cost, 0, trees_in_use).unwrap();
        let uncapped = try_admit(&gate, Some(&snapshot), &cost, 0, trees_in_use).unwrap();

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
        let cost = default_cost("rust");
        let admitted = try_admit(&capped, Some(&tight), &cost, 0, trees_in_use).unwrap();
        assert!(admitted.is_ok());
    }

    #[test]
    fn waits_for_memory_or_pressure() {
        let cost = |peak_mb, learned_runs| Cost {
            peak_mb,
            learned_runs,
        };
        let rust = || default_cost("rust");
        // (available MB, CPU and memory pressure, held MB, cost, wait reason or `None` to admit)
        for (mem_available_mb, cpu_pressure_avg10, mem_pressure_avg10, held, cost, reason) in [
            (
                6172,
                0.0,
                0.0,
                0,
                cost(4500, 0),
                Some(
                    "waiting for memory: needs 4500 MB; 6172 MB available, 3072 MB kept for the desktop",
                ),
            ),
            (
                6172,
                0.0,
                0.0,
                0,
                cost(4500, 7),
                Some(
                    "waiting for memory: needs 4500 MB; 6172 MB available, 3072 MB kept for the desktop, learned from 7 runs",
                ),
            ),
            // Free memory clamps to zero.
            (
                1000,
                0.0,
                0.0,
                4096,
                cost(4096, 0),
                Some(
                    "waiting for memory: needs 4096 MB; 1000 MB available, 3072 MB kept for the desktop, 4096 MB held by other test runs",
                ),
            ),
            (
                8192,
                40.0,
                0.0,
                0,
                rust(),
                Some("waiting for CPU pressure, 40% avg10, limit 40%"),
            ),
            (
                8192,
                39.9,
                10.0,
                0,
                rust(),
                Some("waiting for memory pressure, 10% avg10, limit 10%"),
            ),
            // Reserved memory counts, up to the last megabyte.
            (8192, 0.0, 0.0, 1024, rust(), None),
            (
                8192,
                0.0,
                0.0,
                1025,
                rust(),
                Some(
                    "waiting for memory: needs 4096 MB; 8192 MB available, 3072 MB kept for the desktop, 1025 MB held by other test runs",
                ),
            ),
        ] {
            let snapshot = Snapshot {
                mem_available_mb,
                cpu_pressure_avg10,
                mem_pressure_avg10,
            };
            let expected = reason.map_or(Decision::Admit, |reason: &str| Decision::Wait {
                reason: reason.to_owned(),
            });
            let policy = Policy::default();
            assert_eq!(
                admit(&snapshot, held, "other test runs", &cost, &policy, 1),
                expected
            );
        }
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
        let cost = default_cost("rust");
        try_admit(gate, Some(&snapshot), &cost, 100, trees_in_use).unwrap()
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
        assert!(
            reason.contains("1 ahead in the admission queue"),
            "{reason}"
        );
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

        let try_merge = || {
            let (snapshot, cost) = (roomy().unwrap(), default_cost("rust"));
            try_admit(&merge, Some(&snapshot), &cost, 0, trees_in_use).unwrap()
        };
        let reservation = try_merge().unwrap();
        assert!(!mark.exists());
        assert!(merge.dir.join(std::process::id().to_string()).exists());
        drop(reservation);

        // Also check when `try_admit` itself wrote the mark on an earlier refusal.
        let (child, entry) = other_gate(&merge, 4096);
        assert!(try_merge().is_err());
        assert!(mark.exists());
        fs::remove_file(&entry).unwrap();
        let reservation = try_merge().unwrap();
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
            let (snapshot, cost) = (roomy().unwrap(), default_cost("rust"));
            let asked = try_admit(&gate, Some(&snapshot), &cost, 100, trees_in_use);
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
        if let Some(boot) = current_boot() {
            assert_eq!(fields.next(), Some(format!("{BOOT_FIELD}{boot}").as_str()));
        }
        assert_eq!(fields.next(), Some("gate=merge"));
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
    fn keeps_only_entries_with_matching_births() {
        for (birth, live, kept) in [(123, (4096, 1), true), (124, (0, 0), false)] {
            let dir = tempfile::tempdir().unwrap();
            let entry = write_own_entry(dir.path(), "4096 0 123\n");
            assert_eq!(live_entries(dir.path(), |_| Some(birth)).unwrap(), live);
            assert_eq!(entry.exists(), kept);
        }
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
        let holder = child.id();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(admission, Admission::Admitted(Some(_))));
        let waits = waits.lock().unwrap();
        assert!(!waits.is_empty());
        assert_eq!(
            waits[0],
            format!(
                "waiting for memory: needs 4096 MB; 8192 MB available, 3072 MB kept for the desktop, 4096 MB held by a test run (pid {holder})"
            )
        );
    }

    /// Issue 441: what a running gate uses is already missing from the available memory.
    #[test]
    fn a_gate_counts_only_what_the_running_one_does_not_use_yet() {
        let dir = tempfile::tempdir().unwrap();
        let merge = gate(dir.path());
        let (child, _entry) = other_gate(&merge, 4096);
        let pid = child.id();
        let ask = |used_mb: u64| {
            let (snapshot, cost) = (roomy().unwrap(), default_cost("rust"));
            let used = |_: &[u32]| BTreeMap::from([(pid, used_mb)]);
            try_admit(&merge, Some(&snapshot), &cost, 100, used)
                .unwrap()
                .map(drop)
        };
        // 8192 less 3072 for the desktop and 4096 to run leaves 1024 for the rest of the peak.
        let refused = ask(3071);
        let admitted = ask(3072);
        end(child);
        let reason = refused.unwrap_err();
        let held = format!("1025 MB held by a test run (pid {pid})");
        assert!(reason.contains(&held), "{reason}");
        assert_eq!(admitted, Ok(()));
    }

    #[test]
    fn what_a_job_started_by_a_gate_uses_is_not_the_gates() {
        let held = [Held {
            pid: 1,
            mb: 4096,
            name: String::new(),
        }];
        // Process 2, a child of the gate's, holds its own entry in the machine's ledger.
        let used = |pids: &[u32]| {
            if pids.contains(&2) {
                BTreeMap::from([(1, 1000), (2, 3000)])
            } else {
                BTreeMap::from([(1, 4000)])
            }
        };
        assert_eq!(unused_by_gates(&held, Some(vec![2]), used), 3096);
        // Without the machine's ledger nothing is taken off.
        assert_eq!(unused_by_gates(&held, None, used), 4096);
    }

    #[test]
    fn names_the_holder_of_a_reservation() {
        let job = job_entry(Path::new("/one"), "ab-1");
        for (file, text, name) in [
            (job.as_str(), "2048 0 - pid=7", "job ab-1 (pid 7)"),
            ("7", "2048 0 - gate=merge", "the merge gate (pid 7)"),
            ("7", "2048 0 - gate=check", "a check run (pid 7)"),
            ("7", "2048 0 -", "a test run (pid 7)"),
        ] {
            assert_eq!(holder_name(file, 7, text), name);
        }
    }

    #[test]
    fn a_waiting_job_is_told_of_the_merge_gate_that_holds_most() {
        let dir = tempfile::tempdir().unwrap();
        let reservation = ask(&gate(dir.path()), 8192).unwrap();
        let named = largest_reservation();
        drop(reservation);
        let pid = std::process::id();
        assert_eq!(
            named,
            Some(format!(
                "largest reservation 4096 MB, the merge gate (pid {pid})"
            ))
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

    fn machine_gate() -> Gate {
        Gate {
            dir: machine_dir().unwrap(),
            policy: Policy::default(),
            max_parallel: 0,
            yields: false,
        }
    }

    fn agent_cost() -> Cost {
        Cost {
            peak_mb: 2048,
            learned_runs: 0,
        }
    }

    /// No process tree can be read.
    fn unread(_: &[u32]) -> BTreeMap<u32, u64> {
        BTreeMap::new()
    }

    #[test]
    fn only_the_unused_part_of_a_reservation_counts() {
        type Mb = &'static [(u32, u64)];
        // (entries, MB used by each pid, MB still held)
        let cases: [(Mb, Mb, u64); 8] = [
            (&[], &[], 0),
            // Just started, half way, over its reservation, unreadable.
            (&[(1, 2048)], &[(1, 10)], 2038),
            (&[(1, 2048)], &[(1, 1024)], 1024),
            (&[(1, 2048)], &[(1, 5000)], 0),
            (&[(1, 2048)], &[], 2048),
            // What one job uses over its reservation takes nothing off another one.
            (&[(1, 2048), (2, 1000)], &[(1, 5000), (2, 100)], 900),
            (&[(1, 2048), (2, 1000)], &[(1, 2000)], 1048),
            // Two jobs of one process: its tree counts once.
            (&[(1, 2048), (1, 2048)], &[(1, 1500)], 2596),
        ];
        for (entries, used, held) in cases {
            let read = |pids: &[u32]| {
                assert!(pids.is_sorted_by(|a, b| a < b), "a pid twice: {pids:?}");
                used.iter().copied().collect::<BTreeMap<u32, u64>>()
            };
            assert_eq!(unused_mb(entries, read), held, "{entries:?} {used:?}");
        }
    }

    #[test]
    fn a_job_is_admitted_beside_a_job_and_a_gate_that_already_use_their_memory() {
        let gate = machine_gate();
        fs::create_dir_all(&gate.dir).unwrap();
        let mut job = Command::new("sleep").arg("30").spawn().unwrap();
        let (mut check, _entry) = other_gate(&gate, 2048);
        reserve_job(&gate, "job-a", job.id(), &agent_cost()).unwrap();
        let (job_pid, check_pid) = (job.id(), check.id());
        // 8192 less 3072 for the desktop leaves 5120, and 4096 is reserved.
        let ask = |used: &[(u32, u64)]| {
            let read = |_: &[u32]| used.iter().copied().collect::<BTreeMap<u32, u64>>();
            let own = std::process::id();
            let decision = admit_job(&gate, &roomy(), read, "job-b", own, &agent_cost()).unwrap();
            release_job("job-b");
            decision == Decision::Admit
        };
        let admitted = [
            ask(&[]),
            ask(&[(job_pid, 1023)]),
            ask(&[(job_pid, 1024)]),
            ask(&[(check_pid, 1024)]),
            ask(&[(job_pid, 512), (check_pid, 512)]),
        ];
        for child in [&mut job, &mut check] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(admitted, [false, false, true, true, true]);
    }

    #[test]
    fn jobs_of_two_rooms_share_one_ledger_and_dead_ones_are_dropped() {
        let gate = machine_gate();
        let (one, two) = (
            job_entry(Path::new("/one"), "a"),
            job_entry(Path::new("/two"), "a"),
        );
        assert_ne!(one, two);
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        let none = Ok(Snapshot {
            mem_available_mb: 0,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        });
        let own = std::process::id();
        // Nothing runs, so the first job starts whatever the memory.
        let first = admit_job(&gate, &none, unread, &one, other.id(), &agent_cost()).unwrap();
        assert!(holds_job(&one, other.id()));
        // 8192 less 3072 for the desktop and 2048 of the other room leaves 3072.
        let fits = admit_job(&gate, &roomy(), unread, &two, own, &agent_cost()).unwrap();
        release_job(&two);
        let big = Cost {
            peak_mb: 3073,
            learned_runs: 0,
        };
        let refused = admit_job(&gate, &roomy(), unread, &two, own, &big).unwrap();
        other.kill().unwrap();
        other.wait().unwrap();
        assert_eq!(first, Decision::Admit);
        assert_eq!(fits, Decision::Admit);
        assert!(matches!(refused, Decision::Wait { .. }), "{refused:?}");
        assert!(!holds_job(&two, own));

        // The process of the first job is dead: its memory no longer counts.
        let after = admit_job(&gate, &none, unread, &two, own, &big).unwrap();
        assert_eq!(after, Decision::Admit);
        assert!(!gate.dir.join(&one).exists());
    }

    #[test]
    fn a_job_waits_for_running_ones_when_memory_cannot_be_read() {
        let gate = machine_gate();
        let unreadable = Err(io::Error::from(io::ErrorKind::PermissionDenied));
        let pid = std::process::id();
        let ask =
            |entry: &str| admit_job(&gate, &unreadable, unread, entry, pid, &agent_cost()).unwrap();
        assert_eq!(ask("job-a"), Decision::Admit);
        assert!(matches!(ask("job-b"), Decision::Wait { .. }));
        release_job("job-a");
        assert_eq!(ask("job-b"), Decision::Admit);
    }

    #[test]
    fn a_running_gate_counts_for_jobs_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let reservation = ask(&gate(dir.path()), 8192).unwrap();
        let machine = machine_dir().unwrap();
        assert_eq!(live_entries(&machine, birth).unwrap(), (4096, 1));
        drop(reservation);
        assert_eq!(live_entries(&machine, birth).unwrap(), (0, 0));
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
