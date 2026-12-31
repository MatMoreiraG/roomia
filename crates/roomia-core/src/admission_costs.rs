//! Learns what the test commands of a room cost in memory, for the admission check.
//! `admission-costs.toml` in the room state folder (outside git, personal) keeps, per `<folder>|<command>|cold` or
//! `|warm` key, measurement count, the last [`KEEP`] resident memory peaks in MB and their 90th percentile. Cold means
//! the build folder (cargo's `target`, node's `node_modules`) was absent at start: a first build needs far more than a
//! rebuild.
//! While a gate command runs, a [`Sampler`] reads the resident memory of its process tree, keeping the maximum;
//! [`record`] stores it at command end. [`cost_for`] turns history into the [`Cost`] `admission::acquire` reserves.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::Path,
    sync::mpsc::{self, RecvTimeoutError},
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    admission::{Cost, command_language, default_cost},
    room::atomic_write,
    state::UnlockOnDrop,
};

const FILE: &str = "admission-costs.toml";
const LOCK: &str = "admission-costs.lock";
/// Where an unreadable file goes before a new one is written, so a hand edit is not lost.
const CORRUPT: &str = "admission-costs.toml.bad";

/// How many recent peaks each key keeps.
pub const KEEP: usize = 20;
/// A key with fewer peaks than this still uses the language default.
pub const MIN_SAMPLES: usize = 3;
/// A learned cost is never below this, so one tiny measurement cannot admit everything.
pub const FLOOR_MB: u64 = 256;
/// A learned cost is never above this many times the language default, so one huge measurement
/// cannot make the gate refuse everything.
pub const CEILING_FACTOR: u64 = 3;
/// How often the sampler reads the process tree.
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// What one key learned.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// How many peaks were recorded in all, also those already dropped from `peaks`.
    pub samples: u64,
    /// The 90th percentile of `peaks`, in MB.
    pub peak_mb_p90: u64,
    /// The last [`KEEP`] peaks in MB, newest last.
    pub peaks: Vec<u64>,
}

impl Entry {
    fn add(&mut self, peak_mb: u64) {
        self.samples = self.samples.saturating_add(1);
        self.peaks.push(peak_mb);
        let extra = self.peaks.len().saturating_sub(KEEP);
        self.peaks.drain(..extra);
        self.peak_mb_p90 = percentile_90(&self.peaks);
    }
}

/// The nearest-rank 90th percentile; 0 for no peaks.
fn percentile_90(peaks: &[u64]) -> u64 {
    let mut sorted = peaks.to_vec();
    sorted.sort_unstable();
    let rank = (sorted.len() * 9).div_ceil(10);
    rank.checked_sub(1).map_or(0, |index| sorted[index])
}

/// The learned file: one [`Entry`] per key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Costs {
    entries: BTreeMap<String, Entry>,
}

impl Costs {
    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.get(key)
    }
}

/// The key of a command: `<folder>|<command>|cold` or `|warm`.
pub fn key(folder: &Path, command: &str, cold: bool) -> String {
    format!(
        "{}|{command}|{}",
        folder.display(),
        if cold { "cold" } else { "warm" }
    )
}

/// Whether the build folder of `language` is missing in `dir`: cargo's target folder
/// (`CARGO_TARGET_DIR` from `env` or the process when set) or `node_modules`. Other languages
/// have no build folder and are never cold.
pub fn is_cold(language: &str, dir: &Path, env: &BTreeMap<String, String>) -> bool {
    match language {
        "rust" => {
            let target = env
                .get("CARGO_TARGET_DIR")
                .cloned()
                .or_else(|| std::env::var("CARGO_TARGET_DIR").ok())
                .filter(|target| !target.is_empty());
            // A relative target folder is relative to the command's folder.
            let target = target.map_or_else(|| dir.join("target"), |target| dir.join(target));
            !target.exists()
        }
        "node" => !dir.join("node_modules").exists(),
        _ => false,
    }
}

