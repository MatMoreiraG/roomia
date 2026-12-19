//! The sidebar's rooms list, built from core's `RoomsIndex` entries.
//!
//! "Running" means the room has live jobs or a running leader that `roomia lead` recorded (core's
//! `leaders`), wherever it was started.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use roomia_core::view::RoomEntry;

#[derive(Clone, Debug, PartialEq)]
pub struct RoomRow {
    pub path: PathBuf,
    pub name: String,
    /// The parent folder, shown when two rooms have the same name.
    pub hint: Option<String>,
    pub exists: bool,
    pub running: bool,
    /// Chairs busy with a live job.
    pub working: usize,
    pub live_jobs: usize,
    /// Running leaders recorded for the room, this window's own included.
    pub leaders: usize,
    pub last_event: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoomList {
    /// Rows to draw, in order.
    pub rows: Vec<RoomRow>,
    /// Registry entries whose folder is gone.
    pub missing: usize,
    /// Rooms whose folder exists.
    pub present: usize,
    pub running: usize,
}

impl RoomList {
    /// Running rooms first (by name), then stopped rooms, most recent first. Rooms whose folder is
    /// gone are counted and, with `show_missing`, listed last.
    pub fn build(entries: &[RoomEntry], show_missing: bool) -> Self {
        let mut rows: Vec<RoomRow> = entries
            .iter()
            .filter(|entry| show_missing || entry.exists)
            .map(row)
            .collect();
        let missing = entries.iter().filter(|entry| !entry.exists).count();
        let present = entries.len() - missing;
        let running = rows.iter().filter(|row| row.running).count();

        let mut names: BTreeMap<&str, usize> = BTreeMap::new();
        for row in &rows {
            *names.entry(row.name.as_str()).or_default() += 1;
        }
        let duplicated: Vec<bool> = rows
            .iter()
            .map(|row| names[row.name.as_str()] > 1)
            .collect();
        for (row, duplicated) in rows.iter_mut().zip(duplicated) {
            if duplicated {
                row.hint = parent_name(&row.path);
            }
        }

        rows.sort_by(|a, b| {
            b.exists
                .cmp(&a.exists)
                .then(b.running.cmp(&a.running))
                .then_with(|| {
                    if a.running {
                        std::cmp::Ordering::Equal
                    } else {
                        b.last_event.cmp(&a.last_event)
                    }
                })
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.path.cmp(&b.path))
        });
        Self {
            rows,
            missing,
            present,
            running,
        }
    }

    pub fn position(&self, path: &Path) -> Option<usize> {
        self.rows.iter().position(|row| row.path == path)
    }

    /// The indexes of the rows the sidebar filter `query` keeps, in list order.
    pub fn matching(&self, query: &str) -> Vec<usize> {
        (0..self.rows.len())
            .filter(|&ix| self.rows[ix].matches(query))
            .collect()
    }

    /// The summary in the sidebar header, such as `2 of 14 running`.
    pub fn summary(&self) -> String {
        format!("{} of {} running", self.running, self.present)
    }
}

impl RoomRow {
    /// Whether the sidebar filter keeps the row: every word of `query` is part of the name or
    /// the path, ignoring case. An empty query keeps every row.
    pub fn matches(&self, query: &str) -> bool {
        let name = self.name.to_lowercase();
        let path = self.path.to_string_lossy().to_lowercase();
        query
            .split_whitespace()
            .map(str::to_lowercase)
            .all(|word| name.contains(&word) || path.contains(&word))
    }

    /// The sidebar's note for the row. `lead` is this window's leader for the room: `Some(true)`
    /// running, `Some(false)` exited, `None` no terminal here. The registry lists this window's
    /// own leader too, so `running` alone does not mean there is work.
    pub fn note(&self, lead: Option<bool>) -> Option<String> {
        let working = (self.live_jobs > 0).then(|| format!("{} working", self.working));
        let note = match (lead, working) {
            (Some(true), None) => Some("leader".to_owned()),
            (Some(true), Some(working)) => Some(format!("leader · {working}")),
            (Some(false), None) => Some("leader exited".to_owned()),
            (Some(false), Some(working)) => Some(format!("leader exited · {working}")),
            (None, _) if !self.running => None,
            (None, None) => Some("leader elsewhere".to_owned()),
            (None, Some(working)) if self.leaders > 0 => {
                Some(format!("leader elsewhere · {working}"))
            }
            (None, working) => working,
        };
        note.or_else(|| (!self.exists).then(|| "missing".to_owned()))
    }
}

