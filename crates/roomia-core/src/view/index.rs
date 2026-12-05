use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::{jobs::Jobs, leaders, registry, room::Room};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RoomsIndex {
    pub rooms: Vec<RoomEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RoomEntry {
    pub room: PathBuf,
    pub exists: bool,
    pub project: Option<String>,
    pub last_event: Option<DateTime<Utc>>,
    pub live_jobs: usize,
    pub chairs_busy: usize,
    /// Leaders `roomia lead` recorded for this room whose process still runs (`leaders`),
    /// oldest first. Stale records are left out.
    pub leaders: Vec<RunningLeader>,
}

/// A running leader as the rooms list shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunningLeader {
    pub account: String,
    pub program: String,
    pub pid: u32,
    pub session: Option<String>,
    pub started: DateTime<Utc>,
    /// Checked by start time and run id; `false` when its environment could not be read.
    pub verified: bool,
}

impl RunningLeader {
    fn of(found: &leaders::Found) -> Self {
        let record = &found.record;
        Self {
            account: record.account.clone(),
            program: record.program.clone(),
            pid: record.pid,
            session: record.session.clone(),
            started: record.started,
            verified: found.liveness == leaders::Liveness::Running,
        }
    }
}

impl RoomsIndex {
    /// Read every registry entry in path order, including old events and missing rooms, and
    /// every room with a running leader.
    pub fn read() -> Result<Self> {
        Self::read_in(&registry::directory()?, &leaders::directory()?)
    }

    pub fn read_in(dir: &Path, leaders_dir: &Path) -> Result<Self> {
        let mut running = leaders::running_in(leaders_dir);
        let mut leaders_of = |room: &Path| -> Vec<RunningLeader> {
            let canonical = room.canonicalize().unwrap_or_else(|_| room.to_owned());
            running
                .remove(&canonical)
                .or_else(|| running.remove(room))
                .unwrap_or_default()
                .iter()
                .map(RunningLeader::of)
                .collect()
        };
        let mut rooms: Vec<_> = registry::entries(dir)
            .map(|entry| {
                let project = project(&entry.room);
                let mut live_jobs = 0;
                let mut chairs_busy = 0;
                for (id, process) in entry.jobs {
                    if process.alive(&entry.room, &id) {
                        live_jobs += 1;
                        if let Some(agent) = entry.seated.get(&id)
                            && Jobs::owns_chair(&entry.room, &id, agent)
                        {
                            chairs_busy += 1;
                        }
                    }
                }
                RoomEntry {
                    leaders: leaders_of(&entry.room),
                    room: entry.room,
                    exists: project.is_some(),
                    project,
                    last_event: entry.updated,
                    live_jobs,
                    chairs_busy,
                }
            })
            .collect();
        // Rooms that never had a job are not in the registry; a leader still lists them.
        for (room, found) in running {
            let project = project(&room);
            rooms.push(RoomEntry {
                exists: project.is_some(),
                project,
                last_event: None,
                live_jobs: 0,
                chairs_busy: 0,
                leaders: found.iter().map(RunningLeader::of).collect(),
                room,
            });
        }
        rooms.sort_by(|left, right| left.room.cmp(&right.room));
        Ok(Self { rooms })
    }
}

fn project(room: &Path) -> Option<String> {
    Room::open(room)
        .ok()
        .map(|room| super::project_name(&room.workspace()))
}
