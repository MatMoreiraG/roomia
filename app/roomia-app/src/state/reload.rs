//! When the periodic room read can be skipped: nothing it takes its state from has changed since
//! the last one. Checking costs one `stat` per path instead of parsing the whole room.

use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};

use super::{room::RoomDetails, settings::RoomRead};

/// A full read at least this often, for what changes without touching a watched path: a process
/// that exits, a quota reset that passes, the ages shown.
const FULL_EVERY: Duration = Duration::from_secs(30);

/// While a job holds a chair its clock and progress move without touching a watched path, so the
/// room is read this often instead, and only then. An unchanged view stays at one `stat` per path.
const LIVE_EVERY: Duration = Duration::from_secs(5);

/// What a room read depends on, as it was when the read started. A change made during the read
/// therefore shows at the next check.
#[derive(Clone, Debug)]
pub struct Signals {
    /// Modification time and size of every watched file and folder, `None` for a missing one.
    stamps: Vec<(PathBuf, Option<(SystemTime, u64)>)>,
    own: Vec<u32>,
    settings: RoomRead,
}

impl Signals {
    pub fn take(paths: Vec<PathBuf>, own: &[u32], settings: RoomRead) -> Self {
        Self {
            stamps: paths
                .into_iter()
                .map(|path| {
                    let now = stamp(&path);
                    (path, now)
                })
                .collect(),
            own: own.to_vec(),
            settings,
        }
    }
}

fn stamp(path: &PathBuf) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The last full read of a room.
#[derive(Clone, Debug)]
pub struct LastRead {
    signals: Signals,
    at: Instant,
    /// A job held a chair or waited in the merge gate.
    live: bool,
}

impl LastRead {
    pub fn new(signals: Signals, details: &RoomDetails, at: Instant) -> Self {
        let live = details.jobs.iter().any(|job| job.holds_chair());
        Self { signals, at, live }
    }

    /// Whether what this read showed still holds at `now`.
    pub fn still_holds(&self, own: &[u32], settings: RoomRead, now: Instant) -> bool {
        let every = if self.live { LIVE_EVERY } else { FULL_EVERY };
        now.saturating_duration_since(self.at) < every
            && self.signals.own == own
            && self.signals.settings == settings
            && self
                .signals
                .stamps
                .iter()
                .all(|(path, seen)| stamp(path) == *seen)
    }
}

/// Atomic replacement of a record changes its parent directory. Keep the
/// pre-read stamps so a write during enumeration triggers another read.
pub struct RegistryRead {
    at: Instant,
    stamps: Vec<(PathBuf, Option<(SystemTime, u64)>)>,
    panes: Vec<PathBuf>,
    temporary: bool,
    hiding: bool,
    live: bool,
}

impl RegistryRead {
    pub fn start(panes: &[PathBuf], temporary: bool, hiding: bool) -> Self {
        let mut read = Self {
            at: Instant::now(),
            stamps: Vec::new(),
            panes: panes.to_vec(),
            temporary,
            hiding,
            live: false,
        };
        if let Ok(dir) = roomia_core::registry::directory() {
            read.watch(dir.join("by-id"));
            read.watch(dir);
        }
        if let Ok(dir) = roomia_core::leaders::directory() {
            read.watch(dir);
        }
        read
    }

    fn watch(&mut self, path: PathBuf) {
        let seen = stamp(&path);
        self.stamps.push((path, seen));
    }

    pub fn finish(&mut self, entries: &[roomia_core::view::RoomEntry]) {
        for entry in entries {
            self.live |= entry.live_jobs > 0 || !entry.leaders.is_empty();
            self.watch(entry.room.join("room.toml"));
            self.watch(entry.room.join(".temporary"));
        }
    }

    pub fn still_holds(
        &self,
        panes: &[PathBuf],
        temporary: bool,
        hiding: bool,
        now: Instant,
    ) -> bool {
        let every = if self.live { LIVE_EVERY } else { FULL_EVERY };
        now.saturating_duration_since(self.at) < every
            && self.temporary == temporary
            && self.hiding == hiding
            && self.panes == panes
            && self.stamps.iter().all(|(path, seen)| stamp(path) == *seen)
    }
}

#[derive(Default)]
pub struct AnswerSweep(std::collections::HashMap<PathBuf, Instant>);

impl AnswerSweep {
    pub fn due(&mut self, room: &std::path::Path, now: Instant) -> bool {
        self.0
            .retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(30));
        if self.0.contains_key(room) {
            return false;
        }
        self.0.insert(room.to_owned(), now);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::state::room::{JobLine, JobState, Leader};

