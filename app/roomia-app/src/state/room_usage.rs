//! Per-room token use over all agents, so the sidebar can show one short line per room: the
//! last 24 hours and all time. Reads go through core's job history, cost log and ended leader
//! sessions; a missing or unreadable room, job record or cost line counts as zero, never a panic.
//! Pure state — no GPUI.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::{leader_usage, registry::RoomPaths, view};

/// One room's token use over every account and agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomUsage {
    /// The room path, as passed to [`usage_by_room`].
    pub room: PathBuf,
    /// `input + output` tokens of the room's jobs whose start or finish is at or after
    /// `day_start`, and of its leader sessions that ended at or after it.
    pub day_tokens: u64,
    /// The same for every job the room ever ran and every counted leader session.
    pub total_tokens: u64,
}

/// The tokens each of `rooms` spent on all accounts: all time, and inside the window that starts
/// at `day_start`. One entry per room, in order. A job counts for the window when its start or
/// finish falls at or after `day_start`, a leader session when its last log entry does.
pub fn usage_by_room(rooms: &[PathBuf], day_start: DateTime<Utc>) -> Vec<RoomUsage> {
    usage_in(rooms, day_start, leader_usage::sessions_dir().ok().as_deref())
}

/// [`usage_by_room`] with the leader sessions kept in `sessions`.
fn usage_in(
    rooms: &[PathBuf],
    day_start: DateTime<Utc>,
    sessions: Option<&Path>,
) -> Vec<RoomUsage> {
    let paths = RoomPaths::read();
    rooms
        .iter()
        .map(|room| usage_of(room, day_start, &paths, sessions))
        .collect()
}

fn usage_of(
    room_path: &Path,
    day_start: DateTime<Utc>,
    paths: &RoomPaths,
    sessions: Option<&Path>,
) -> RoomUsage {
    let mut usage = RoomUsage {
        room: room_path.to_owned(),
        day_tokens: 0,
        total_tokens: 0,
    };
    let Ok(room) = super::read::open_room(room_path, paths) else {
        return usage;
    };
    if let Some(dir) = sessions {
        let file = leader_usage::sessions_file(dir, &room);
        for session in leader_usage::ended_sessions(&file, &room) {
            let tokens = session
                .usage
                .input_tokens
                .saturating_add(session.usage.output_tokens);
            usage.total_tokens = usage.total_tokens.saturating_add(tokens);
            if session.ended_at >= day_start {
                usage.day_tokens = usage.day_tokens.saturating_add(tokens);
            }
        }
    }
    let Ok(jobs) = view::job_history(&room, Utc::now()) else {
        return usage;
    };
    let mut by_job: HashMap<&str, u64> = HashMap::new();
    let costs = room.cost_history().unwrap_or_default();
    for entry in &costs {
        let Some(id) = entry.job.as_deref() else {
            continue;
        };
        let tokens = by_job.entry(id).or_default();
        *tokens = tokens.saturating_add(entry.input_tokens.saturating_add(entry.output_tokens));
    }
    for job in &jobs {
        let Some(tokens) = by_job.get(job.id.as_str()) else {
            continue;
        };
        usage.total_tokens = usage.total_tokens.saturating_add(*tokens);
        if in_window(job, day_start) {
            usage.day_tokens = usage.day_tokens.saturating_add(*tokens);
        }
    }
    usage
}

/// A job counts for a window when its start or its finish is at or after the window's start.
pub(super) fn in_window(job: &view::JobView, start: DateTime<Utc>) -> bool {
    job.started >= start || job.finished.is_some_and(|finished| finished >= start)
}

/// `950`, `950K`, `1.2M`, `48M`, `1.3B`: K/M/B steps, one decimal under 10.
pub fn abbreviate_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    let units = [(1e3, 'K'), (1e6, 'M'), (1e9, 'B')];
    for (ix, (size, suffix)) in units.iter().enumerate() {
        let value = tokens as f64 / size;
        let text = if value < 9.95 {
            format!("{value:.1}")
        } else {
            format!("{value:.0}")
        };
        // Three digits at most: 999_999 (1000K) and 1_200_000 (1200K) step up to the next unit.
        if ix + 1 == units.len() || value < 999.5 {
            return format!("{text}{suffix}");
        }
    }
    unreachable!("the last unit always returns")
}