fn row(entry: &RoomEntry) -> RoomRow {
    // A room without a workspace setting is its own workspace, so core names it `.roomia` or
    // `room`; the project folder around it says more.
    let name = entry
        .project
        .clone()
        .filter(|name| !matches!(name.as_str(), ".roomia" | "room"))
        .unwrap_or_else(|| folder_name(project_folder(&entry.room)));
    RoomRow {
        path: entry.room.clone(),
        name,
        hint: None,
        exists: entry.exists,
        running: entry.exists && (entry.live_jobs > 0 || !entry.leaders.is_empty()),
        working: entry.chairs_busy,
        live_jobs: entry.live_jobs,
        leaders: entry.leaders.len(),
        last_event: entry.last_event,
    }
}

/// The folder a room belongs to: `P` for `P/.roomia` or `P/room`, else the room folder itself.
fn project_folder(room: &Path) -> &Path {
    match room.file_name().and_then(|name| name.to_str()) {
        Some(".roomia" | "room") => room.parent().unwrap_or(room),
        _ => room,
    }
}

fn folder_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn parent_name(room: &Path) -> Option<String> {
    project_folder(room)
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn entry(room: &str, project: Option<&str>, live: usize, busy: usize, hour: u32) -> RoomEntry {
        RoomEntry {
            room: room.into(),
            exists: project.is_some(),
            temporary: false,
            project: project.map(str::to_owned),
            last_event: Some(Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0).unwrap()),
            live_jobs: live,
            chairs_busy: busy,
            agents: Vec::new(),
            spend_5h: 0,
            leaders: Vec::new(),
        }
    }

    fn names(list: &RoomList) -> Vec<&str> {
        list.rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn the_filter_matches_name_or_path_ignoring_case_and_keeps_the_order() {
        let entries = [
            entry("/w/Alpha/.roomia", Some("Alpha"), 1, 1, 3),
            entry("/w/beta/.roomia", Some("beta"), 0, 0, 2),
            entry("/lab/gamma/.roomia", Some("gamma"), 0, 0, 1),
        ];
        let list = RoomList::build(&entries, false);
        assert_eq!(list.matching(""), [0, 1, 2]);
        assert_eq!(list.matching("   "), [0, 1, 2]);
        assert_eq!(list.matching("ALPHA"), [0]);
        assert_eq!(list.matching("et"), [1]);
        assert_eq!(list.matching("lab"), [2]);
        assert_eq!(list.matching("/w/"), [0, 1]);
        assert_eq!(list.matching("w bet"), [1]);
        assert!(list.matching("zeta").is_empty());
    }

    #[test]
    fn running_rooms_come_first_then_recent_stopped_ones() {
        let entries = [
            entry("/w/old/.roomia", Some("old"), 0, 0, 1),
            entry("/w/zeta/.roomia", Some("zeta"), 2, 1, 2),
            entry("/w/recent/.roomia", Some("recent"), 0, 0, 9),
            entry("/w/alpha/.roomia", Some("alpha"), 1, 1, 3),
        ];
        let list = RoomList::build(&entries, false);
        assert_eq!(names(&list), ["alpha", "zeta", "recent", "old"]);
        assert_eq!(list.running, 2);
        assert_eq!(list.summary(), "2 of 4 running");
        let zeta = &list.rows[1];
        assert!(zeta.running);
        assert_eq!((zeta.working, zeta.live_jobs), (1, 2));
    }

    #[test]
    fn missing_folders_are_counted_and_hidden_unless_asked() {
        let mut entries = vec![entry("/w/kept/.roomia", Some("kept"), 0, 0, 1)];
        for i in 0..3000 {
            entries.push(entry(&format!("/tmp/run{i}/room"), None, 0, 0, 2));
        }
        let hidden = RoomList::build(&entries, false);
        assert_eq!(names(&hidden), ["kept"]);
        assert_eq!((hidden.missing, hidden.present), (3000, 1));

        let shown = RoomList::build(&entries, true);
        assert_eq!(shown.rows.len(), 3001);
        assert_eq!(shown.rows[0].name, "kept");
        let gone = &shown.rows[1];
        assert!(!gone.exists && !gone.running);
        // A missing room is named after its project folder, not `room`.
        assert!(gone.name.starts_with("run"));
        assert_eq!(shown.summary(), "0 of 1 running");
    }

    #[test]
    fn a_room_with_only_a_running_leader_counts_as_running() {
        let mut idle = entry("/w/solo/.roomia", Some("solo"), 0, 0, 1);
        idle.leaders.push(roomia_core::view::RunningLeader {
            account: "work".into(),
            program: "claude".into(),
            pid: 1,
            session: None,
            started: Utc.with_ymd_and_hms(2026, 12, 1, 1, 0, 0).unwrap(),
            verified: true,
        });
        let list = RoomList::build(
            &[idle, entry("/w/other/.roomia", Some("other"), 0, 0, 2)],
            false,
        );
        assert_eq!(names(&list), ["solo", "other"]);
        assert!(list.rows[0].running);
        assert_eq!((list.rows[0].leaders, list.rows[0].live_jobs), (1, 0));
        assert_eq!(list.summary(), "1 of 2 running");
    }

    #[test]
    fn the_note_says_leader_alone_when_nothing_works() {
        let leader = roomia_core::view::RunningLeader {
            account: "work".into(),
            program: "claude".into(),
            pid: 1,
            session: None,
            started: Utc.with_ymd_and_hms(2026, 12, 1, 1, 0, 0).unwrap(),
            verified: true,
        };
        // The registry lists this window's own leader, so the room reads as running.
        let mut idle = entry("/w/solo/.roomia", Some("solo"), 0, 0, 1);
        idle.leaders.push(leader.clone());
        let mut busy = entry("/w/busy/.roomia", Some("busy"), 2, 1, 1);
        busy.leaders.push(leader);
        let jobs_only = entry("/w/jobs/.roomia", Some("jobs"), 1, 1, 1);
        let list = RoomList::build(&[idle, busy, jobs_only], false);
        let row = |name: &str| list.rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row("solo").note(Some(true)).as_deref(), Some("leader"));
        assert_eq!(
            row("busy").note(Some(true)).as_deref(),
            Some("leader · 1 working")
        );
        // Jobs outlive an exited leader, and still show.
        assert_eq!(
            row("busy").note(Some(false)).as_deref(),
            Some("leader exited · 1 working")
        );
        assert_eq!(
            row("solo").note(Some(false)).as_deref(),
            Some("leader exited")
        );
        assert_eq!(row("solo").note(None).as_deref(), Some("leader elsewhere"));
        assert_eq!(
            row("busy").note(None).as_deref(),
            Some("leader elsewhere · 1 working")
        );
        assert_eq!(row("jobs").note(None).as_deref(), Some("1 working"));
        let gone = RoomList::build(&[entry("/gone/.roomia", None, 0, 0, 1)], true);
        assert_eq!(gone.rows[0].note(None).as_deref(), Some("missing"));
    }

    #[test]
    fn a_missing_room_never_counts_as_running() {
        let list = RoomList::build(&[entry("/gone/.roomia", None, 3, 2, 1)], true);
        assert!(!list.rows[0].running);
        assert_eq!(list.running, 0);
    }

    #[test]
    fn same_names_get_their_parent_folder_as_hint() {
        let entries = [
            entry("/home/a/app/.roomia", Some("app"), 0, 0, 1),
            entry("/srv/b/app/.roomia", Some("app"), 0, 0, 2),
            entry("/home/a/solo/.roomia", Some("solo"), 0, 0, 3),
        ];
        let list = RoomList::build(&entries, false);
        let hints: Vec<_> = list.rows.iter().map(|row| row.hint.as_deref()).collect();
        assert_eq!(hints, [None, Some("b"), Some("a")]);
        assert_eq!(list.position(Path::new("/srv/b/app/.roomia")), Some(1));
        assert_eq!(list.position(Path::new("/nowhere")), None);
    }

    #[test]
    fn room_folder_names_fall_back_to_the_folder() {
        assert_eq!(project_folder(Path::new("/p/x/.roomia")), Path::new("/p/x"));
        assert_eq!(project_folder(Path::new("/p/x/room")), Path::new("/p/x"));
        assert_eq!(
            project_folder(Path::new("/p/rooms/r1")),
            Path::new("/p/rooms/r1")
        );
        assert_eq!(folder_name(Path::new("/")), "/");
        let list = RoomList::build(
            &[
                entry("/p/chat/.roomia", Some(".roomia"), 0, 0, 1),
                entry("/p/other/room", Some("room"), 0, 0, 2),
            ],
            false,
        );
        assert_eq!(names(&list), ["other", "chat"]);
    }
}
