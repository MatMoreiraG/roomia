//! Per-room token use inside an account's quota windows, so the sidebar can show how much of
//! each account's 5 h and weekly quota each room consumed. Reads go through core's job history
//! and cost log; a missing or unreadable room, job record or cost line counts as zero, never a
//! panic. Pure state — no GPUI — not wired into a view yet (the sidebar lands in a later task).
#![allow(dead_code)]

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::{names::Names, room::Room, view};

/// One room's token use on one account inside its current quota windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomUsage {
    /// The room path, as passed to [`usage_by_room`].
    pub room: PathBuf,
    /// `input + output` tokens — the same sum `free_tokens` reports — of the room's jobs on the
    /// account whose start or finish is at or after `five_hour_start`.
    pub five_hour_tokens: u64,
    /// The same for `week_start`.
    pub weekly_tokens: u64,
}

/// The tokens each of `rooms` spent on `account` (the shown name the quota rows use) inside the
/// windows that start at `five_hour_start` and `week_start`. One entry per room, in order. A job
/// counts when its account matches and its start or finish falls at or after the window start;
/// a job record without an account falls back to the account its cost entries name.
pub fn usage_by_room(
    rooms: &[PathBuf],
    account: &str,
    five_hour_start: DateTime<Utc>,
    week_start: DateTime<Utc>,
) -> Vec<RoomUsage> {
    let names = Names::load();
    rooms
        .iter()
        .map(|room| usage_of(room, account, five_hour_start, week_start, &names))
        .collect()
}

fn usage_of(
    room_path: &Path,
    account: &str,
    five_hour_start: DateTime<Utc>,
    week_start: DateTime<Utc>,
    names: &Names,
) -> RoomUsage {
    let mut usage = RoomUsage {
        room: room_path.to_owned(),
        five_hour_tokens: 0,
        weekly_tokens: 0,
    };
    let Ok(room) = Room::open(room_path) else {
        return usage;
    };
    let Ok(jobs) = view::job_history(&room, Utc::now()) else {
        return usage;
    };
    // Tokens per job id, with the account names its cost entries carry for records that have
    // none. An entry belongs to its account when it has one, else to its agent, as `free_tokens`.
    let mut by_job: HashMap<&str, (u64, BTreeSet<String>)> = HashMap::new();
    let costs = room.cost_history().unwrap_or_default();
    for entry in &costs {
        let Some(id) = entry.job.as_deref() else {
            continue;
        };
        let (tokens, accounts) = by_job.entry(id).or_default();
        *tokens = tokens.saturating_add(
            entry
                .input_tokens
                .saturating_add(entry.output_tokens),
        );
        accounts.insert(
            names
                .show(entry.account.as_deref().unwrap_or(entry.agent.as_str()))
                .to_owned(),
        );
    }
    for job in &jobs {
        let Some((tokens, accounts)) = by_job.get(job.id.as_str()) else {
            continue;
        };
        let matches = match job.account.as_deref() {
            Some(name) => name == account,
            None => accounts.iter().any(|name| name.as_str() == account),
        };
        if !matches {
            continue;
        }
        if in_window(job, five_hour_start) {
            usage.five_hour_tokens = usage.five_hour_tokens.saturating_add(*tokens);
        }
        if in_window(job, week_start) {
            usage.weekly_tokens = usage.weekly_tokens.saturating_add(*tokens);
        }
    }
    usage
}

