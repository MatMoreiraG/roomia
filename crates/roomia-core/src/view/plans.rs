//! Saved goal plans for readers: no lock, no writes.

use std::{fs, io::ErrorKind};

use anyhow::{Context, Result};

use crate::{plan::Plan, room::Room};

/// Every plan saved in the room (`plans/ID.json`), newest first. A room without plans gives an
/// empty list; a file that cannot be read or parsed is left out.
pub fn saved_plans(room: &Room) -> Result<Vec<Plan>> {
    let dir = room.path().join("plans");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let mut plans: Vec<Plan> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "json" {
                return None;
            }
            serde_json::from_slice(&fs::read(&path).ok()?).ok()
        })
        .collect();
    plans.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.id.cmp(&a.id)));
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};

    use super::*;

    fn plan(id: &str, created: &str) -> Plan {
        Plan {
            id: id.into(),
            created: created.parse::<DateTime<Utc>>().unwrap(),
            goal: format!("Goal {id}"),
            tier: None,
            kind: None,
            warnings: Vec::new(),
            tasks: Vec::new(),
        }
    }

    #[test]
    fn lists_saved_plans_newest_first_and_skips_bad_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = root.path().join("project");
        let room_path = workspace.join(".roomia");
        fs::create_dir_all(&room_path)?;
        fs::write(room_path.join("sessions.json"), "{}")?;
        fs::write(
            room_path.join("room.toml"),
            format!("workspace = {workspace:?}\n[room]\nchairs = 1\n"),
        )?;
        let room = Room::open(&room_path)?;
        assert!(saved_plans(&room)?.is_empty());

        plan("20261201-100000-0001", "2026-12-01T10:00:00Z").save(room.path())?;
        plan("20261203-100000-0002", "2026-12-03T10:00:00Z").save(room.path())?;
        fs::write(room_path.join("plans/broken.json"), "{")?;
        fs::write(room_path.join("plans/notes.txt"), "not a plan")?;
        let ids: Vec<String> = saved_plans(&room)?
            .into_iter()
            .map(|plan| plan.id)
            .collect();
        assert_eq!(ids, ["20261203-100000-0002", "20261201-100000-0001"]);
        Ok(())
    }
}
