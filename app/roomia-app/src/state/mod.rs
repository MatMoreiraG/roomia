//! App state with no GPUI types: the rooms list, the selection and the selected room's details.
//! Reads go through `read`, which the views run on background threads.

pub mod agent_icon;
pub mod approvals;
pub mod auto_driver;
pub mod blame_cache;
pub mod chair_x;
pub mod closing;
pub mod dropdown;
pub mod editor;
pub mod existing;
pub mod frame_stats;
pub mod free_tokens;
pub mod graph_density;
pub mod graph_entry;
pub mod graph_filter;
pub mod graph_importance;
pub mod graph_lens;
pub mod graph_map;
pub mod graph_prepare;
pub mod graph_sim;
pub mod hardware;
pub mod hardware_auto;
pub mod hardware_auto_store;
pub mod highlight;
#[cfg(test)]
mod highlight_tests;
pub mod icon_style;
pub mod job_read;
pub mod jobs;
pub mod leader;
pub mod leader_status;
pub mod line_input;
pub mod login;
pub mod map_level;
pub mod memory;
pub mod memory_index;
#[cfg(test)]
mod memory_index_tests;
pub mod memory_read;
pub mod merge;
pub mod model_menu;
pub mod new_room;
pub mod note_blocks;
pub mod note_body;
pub mod note_tree;
pub mod open_external;
pub mod panes;
pub mod plan_label;
pub mod project;
pub mod project_file;
pub mod project_tree;
pub mod quota_refresh;
pub mod read;
pub mod room;
pub mod room_usage;
pub mod rooms;
pub mod settings;
pub mod settings_view;
pub mod sysload;
pub mod updates;
pub mod vault_index;
pub mod vault_index_sync;

use std::path::{Path, PathBuf};

use roomia_core::view::RoomEntry;

use self::{
    room::{QuotaRow, RoomDetails},
    rooms::RoomList,
};

#[derive(Clone, Debug, PartialEq)]
pub enum Details {
    /// The first read for the selected room has not finished.
    Loading,
    Ready(Box<RoomDetails>),
    Failed(String),
}

#[derive(Debug, Default)]
pub struct Shell {
    entries: Option<Result<Vec<RoomEntry>, String>>,
    pub list: RoomList,
    pub show_missing: bool,
    selected: Option<PathBuf>,
    /// Counts selections, so each one can start its own animation.
    pub selection: u64,
    details: Option<Details>,
    /// Keep the displayed account quotas while a newly selected room loads.
    previous_quotas: Vec<QuotaRow>,
}

impl Shell {
    /// Applies a new registry read. Returns whether anything shown changed.
    pub fn set_entries(&mut self, entries: Result<Vec<RoomEntry>, String>) -> bool {
        if self.entries.as_ref() == Some(&entries) {
            return false;
        }
        self.entries = Some(entries);
        self.rebuild();
        true
    }

    pub fn index_error(&self) -> Option<&str> {
        match &self.entries {
            Some(Err(error)) => Some(error),
            _ => None,
        }
    }

    /// The last registry read, empty when it failed or has not finished.
    pub fn entries(&self) -> &[RoomEntry] {
        match &self.entries {
            Some(Ok(entries)) => entries,
            _ => &[],
        }
    }

    /// The first registry read has finished.
    pub fn index_loaded(&self) -> bool {
        self.entries.is_some()
    }

    pub fn toggle_missing(&mut self) {
        self.set_show_missing(!self.show_missing);
    }

    pub fn set_show_missing(&mut self, show: bool) {
        self.show_missing = show;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        let entries = match &self.entries {
            Some(Ok(entries)) => entries.as_slice(),
            _ => &[],
        };
        self.list = RoomList::build(entries, self.show_missing);
    }

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    /// Selects a room. Returns false when it was already selected.
    pub fn select(&mut self, path: &Path) -> bool {
        if self.selected.as_deref() == Some(path) {
            return false;
        }
        self.selected = Some(path.to_owned());
        self.selection += 1;
        if let Some(Details::Ready(details)) = self.details.replace(Details::Loading) {
            self.previous_quotas = details.quotas;
        }
        true
    }

    pub fn details(&self) -> Option<&Details> {
        self.details.as_ref()
    }

    pub fn quota_age_seconds(&self) -> Option<i64> {
        match self.details() {
            Some(Details::Ready(details)) => details.quota_age_seconds,
            _ => None,
        }
    }