/// The key of `command` about to run in `dir`, which the room lists as `folder`.
pub fn key_for(folder: &Path, dir: &Path, command: &str, env: &BTreeMap<String, String>) -> String {
    key(
        folder,
        command,
        is_cold(command_language(command), dir, env),
    )
}

/// Reads the learned file of a room. A missing or unreadable file gives no history: callers
/// then use the language defaults.
pub fn load(room_state: &Path) -> Costs {
    fs::read_to_string(room_state.join(FILE))
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

/// Adds one measured peak to `key`: atomic (temp file, then rename) and under a file lock, so
/// gates in separate processes do not lose each other's peaks. A file that does not parse is
/// moved to `admission-costs.toml.bad` and a new one is started.
pub fn record(room_state: &Path, key: &str, peak_mb: u64) -> Result<()> {
    fs::create_dir_all(room_state)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(room_state.join(LOCK))
        .context("could not open the admission costs lock")?;
    lock.lock_file()?;
    let _lock = UnlockOnDrop(lock);

    let path = room_state.join(FILE);
    let mut costs = match fs::read_to_string(&path) {
        Ok(text) => match toml::from_str(&text) {
            Ok(costs) => costs,
            Err(_) => {
                fs::rename(&path, room_state.join(CORRUPT))
                    .context("could not set the unreadable admission costs aside")?;
                Costs::default()
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Costs::default(),
        Err(error) => return Err(error).context("could not read the admission costs"),
    };
    costs
        .entries
        .entry(key.to_owned())
        .or_default()
        .add(peak_mb);
    atomic_write(&path, toml::to_string(&costs)?.as_bytes())
}

/// What to reserve for `key`. With fewer than [`MIN_SAMPLES`] peaks it is the language default.
/// Otherwise the 90th percentile of the last peaks plus 10 percent, not below [`FLOOR_MB`] and
/// not above [`CEILING_FACTOR`] times the default.
pub fn cost_for(costs: &Costs, key: &str, language: &str) -> Cost {
    let default = default_cost(language);
    let Some(entry) = costs
        .get(key)
        .filter(|entry| entry.peaks.len() >= MIN_SAMPLES)
    else {
        return default;
    };
    let p90 = percentile_90(&entry.peaks);
    let ceiling = default.peak_mb.saturating_mul(CEILING_FACTOR);
    Cost {
        peak_mb: p90
            .saturating_add(p90.div_ceil(10))
            .max(FLOOR_MB)
            .min(ceiling),
        learned_runs: entry.peaks.len(),
    }
}

/// The room's learned cost of `command` in `folder` (`dir` is where it runs).
pub fn learned_cost(
    room_state: &Path,
    folder: &Path,
    dir: &Path,
    command: &str,
    env: &BTreeMap<String, String>,
) -> Cost {
    cost_for(
        &load(room_state),
        &key_for(folder, dir, command, env),
        command_language(command),
    )
}

fn agent_key(agent: &str) -> String {
    format!("job|{agent}")
}

/// What a job of `agent` reserves: the peak its CLI and everything it started reached in this
/// room, else the default.
pub(crate) fn agent_cost(room_state: &Path, agent: &str) -> Cost {
    cost_for(&load(room_state), &agent_key(agent), "agent")
}

/// Stores the peak one finished run of `agent` reached.
pub(crate) fn record_agent(room_state: &Path, agent: &str, peak_mb: u64) -> Result<()> {
    record(room_state, &agent_key(agent), peak_mb)
}

/// Where a running command writes what it learns: the room state folder and the command's
/// folder as the room lists it.
#[derive(Clone, Copy, Debug)]
pub struct Learn<'a> {
    pub room_state: &'a Path,
    pub folder: &'a Path,
}

/// Reads the resident memory of a process tree on a thread and keeps the highest value.
pub struct Sampler {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<Option<u64>>>,
}

impl Sampler {
    /// Watches the tree of `pid` every [`SAMPLE_INTERVAL`].
    pub fn start(pid: u32) -> Self {
        Self::start_with(SAMPLE_INTERVAL, move || {
            crate::platform::process_tree_rss_mb(pid)
        })
    }

    /// Calls `read` at once and then every `interval` until [`Sampler::finish`].
    pub fn start_with(
        interval: Duration,
        mut read: impl FnMut() -> Option<u64> + Send + 'static,
    ) -> Self {
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("admission-sampler".to_owned())
            .spawn(move || {
                let mut peak = None;
                loop {
                    peak = peak.max(read());
                    if !matches!(
                        stopped.recv_timeout(interval),
                        Err(RecvTimeoutError::Timeout)
                    ) {
                        return peak;
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }

    /// Stops the thread and returns the highest reading in MB, or `None` without any reading.
    pub fn finish(self) -> Option<u64> {
        let _ = self.stop.send(());
        self.thread?.join().ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn peaks(costs: &Costs, key: &str) -> Vec<u64> {
        costs.get(key).unwrap().peaks.clone()
    }

    #[test]
    fn the_percentile_is_the_nearest_rank() {
        assert_eq!(percentile_90(&[]), 0);
        assert_eq!(percentile_90(&[7]), 7);
        assert_eq!(percentile_90(&[10, 30, 20]), 30);
        let ten: Vec<u64> = (1..=10).map(|n| n * 100).rev().collect();
        assert_eq!(percentile_90(&ten), 900);
        let twenty: Vec<u64> = (1..=20).collect();
        assert_eq!(percentile_90(&twenty), 18);
    }

    #[test]
    fn learned_cost_is_the_p90_plus_ten_percent() {
        let dir = tempfile::tempdir().unwrap();
        for peak in (1..=10).map(|n| n * 100) {
            record(dir.path(), "k", peak).unwrap();
        }
        let cost = cost_for(&load(dir.path()), "k", "rust");
        assert_eq!(
            cost,
            Cost {
                peak_mb: 990,
                learned_runs: 10
            }
        );
    }

    #[test]
    fn a_learned_cost_stays_between_the_floor_and_three_defaults() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..3 {
            record(dir.path(), "tiny", 10).unwrap();
            record(dir.path(), "huge", 100_000).unwrap();
        }
        let costs = load(dir.path());
        assert_eq!(cost_for(&costs, "tiny", "rust").peak_mb, FLOOR_MB);
        assert_eq!(cost_for(&costs, "huge", "python").peak_mb, 3 * 1024);
        assert_eq!(cost_for(&costs, "huge", "rust").peak_mb, 3 * 4096);
    }

    #[test]
    fn fewer_than_three_samples_use_the_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            cost_for(&load(dir.path()), "k", "rust"),
            default_cost("rust")
        );
        record(dir.path(), "k", 100).unwrap();
        record(dir.path(), "k", 100).unwrap();
        let cost = cost_for(&load(dir.path()), "k", "go");
        assert_eq!(cost, default_cost("go"));
        assert_eq!(cost.learned_runs, 0);
        record(dir.path(), "k", 100).unwrap();
        assert_eq!(cost_for(&load(dir.path()), "k", "go").learned_runs, 3);
    }

    #[test]
    fn an_agent_job_uses_its_learned_peak_or_the_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(agent_cost(dir.path(), "codex"), default_cost("agent"));
        for _ in 0..3 {
            record_agent(dir.path(), "codex", 1000).unwrap();
        }
        let cost = agent_cost(dir.path(), "codex");
        assert_eq!((cost.peak_mb, cost.learned_runs), (1100, 3));
        assert_eq!(agent_cost(dir.path(), "claude"), default_cost("agent"));
    }

    #[test]
    fn record_keeps_the_last_twenty_and_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        for peak in 1..=25 {
            record(dir.path(), "k", peak).unwrap();
        }
        let costs = load(dir.path());
        assert_eq!(peaks(&costs, "k"), (6..=25).collect::<Vec<u64>>());
        let entry = costs.get("k").unwrap();
        assert_eq!(entry.samples, 25);
        assert_eq!(entry.peak_mb_p90, 23);
        // The file is plain TOML, readable by hand.
        let text = fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(text.contains("samples = 25"), "{text}");
        assert!(text.contains("peak_mb_p90 = 23"), "{text}");
    }

    #[test]
    fn cold_and_warm_are_separate_keys() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Path::new("web");
        let (cold, warm) = (
            key(folder, "cargo test", true),
            key(folder, "cargo test", false),
        );
        assert_eq!(cold, "web|cargo test|cold");
        assert_eq!(warm, "web|cargo test|warm");
        for _ in 0..3 {
            record(dir.path(), &cold, 6000).unwrap();
        }
        record(dir.path(), &warm, 900).unwrap();
        let costs = load(dir.path());
        assert_eq!(peaks(&costs, &cold), vec![6000; 3]);
        assert_eq!(peaks(&costs, &warm), vec![900]);
        assert_eq!(cost_for(&costs, &cold, "rust").peak_mb, 6600);
        assert_eq!(cost_for(&costs, &warm, "rust"), default_cost("rust"));
    }

    #[test]
    fn a_corrupt_file_gives_defaults_and_is_set_aside_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        // A wrong shape counts as corrupt too.
        fs::write(&path, "[\"k\"]\nsamples = \"many\"\n").unwrap();
        assert_eq!(load(dir.path()), Costs::default());
        fs::write(&path, "this is [not toml").unwrap();
        assert_eq!(load(dir.path()), Costs::default());
        assert_eq!(
            cost_for(&load(dir.path()), "k", "rust"),
            default_cost("rust")
        );
        // Loading leaves it alone.
        assert_eq!(fs::read_to_string(&path).unwrap(), "this is [not toml");
        record(dir.path(), "k", 500).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(CORRUPT)).unwrap(),
            "this is [not toml"
        );
        assert_eq!(peaks(&load(dir.path()), "k"), vec![500]);
    }

    #[test]
    fn cold_means_the_build_folder_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let env = BTreeMap::new();
        assert!(is_cold("rust", dir.path(), &env));
        assert!(is_cold("node", dir.path(), &env));
        assert!(!is_cold("python", dir.path(), &env));
        assert!(!is_cold("other", dir.path(), &env));
        fs::create_dir(dir.path().join("target")).unwrap();
        fs::create_dir(dir.path().join("node_modules")).unwrap();
        assert!(!is_cold("rust", dir.path(), &env));
        assert!(!is_cold("node", dir.path(), &env));
        let moved = BTreeMap::from([("CARGO_TARGET_DIR".to_owned(), "elsewhere".to_owned())]);
        assert!(is_cold("rust", dir.path(), &moved));
        fs::create_dir(dir.path().join("elsewhere")).unwrap();
        assert!(!is_cold("rust", dir.path(), &moved));
    }

    #[test]
    fn the_sampler_keeps_the_highest_reading() {
        let readings = [Some(100), None, Some(300), Some(200)];
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let sampler = Sampler::start_with(Duration::from_millis(1), move || {
            let call = seen.fetch_add(1, Ordering::SeqCst);
            readings.get(call).copied().flatten()
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while calls.load(Ordering::SeqCst) < readings.len() {
            assert!(std::time::Instant::now() < deadline, "sampler never ran");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(sampler.finish(), Some(300));

        // Without a reading there is no peak.
        let sampler = Sampler::start_with(Duration::from_millis(1), || None);
        thread::sleep(Duration::from_millis(10));
        assert_eq!(sampler.finish(), None);
    }

    #[test]
    fn the_sampler_reads_a_real_process_tree() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let sampler = Sampler::start(child.id());
        thread::sleep(Duration::from_millis(50));
        let peak = sampler.finish();
        child.kill().unwrap();
        child.wait().unwrap();
        #[cfg(target_os = "linux")]
        assert!(peak.is_some_and(|mb| mb <= 64), "{peak:?}");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(peak, None);
    }
}
