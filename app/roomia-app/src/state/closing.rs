//! Closing the app while jobs run: which rooms to ask about and which jobs a "Cancel jobs and
//! close" cancels. The decision is pure; `cancel_all` is the blocking part the views run on a
//! background thread.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use roomia_core::view::RoomEntry;

use super::{
    job_read,
    jobs::{JobRow, cancellable},
    room::{JobState, RoomDetails},
};

/// How often the histories are read again while waiting.
const POLL_EVERY: Duration = Duration::from_millis(300);

/// Rooms with running, waiting or queued jobs, from the state the app already reads: the
/// registry's live job count of every room whose folder exists, and the selected room's last
/// read. An empty list means the window closes as before, without asking.
pub fn rooms_with_jobs(
    entries: &[RoomEntry],
    selected: Option<(&Path, &RoomDetails)>,
) -> Vec<PathBuf> {
    let mut rooms: BTreeSet<PathBuf> = entries
        .iter()
        .filter(|entry| entry.exists && entry.live_jobs > 0)
        .map(|entry| entry.room.clone())
        .collect();
    if let Some((room, details)) = selected
        && details.jobs.iter().any(|job| {
            matches!(
                job.state,
                JobState::Working | JobState::Waiting | JobState::Queued
            )
        })
    {
        rooms.insert(room.to_owned());
    }
    rooms.into_iter().collect()
}

/// The jobs to cancel, as (room, id): every running, waiting or queued job in the histories.
pub fn to_cancel(histories: &[(PathBuf, Vec<JobRow>)]) -> Vec<(PathBuf, String)> {
    histories
        .iter()
        .flat_map(|(room, rows)| {
            rows.iter()
                .filter(|row| cancellable(row.status))
                .map(move |row| (room.clone(), row.id.clone()))
        })
        .collect()
}

/// Each room's history from `read`. A room that fails to read is reported, and keeps its rows
/// from `previous` so a passing read error does not end the wait early.
fn histories(
    rooms: &[PathBuf],
    previous: &[(PathBuf, Vec<JobRow>)],
    read: impl Fn(&Path) -> Result<Vec<JobRow>, String>,
) -> (Vec<(PathBuf, Vec<JobRow>)>, Vec<String>) {
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for room in rooms {
        match read(room) {
            Ok(rows) => found.push((room.clone(), rows)),
            Err(error) => {
                problems.push(format!("{}: could not read jobs: {error}", room.display()));
                if let Some((_, rows)) = previous.iter().find(|(known, _)| known == room) {
                    found.push((room.clone(), rows.clone()));
                }
            }
        }
    }
    (found, problems)
}