/// A job counts for a window when its start or its finish is at or after the window's start.
fn in_window(job: &view::JobView, start: DateTime<Utc>) -> bool {
    job.started >= start || job.finished.is_some_and(|finished| finished >= start)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        "2026-12-09T10:00:00Z".parse::<DateTime<Utc>>().unwrap() + chrono::TimeDelta::minutes(minute)
    }

    fn iso(time: DateTime<Utc>) -> String {
        time.to_rfc3339()
    }

    /// A room folder `Room::open` accepts: `sessions.json`, an optional `jobs/` of records and
    /// a `costs.log`.
    fn room(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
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
        let account = account.map_or(String::new(), |account| format!(r#""account":"{account}","#));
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
        let account = account.map_or(String::new(), |account| format!(r#","account":"{account}""#));
        let line = format!(
            r#"{{"time":"{}","agent":"claude"{account},"model":null,"effort":null,
               "input_tokens":{input},"cached_tokens":7,"output_tokens":{output},
               "seconds":1.0,"session":"s","job":"{id}"}}"#,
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
    fn counts_each_rooms_jobs_on_the_account_inside_both_windows() {
        let (_dir, a) = room("a");
        let (_dir2, b) = room("b");
        // On "work", finished inside the 5 h window.
        job(&a, "w1", Some("work"), "done", at(0), Some(at(30)));
        cost(&a, "w1", Some("work"), 100, 50);
        // On "work", started inside the week but before the 5 h window, finished inside it.
        job(&a, "w2", Some("work"), "done", at(-600), Some(at(10)));
        cost(&a, "w2", Some("work"), 200, 100);
        // On "work", started before the week and finished inside it: weekly only.
        job(&a, "old", Some("work"), "done", at(-800), Some(at(-100)));
        cost(&a, "old", Some("work"), 999, 999);
        // Another account in the same room.
        job(&a, "o1", Some("other"), "done", at(0), Some(at(30)));
        cost(&a, "o1", Some("other"), 5_000, 5_000);
        // No account on the record: the cost entry's account decides.
        job(&a, "w3", None, "done", at(0), Some(at(30)));
        cost(&a, "w3", Some("work"), 10, 5);
        // A running job counts by its start: in the week, before the 5 h window. Its fresh
        // `.run` file keeps the projection from calling the runner dead.
        job(&a, "run", Some("work"), "running", at(-100), None);
        fs::write(a.join("jobs").join("run.run"), "").unwrap();
        cost(&a, "run", Some("work"), 7, 3);
        // Unparseable and unrelated files never panic.
        fs::write(a.join("jobs").join("bad.json"), "not json").unwrap();
        fs::write(a.join("jobs").join("bad.md"), "x").unwrap();
        use std::io::Write;
        let mut costs = fs::OpenOptions::new()
            .append(true)
            .open(a.join("costs.log"))
            .unwrap();
        writeln!(costs, "torn line").unwrap();

        // Same shape in a second room: only its own jobs count there.
        job(&b, "x1", Some("work"), "done", at(0), Some(at(30)));
        cost(&b, "x1", Some("work"), 1_000, 0);

        let usage = usage_by_room(
            &[a.clone(), b.clone(), a.join("gone")],
            "work",
            at(0),
            at(-700),
        );
        assert_eq!(usage.len(), 3);
        // 150 + 300 + 15; "old" finished before the 5 h window, "run" started before it,
        // "o1" is another account.
        assert_eq!(usage[0].five_hour_tokens, 465);
        // The week also holds "old" (1998) and the still-running job (10).
        assert_eq!(usage[0].weekly_tokens, 465 + 1_998 + 10);
        assert_eq!(usage[0].room, a);
        assert_eq!(usage[1].five_hour_tokens, 1_000);
        assert_eq!(usage[1].weekly_tokens, 1_000);
        assert_eq!(
            usage[2],
            RoomUsage {
                room: a.join("gone"),
                five_hour_tokens: 0,
                weekly_tokens: 0,
            }
        );
        // Cached tokens are not part of the sum (free_tokens counts input + output only).
        let _ = _dir;
        let _ = _dir2;
    }

    #[test]
    fn unreadable_or_missing_inputs_count_as_zero() {
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        // Not a room at all: no sessions.json.
        let bare = dir.path().join("bare");
        fs::create_dir_all(bare.join("jobs")).unwrap();
        // An initialized room with no jobs directory contents.
        let (_keep, empty) = room("empty");
        let usage = usage_by_room(
            &[bare, empty.clone(), dir.path().join("missing")],
            "work",
            at(0),
            at(-700),
        );
        for entry in &usage {
            assert_eq!(entry.five_hour_tokens, 0);
            assert_eq!(entry.weekly_tokens, 0);
        }
        assert_eq!(usage[1].room, empty);
        // A room whose only job record is corrupt still answers zero.
        let (_keep2, corrupt) = room("corrupt");
        fs::write(corrupt.join("jobs").join("bad.json"), "{").unwrap();
        let usage = usage_by_room(&[corrupt], "work", at(0), at(-700));
        assert_eq!(usage[0].five_hour_tokens, 0);
        assert_eq!(usage[0].weekly_tokens, 0);
    }
}