/// `24h 1.2M · total 48M`.
pub fn usage_line(usage: &RoomUsage) -> String {
    format!(
        "24h {} · total {}",
        abbreviate_tokens(usage.day_tokens),
        abbreviate_tokens(usage.total_tokens)
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        "2026-12-09T10:00:00Z".parse::<DateTime<Utc>>().unwrap()
            + chrono::TimeDelta::minutes(minute)
    }

    fn iso(time: DateTime<Utc>) -> String {
        time.to_rfc3339()
    }

    /// A room folder `Room::open` accepts: `sessions.json`, an optional `jobs/` of records and
    /// a `costs.log`.
    fn room(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = crate::state::test_temp_dir();
        let room = dir.path().join(name);
        fs::create_dir_all(room.join("jobs")).unwrap();
        fs::write(room.join("sessions.json"), "{}").unwrap();
        (dir, room)
    }

    fn job(
        room: &Path,
        id: &str,
        account: Option<&str>,
        status: &str,
        started: DateTime<Utc>,
        finished: Option<DateTime<Utc>>,
    ) {
        let account = account.map_or(String::new(), |account| {
            format!(r#""account":"{account}","#)
        });
        fs::write(
            room.join("jobs").join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","status":"{status}","agent":"claude",{account}
                   "model":null,"effort":null,"task":"task {id}","started":"{}",
                   "finished":{},"pid":0,"session":null,"error":null}}"#,
                iso(started),
                finished.map_or("null".into(), |time| format!(r#""{}""#, iso(time))),
            ),
        )
        .unwrap();
    }

    fn cost(room: &Path, id: &str, account: Option<&str>, input: u64, output: u64) {
        let account = account.map_or(String::new(), |account| {
            format!(r#","account":"{account}""#)
        });
        let line = format!(
            r#"{{"time":"{}","agent":"claude"{account},"model":null,"effort":null,"input_tokens":{input},"cached_tokens":7,"output_tokens":{output},"seconds":1.0,"session":"s","job":"{id}"}}"#,
            iso(at(0)),
        );
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(room.join("costs.log"))
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    #[test]
    fn sums_every_account_per_room_for_the_day_and_all_time() {
        let (_dir, a) = room("a");
        let (_dir2, b) = room("b");
        job(&a, "w1", Some("work"), "done", at(0), Some(at(30)));
        cost(&a, "w1", Some("work"), 100, 50);
        // Another account in the same room counts too.
        job(&a, "o1", Some("other"), "done", at(0), Some(at(30)));
        cost(&a, "o1", Some("other"), 5_000, 5_000);
        // No account on the record still counts.
        job(&a, "w3", None, "done", at(0), Some(at(30)));
        cost(&a, "w3", Some("work"), 10, 5);
        // Unparseable and unrelated files never panic.
        fs::write(a.join("jobs").join("bad.json"), "not json").unwrap();
        fs::write(a.join("jobs").join("bad.md"), "x").unwrap();
        use std::io::Write;
        let mut costs = fs::OpenOptions::new()
            .append(true)
            .open(a.join("costs.log"))
            .unwrap();
        writeln!(costs, "torn line").unwrap();
        job(&b, "x1", Some("work"), "done", at(0), Some(at(30)));
        cost(&b, "x1", Some("work"), 1_000, 0);

        let usage = usage_by_room(&[a.clone(), b.clone(), a.join("gone")], at(-60));
        assert_eq!(usage.len(), 3);
        assert_eq!(usage[0].room, a);
        assert_eq!(usage[0].day_tokens, 150 + 10_000 + 15);
        assert_eq!(usage[0].total_tokens, 150 + 10_000 + 15);
        assert_eq!(usage[1].day_tokens, 1_000);
        assert_eq!(usage[1].total_tokens, 1_000);
        assert_eq!(
            usage[2],
            RoomUsage {
                room: a.join("gone"),
                day_tokens: 0,
                total_tokens: 0,
            }
        );
    }

    #[test]
    fn the_day_window_cuts_off_old_jobs_but_all_time_keeps_them() {
        let (_dir, a) = room("a");
        let start = at(0);
        // Started before the cut-off, finished after: in the day.
        job(&a, "span", Some("work"), "done", at(-10), Some(at(5)));
        cost(&a, "span", Some("work"), 10, 0);
        // Started exactly at the cut-off: in the day.
        job(&a, "edge", Some("work"), "done", at(0), Some(at(1)));
        cost(&a, "edge", Some("work"), 20, 0);
        // Finished before the cut-off: all time only.
        job(&a, "old", Some("work"), "done", at(-100), Some(at(-1)));
        cost(&a, "old", Some("work"), 400, 0);
        // A cost entry with no job record is skipped.
        cost(&a, "ghost", Some("work"), 9_999, 0);
        let usage = usage_by_room(&[a], start);
        assert_eq!(usage[0].day_tokens, 30);
        assert_eq!(usage[0].total_tokens, 430);
    }

    #[test]
    fn unreadable_or_missing_inputs_count_as_zero() {
        let dir = crate::state::test_temp_dir();
        // Not a room at all: no sessions.json.
        let bare = dir.path().join("bare");
        fs::create_dir_all(bare.join("jobs")).unwrap();
        // An initialized room with no jobs directory contents.
        let (_keep, empty) = room("empty");
        let usage = usage_by_room(&[bare, empty.clone(), dir.path().join("missing")], at(0));
        for entry in &usage {
            assert_eq!(entry.day_tokens, 0);
            assert_eq!(entry.total_tokens, 0);
        }
        assert_eq!(usage[1].room, empty);
        // A room whose only job record is corrupt still answers zero.
        let (_keep2, corrupt) = room("corrupt");
        fs::write(corrupt.join("jobs").join("bad.json"), "{").unwrap();
        let usage = usage_by_room(&[corrupt], at(0));
        assert_eq!(usage[0].day_tokens, 0);
        assert_eq!(usage[0].total_tokens, 0);
    }

    #[test]
    fn ended_leader_sessions_join_the_jobs_and_job_sessions_count_once() {
        let (dir, a) = room("a");
        job(&a, "w1", Some("work"), "done", at(0), Some(at(30)));
        cost(&a, "w1", Some("work"), 100, 50);
        let room = roomia_core::room::Room::open(&a).unwrap();
        let project = dir.path().join("claude/projects/p");
        fs::create_dir_all(&project).unwrap();
        let line = |id: &str, time: DateTime<Utc>| {
            serde_json::json!({
                "type": "assistant",
                "cwd": room.workspace(),
                "timestamp": iso(time),
                "message": {"id": id, "usage": {"input_tokens": 1_000, "output_tokens": 1}}
            })
            .to_string()
                + "\n"
        };
        fs::write(project.join("old.jsonl"), line("m1", at(-100))).unwrap();
        fs::write(project.join("new.jsonl"), line("m2", at(10))).unwrap();
        // `cost` records the job's calls in session `s`: not a leader's.
        fs::write(project.join("s.jsonl"), line("m3", at(10))).unwrap();
        let store = dir.path().join("sessions");
        let logs = leader_usage::LogDirs {
            claude: [dir.path().join("claude")].into(),
            ..Default::default()
        };
        let file = leader_usage::sessions_file(&store, &room);
        leader_usage::catch_up_from(&file, &room, &logs, &[]).unwrap();

        let rooms = std::slice::from_ref(&a);
        let usage = usage_in(rooms, at(0), Some(&store));
        assert_eq!(usage[0].day_tokens, 150 + 1_001);
        assert_eq!(usage[0].total_tokens, 150 + 2 * 1_001);

        // Resumed: the longer log replaces its record.
        let resumed = line("m1", at(-100)) + &line("m4", at(20));
        fs::write(project.join("old.jsonl"), resumed).unwrap();
        leader_usage::catch_up_from(&file, &room, &logs, &[]).unwrap();
        let usage = usage_in(rooms, at(0), Some(&store));
        assert_eq!(usage[0].day_tokens, 150 + 3 * 1_001);
        assert_eq!(usage[0].total_tokens, 150 + 3 * 1_001);
    }

    #[test]
    fn tokens_abbreviate_to_k_m_b() {
        assert_eq!(abbreviate_tokens(0), "0");
        assert_eq!(abbreviate_tokens(999), "999");
        assert_eq!(abbreviate_tokens(1_000), "1.0K");
        assert_eq!(abbreviate_tokens(9_400), "9.4K");
        assert_eq!(abbreviate_tokens(950_000), "950K");
        assert_eq!(abbreviate_tokens(999_999), "1.0M");
        assert_eq!(abbreviate_tokens(1_200_000), "1.2M");
        assert_eq!(abbreviate_tokens(48_000_000), "48M");
        assert_eq!(abbreviate_tokens(1_300_000_000), "1.3B");
        assert_eq!(abbreviate_tokens(u64::MAX), "18446744074B");
    }

    #[test]
    fn the_line_shows_both_windows() {
        let usage = RoomUsage {
            room: PathBuf::new(),
            day_tokens: 1_200_000,
            total_tokens: 48_000_000,
        };
        assert_eq!(usage_line(&usage), "24h 1.2M · total 48M");
    }
}