/// Cancels every running, waiting or queued job of `rooms` with `roomia job cancel` (each in its
/// own thread, as the Jobs panel does, each with `cancel_timeout`), then waits until none is left
/// or `wait` (`close.cancel_wait_s`) runs out. Returns what went wrong; the caller closes either
/// way.
pub fn cancel_all(
    roomia: Result<PathBuf, String>,
    rooms: &[PathBuf],
    wait: Duration,
    cancel_timeout: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + wait;
    let (mut known, mut problems) = histories(rooms, &[], job_read::history);
    let jobs = to_cancel(&known);
    let (sender, receiver) = mpsc::channel();
    for (room, id) in &jobs {
        let (sender, roomia, room, id) = (sender.clone(), roomia.clone(), room.clone(), id.clone());
        thread::spawn(move || {
            let result = job_read::cancel(roomia, &room, &id, cancel_timeout);
            let _ = sender.send(result.map_err(|error| format!("{id}: {error}")));
        });
    }
    drop(sender);
    for _ in &jobs {
        let left = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(left) {
            Ok(Ok(())) => {}
            Ok(Err(problem)) => problems.push(problem),
            Err(_) => {
                problems.push("some cancel commands did not finish in time".into());
                return problems;
            }
        }
    }
    loop {
        let (read, failed) = histories(rooms, &known, job_read::history);
        known = read;
        let left = to_cancel(&known);
        if left.is_empty() {
            return problems;
        }
        if Instant::now() >= deadline {
            for problem in failed {
                if !problems.contains(&problem) {
                    problems.push(problem);
                }
            }
            let ids: Vec<_> = left.into_iter().map(|(_, id)| id).collect();
            problems.push(format!("still running at close: {}", ids.join(", ")));
            return problems;
        }
        thread::sleep(POLL_EVERY.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use roomia_core::{jobs::Status, view::JobView};

    use super::*;
    use crate::state::room::Leader;

    fn entry(room: &str, exists: bool, live_jobs: usize) -> RoomEntry {
        RoomEntry {
            room: room.into(),
            exists,
            temporary: false,
            project: None,
            last_event: None,
            live_jobs,
            chairs_busy: 0,
            agents: Vec::new(),
            spend_5h: 0,
            leaders: Vec::new(),
        }
    }

    fn job(id: &str, status: Status) -> JobView {
        JobView {
            id: id.into(),
            chair: None,
            label: String::new(),
            agent: "codex".into(),
            account: None,
            model: None,
            model_reason: None,
            effort: None,
            role: None,
            status,
            phase: None,
            waiting_on: None,
            task: id.into(),
            full_task: id.into(),
            checkout: None,
            started: Utc::now(),
            finished: None,
            merge_started: None,
            estimate_minutes: None,
            handoff: false,
            unread: false,
            chair_freed: false,
            stale: false,
            progress: None,
            error: None,
            warnings: Vec::new(),
            message: None,
            quota_attempts: Vec::new(),
            landed_outside: None,
            shell_deviations: None,
            access: None,
            file_wait: None,
            parents: Vec::new(),
            conversation: None,
            prompt_parts: None,
        }
    }

    fn details(jobs: &[JobView]) -> RoomDetails {
        RoomDetails::new(
            "/r/sel".into(),
            "sel".into(),
            "/r".into(),
            true,
            None,
            Leader::None,
            2,
            jobs,
            &[],
            Utc::now(),
        )
    }

    #[test]
    fn asks_only_when_a_known_room_has_live_jobs() {
        let entries = [
            entry("/r/a", true, 2),
            entry("/r/idle", true, 0),
            entry("/r/gone", false, 3),
        ];
        assert_eq!(rooms_with_jobs(&entries, None), [PathBuf::from("/r/a")]);
        assert!(rooms_with_jobs(&entries[1..], None).is_empty());

        // The selected room's last read counts too, even before the registry catches up.
        let room = Path::new("/r/sel");
        let queued = details(&[job("q", Status::Queued)]);
        assert_eq!(
            rooms_with_jobs(&entries[1..], Some((room, &queued))),
            [PathBuf::from("/r/sel")]
        );
        // Merging and finished jobs do not hold the close back.
        let merging = details(&[job("m", Status::Merging), job("d", Status::Done)]);
        assert!(rooms_with_jobs(&entries[1..], Some((room, &merging))).is_empty());
        // No duplicates when both sources name the same room.
        let both = [entry("/r/sel", true, 1)];
        assert_eq!(rooms_with_jobs(&both, Some((room, &queued))).len(), 1);
    }

    #[test]
    fn cancels_running_waiting_and_queued_jobs_of_every_room() {
        let row = |id: &str, status| JobRow::from_view(&job(id, status));
        let histories = [
            (
                PathBuf::from("/r/a"),
                vec![
                    row("run", Status::Running),
                    row("done", Status::Done),
                    row("wait", Status::Waiting),
                ],
            ),
            (
                PathBuf::from("/r/b"),
                vec![row("queue", Status::Queued), row("merge", Status::Merging)],
            ),
        ];
        assert_eq!(
            to_cancel(&histories),
            [
                (PathBuf::from("/r/a"), "run".to_owned()),
                (PathBuf::from("/r/a"), "wait".to_owned()),
                (PathBuf::from("/r/b"), "queue".to_owned()),
            ]
        );
        assert!(to_cancel(&[]).is_empty());
    }

    #[test]
    fn a_room_that_fails_to_read_is_reported_and_keeps_its_last_rows() {
        let row = |id: &str, status| JobRow::from_view(&job(id, status));
        let rooms = [PathBuf::from("/r/a"), PathBuf::from("/r/b")];
        let read = |room: &Path| {
            if room == Path::new("/r/b") {
                Err("locked".to_owned())
            } else {
                Ok(vec![row("run", Status::Running)])
            }
        };
        let (found, problems) = histories(&rooms, &[], read);
        assert_eq!(found.len(), 1);
        assert_eq!(problems, ["/r/b: could not read jobs: locked"]);

        // While waiting, a failed read keeps the room's last rows instead of reading as done.
        let previous = [(PathBuf::from("/r/b"), vec![row("wait", Status::Waiting)])];
        let (found, _) = histories(&rooms, &previous, read);
        assert_eq!(
            to_cancel(&found),
            [
                (PathBuf::from("/r/a"), "run".to_owned()),
                (PathBuf::from("/r/b"), "wait".to_owned()),
            ]
        );
    }
}