    pub fn quotas(&self) -> &[QuotaRow] {
        match self.details() {
            Some(Details::Ready(details)) => &details.quotas,
            Some(Details::Loading) => &self.previous_quotas,
            _ => &[],
        }
    }

    /// Applies a room read. A read for a room that is no longer selected is dropped. Returns
    /// whether anything shown changed.
    pub fn set_details(&mut self, path: &Path, details: Result<RoomDetails, String>) -> bool {
        if self.selected.as_deref() != Some(path) {
            return false;
        }
        let details = match details {
            Ok(details) => Details::Ready(Box::new(details)),
            Err(error) => Details::Failed(error),
        };
        if self.details.as_ref() == Some(&details) {
            return false;
        }
        self.previous_quotas = Vec::new();
        self.details = Some(details);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{room::Leader, *};

    fn entry(room: &str, exists: bool, live: usize) -> RoomEntry {
        RoomEntry {
            room: room.into(),
            exists,
            temporary: false,
            project: exists.then(|| room.trim_start_matches('/').to_owned()),
            last_event: None,
            live_jobs: live,
            chairs_busy: 0,
            leaders: Vec::new(),
        }
    }

    fn details(room: &str) -> RoomDetails {
        RoomDetails::new(
            room.into(),
            "n".into(),
            room.into(),
            false,
            None,
            Leader::None,
            0,
            &[],
            &[],
            chrono::Utc::now(),
        )
    }

    #[test]
    fn reports_changes_only_and_keeps_the_selection_across_reads() {
        let mut shell = Shell::default();
        assert!(!shell.index_loaded());
        assert!(shell.set_entries(Ok(vec![entry("/a", true, 0), entry("/gone", false, 0)])));
        assert!(!shell.set_entries(Ok(vec![entry("/a", true, 0), entry("/gone", false, 0)])));
        assert_eq!(shell.list.rows.len(), 1);
        assert_eq!(shell.list.missing, 1);

        assert!(shell.select(Path::new("/a")));
        assert!(!shell.select(Path::new("/a")));
        assert_eq!(shell.selection, 1);
        assert_eq!(shell.details(), Some(&Details::Loading));

        assert!(shell.set_entries(Ok(vec![entry("/a", true, 2)])));
        assert_eq!(shell.selected(), Some(Path::new("/a")));
        assert!(shell.list.rows[0].running);

        shell.toggle_missing();
        assert!(shell.show_missing);
        assert!(shell.set_entries(Err("registry unreadable".into())));
        assert_eq!(shell.index_error(), Some("registry unreadable"));
        assert!(shell.list.rows.is_empty());
    }

    #[test]
    fn drops_reads_for_a_room_that_is_no_longer_selected() {
        let mut shell = Shell::default();
        shell.select(Path::new("/a"));
        shell.select(Path::new("/b"));
        assert_eq!(shell.selection, 2);
        assert!(!shell.set_details(Path::new("/a"), Ok(details("/a"))));
        assert_eq!(shell.details(), Some(&Details::Loading));
        assert!(shell.set_details(Path::new("/b"), Ok(details("/b"))));
        assert!(!shell.set_details(Path::new("/b"), Ok(details("/b"))));
        assert!(shell.set_details(Path::new("/b"), Err("folder is gone".into())));
        assert_eq!(
            shell.details(),
            Some(&Details::Failed("folder is gone".into()))
        );
    }

    #[test]
    fn keeps_account_quotas_visible_until_the_new_room_snapshot_arrives() {
        let mut shell = Shell::default();
        let first = Path::new("/a");
        let next = Path::new("/b");
        let latest = Path::new("/c");
        let mut room = details("/a");
        let row = QuotaRow {
            account: "work".into(),
            program: "copilot".into(),
            status: room::QuotaStatus::Error("Quota cache unavailable".into()),
        };
        room.quotas.push(row.clone());

        assert!(shell.quotas().is_empty());
        shell.select(first);
        assert!(shell.quotas().is_empty());
        assert!(shell.set_details(first, Ok(room)));
        assert_eq!(shell.quotas(), std::slice::from_ref(&row));

        shell.select(next);
        shell.select(latest);
        assert!(!shell.set_details(next, Ok(details("/b"))));
        assert_eq!(shell.quotas(), std::slice::from_ref(&row));
        assert!(shell.set_details(latest, Ok(details("/c"))));
        assert!(shell.quotas().is_empty());
    }
}
