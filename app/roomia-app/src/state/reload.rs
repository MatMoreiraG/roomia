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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::state::room::{JobLine, JobState, Leader};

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
        let other = RoomRead {
            progress_bytes: 1,
            ..RoomRead::default()
        };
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
