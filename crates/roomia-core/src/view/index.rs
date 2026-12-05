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
    pub temporary: bool,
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
    /// Read registered rooms and rooms with running leaders. Temporary rooms are hidden.
    pub fn read() -> Result<Self> {
        Self::read_with_temporary(false)
    }

    pub fn read_with_temporary(include_temporary: bool) -> Result<Self> {
        Self::read_filtered(
            &registry::directory()?,
            &leaders::directory()?,
            include_temporary,
        )
    }

    pub fn read_in(dir: &Path, leaders_dir: &Path) -> Result<Self> {
        Self::read_filtered(dir, leaders_dir, false)
    }

    pub(crate) fn read_filtered(
        dir: &Path,
        leaders_dir: &Path,
        include_temporary: bool,
    ) -> Result<Self> {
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
            .filter_map(|entry| {
                let leaders = leaders_of(&entry.room);
                let temporary = entry.is_temporary(dir);
                if temporary && !include_temporary {
                    return None;
                }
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
                Some(RoomEntry {
                    leaders,
                    room: entry.room,
                    exists: project.is_some(),
                    temporary,
                    project,
                    last_event: entry.updated,
                    live_jobs,
                    chairs_busy,
                })
            })
            .collect();
        // Rooms that never had a job are not in the registry; a leader still lists them.
        for (room, found) in running {
            let temporary = registry::is_temporary(dir, &room);
            if temporary && !include_temporary {
                continue;
            }
            let project = project(&room);
            rooms.push(RoomEntry {
                exists: project.is_some(),
                temporary,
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
