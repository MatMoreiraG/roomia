use std::collections::BTreeSet;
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
    /// Names of the agents holding a chair, sorted, no duplicates.
    pub agents: Vec<String>,
    /// Tokens the room's jobs spent in the five hours before the registry entry was written.
    pub spend_5h: u64,
    /// Leaders `roomia lead` recorded for this room whose process still runs (`leaders`),
    /// oldest first. Stale records are left out.
    pub leaders: Vec<RunningLeader>,
}

impl RoomEntry {
    /// `spend_5h` shortened for a one-line listing: `3.3M`, `360k`, `950`.
    pub fn spend_short(&self) -> String {
        crate::jobs::tokens_short(self.spend_5h)
    }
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

    /// Read the room list for a caller that follows verified renames, including cold external moves.
    pub fn read_located(include_temporary: bool, paths: &registry::RoomPaths) -> Result<Self> {
        Self::read_rooms(
            &registry::directory()?,
            &leaders::directory()?,
            include_temporary,
            Some(paths),
        )
    }

    pub(crate) fn read_filtered(
        dir: &Path,
        leaders_dir: &Path,
        include_temporary: bool,
    ) -> Result<Self> {
        Self::read_rooms(dir, leaders_dir, include_temporary, None)
    }

    fn read_rooms(
        dir: &Path,
        leaders_dir: &Path,
        include_temporary: bool,
        paths: Option<&registry::RoomPaths>,
    ) -> Result<Self> {
        let mut running = match paths {
            Some(paths) => leaders::running_located(leaders_dir, paths),
            None => leaders::running_in(leaders_dir),
        };
        let mut leaders_of = |room: &Path| -> Vec<RunningLeader> {
            let canonical =
                roomia_platform::fs::canonicalize(room).unwrap_or_else(|_| room.to_owned());
            running
                .remove(&canonical)
                .or_else(|| running.remove(room))
                .unwrap_or_default()
                .iter()
                .map(RunningLeader::of)
                .collect()
        };
        let mut rooms: Vec<_> = registry::keyed_entries(dir)
            .filter_map(|(key, mut entry)| {
                let location = paths.map_or(Ok(None), |paths| paths.entry(&entry.room, &key));
                let recorded_temporary = entry.is_temporary(dir);
                if let Ok(Some(location)) = &location {
                    entry.room.clone_from(&location.room);
                }
                let temporary = recorded_temporary || entry.is_temporary(dir);
                let leaders = leaders_of(&entry.room);
                if temporary && !include_temporary {
                    return None;
                }
                let project = match location {
                    Ok(Some(location)) => Room::open_located(&location)
                        .ok()
                        .map(|room| super::project_name(&room.workspace())),
                    Ok(None) => project(&entry.room),
                    Err(_) => None,
                };
                let mut live_jobs = 0;
                let mut chairs_busy = 0;
                let mut agents = BTreeSet::new();
                for (id, process) in entry.jobs.into_iter().filter(|_| project.is_some()) {
                    if process.alive(&entry.room, &id) {
                        live_jobs += 1;
                        if let Some(agent) = entry.seated.get(&id)
                            && Jobs::owns_chair(&entry.room, &id, agent)
                        {
                            chairs_busy += 1;
                            agents.insert(agent.clone());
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
                    agents: agents.into_iter().collect(),
                    spend_5h: entry.spend_5h,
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
                agents: Vec::new(),
                spend_5h: 0,
                leaders: found.iter().map(RunningLeader::of).collect(),
                room,
            });
        }
        rooms.sort_by(|left, right| left.room.cmp(&right.room));
        if paths.is_some() {
            rooms.dedup_by(|later, earlier| {
                if later.room != earlier.room {
                    return false;
                }
                if later.exists && (!earlier.exists || later.last_event > earlier.last_event) {
                    later.leaders.append(&mut earlier.leaders);
                    std::mem::swap(earlier, later);
                } else {
                    earlier.leaders.append(&mut later.leaders);
                }
                true
            });
        }
        Ok(Self { rooms })
    }
}

fn project(room: &Path) -> Option<String> {
    Room::open(room)
        .ok()
        .map(|room| super::project_name(&room.workspace()))
}