    #[test]
    fn registry_checks_inputs_stamps_and_liveness() {
        let dir = tempfile::tempdir().unwrap();
        let mut read = RegistryRead::start(&[], false, false);
        read.stamps.clear();
        let file = dir.path().join("room.toml");
        read.watch(file.clone());
        let now = read.at;
        assert!(read.still_holds(&[], false, false, now + LIVE_EVERY));
        assert!(!read.still_holds(&[], false, false, now + FULL_EVERY));
        assert!(!read.still_holds(&[], true, false, now));
        assert!(!read.still_holds(&[], false, true, now));
        assert!(!read.still_holds(&["pane".into()], false, false, now));
        read.live = true;
        assert!(!read.still_holds(&[], false, false, now + LIVE_EVERY));
        fs::write(file, "changed").unwrap();
        assert!(!read.still_holds(&[], false, false, now));
    }

    #[test]
    fn sweep_on_selection_then_every_thirty_seconds() {
        let mut sweep = AnswerSweep::default();
        let now = Instant::now();
        assert!(sweep.due(Path::new("a"), now));
        assert!(!sweep.due(Path::new("a"), now + Duration::from_secs(29)));
        assert!(sweep.due(Path::new("a"), now + Duration::from_secs(30)));
        assert!(sweep.due(Path::new("b"), now + Duration::from_secs(31)));
        assert!(!sweep.due(Path::new("a"), now + Duration::from_secs(32)));
    }

    fn details() -> RoomDetails {
        RoomDetails::new(
            "/room".into(),
            "n".into(),
            "/work".into(),
            false,
            None,
            Leader::None,
            2,
            &[],
            &[],
            chrono::Utc::now(),
        )
    }

    fn read_at(dir: &Path, at: Instant) -> LastRead {
        let paths = vec![dir.join("jobs"), dir.join("events.jsonl")];
        let signals = Signals::take(paths, &[7], RoomRead::default());
        LastRead::new(signals, &details(), at)
    }

    fn holds(last: &LastRead, now: Instant) -> bool {
        last.still_holds(&[7], RoomRead::default(), now)
    }

    #[test]
    fn unchanged_signals_skip() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("jobs")).unwrap();
        fs::write(dir.path().join("events.jsonl"), "one\n").unwrap();
        let at = Instant::now();
        let last = read_at(dir.path(), at);
        assert!(holds(&last, at));
        assert!(holds(&last, at + Duration::from_secs(2)));
    }

    #[test]
    fn a_changed_file_or_input_reloads() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("jobs")).unwrap();
        let events = dir.path().join("events.jsonl");
        let at = Instant::now();

        // A file that appears, then grows.
        let last = read_at(dir.path(), at);
        fs::write(&events, "one\n").unwrap();
        assert!(!holds(&last, at));
        let last = read_at(dir.path(), at);
        fs::write(&events, "one\ntwo\n").unwrap();
        assert!(!holds(&last, at));

        let last = read_at(dir.path(), at);
        assert!(!last.still_holds(&[], RoomRead::default(), at));
        let other = RoomRead { progress_bytes: 1 };
        assert!(!last.still_holds(&[7], other, at));

        fs::remove_file(&events).unwrap();
        assert!(!holds(&last, at));
    }

    #[test]
    fn the_safety_net_reloads_after_thirty_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let at = Instant::now();
        let last = read_at(dir.path(), at);
        assert!(holds(&last, at + Duration::from_secs(29)));
        assert!(!holds(&last, at + Duration::from_secs(30)));
    }

    #[test]
    fn a_seated_job_is_read_every_few_seconds_not_every_poll() {
        let mut details = details();
        details.jobs.push(JobLine {
            id: "j1".into(),
            chair: Some(1),
            agent: "codex".into(),
            program: "codex".into(),
            model: None,
            effort: None,
            role: None,
            state: JobState::Working,
            task: "t".into(),
            title: "t".into(),
            folder: "/work".into(),
            elapsed_seconds: 1,
            estimate_minutes: None,
            progress: None,
            finished: None,
            chair_freed: false,
            phase: None,
            conversation: None,
        });
        let at = Instant::now();
        let signals = Signals::take(Vec::new(), &[], RoomRead::default());
        let last = LastRead::new(signals, &details, at);
        let holds = |after| last.still_holds(&[], RoomRead::default(), at + after);
        assert!(holds(Duration::from_millis(1500)));
        assert!(holds(Duration::from_millis(4900)));
        assert!(!holds(Duration::from_secs(5)));
    }
}
