use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::{jobs::Jobs, registry, room::Room};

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
}

impl RoomsIndex {
    /// Read every registry entry in path order, including old events and missing rooms.
    pub fn read() -> Result<Self> {
        Self::read_in(&registry::directory()?)
    }

    pub(crate) fn read_in(dir: &Path) -> Result<Self> {
        let mut rooms: Vec<_> = registry::entries(dir)
            .map(|entry| {
                let project = Room::open(&entry.room)
                    .ok()
                    .map(|room| super::project_name(&room.workspace()));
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
                    room: entry.room,
                    exists: project.is_some(),
                    project,
                    last_event: entry.updated,
                    live_jobs,
                    chairs_busy,
                }
            })
            .collect();
        rooms.sort_by(|left, right| left.room.cmp(&right.room));
        Ok(Self { rooms })
    }
}
