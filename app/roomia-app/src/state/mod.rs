//! App state with no GPUI types: the rooms list, the selection and the selected room's details.
//! Reads go through `read`, which the views run on background threads.

pub mod agent_icon;
pub mod approvals;
pub mod auto_driver;
#[cfg(test)]
pub mod blame_cache;
pub mod chair_dock;
pub mod chair_reply;
pub mod chair_x;
pub mod chat;
pub mod chat_activity;
pub mod chat_drafts;
pub mod chat_format;
pub mod closing;
pub mod composer;
pub mod dropdown;
pub mod editor;
pub mod existing;
pub mod finder;
#[cfg(test)]
mod finder_bench;
pub mod frame_stats;
pub mod free_tokens;
pub mod graph_camera;
pub mod graph_density;
pub mod graph_entry;
pub mod graph_filter;
pub mod graph_importance;
pub mod graph_lens;
pub mod graph_map;
pub mod graph_placement;
pub mod graph_prepare;
pub mod graph_shape;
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
pub mod lands;
pub mod last_crash;
pub mod leader;
pub mod leader_chat;
pub mod leader_status;
pub mod line_claims;
pub mod line_input;
pub mod login;
pub mod map_level;
pub mod meeting;
pub mod meeting_catalog;
pub mod memory;
pub mod memory_index;
#[cfg(test)]
mod memory_index_tests;
pub mod memory_read;
pub mod merge;
pub mod new_room;
pub mod note_blocks;
pub mod note_body;
pub mod note_tree;
pub mod open_external;
pub mod panes;
pub mod plan_label;
pub mod plugin_approval;
pub mod plugin_log;
pub mod plugins;
pub mod project;
pub mod project_changes;
pub mod project_ci;
pub mod project_commits;
pub mod project_file;
pub mod project_issues;
pub mod project_pulls;
pub mod project_remote;
pub mod project_repo;
pub mod project_tree;
pub mod quota_refresh;
pub mod read;
pub mod reload;
pub mod room;
pub mod room_actions;
pub mod room_usage;
pub mod rooms;
pub mod scores;
pub mod settings;
pub mod settings_budgets;
pub mod settings_controls;
pub mod settings_models;
pub mod settings_roles;
pub mod settings_view;
pub mod sysload;
pub mod updates;
pub mod usage_screen;
pub mod vault_index;
pub mod vault_index_sync;
pub mod wake;
pub mod wiki_parts;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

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

/// What a room read changed in the details a place shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailsChange {
    /// The read shows what is already shown.
    None,
    /// Only the clock-tick fields moved (job clocks, quota ages): repaint, no reload.
    Tick,
    /// The shown state changed.
    Changed,
}

impl Details {
    /// What to show after a read. A failed read keeps the last good state, with the error.
    pub fn after_read(shown: Option<&Details>, read: Result<RoomDetails, String>) -> Details {
        match (read, shown) {
            (Ok(details), _) => Details::Ready(Box::new(details)),
            (Err(error), Some(Details::Ready(last))) => {
                let mut kept = last.clone();
                kept.load_error = Some(error);
                Details::Ready(kept)
            }
            (Err(error), _) => Details::Failed(error),
        }
    }

    /// Why the latest read failed.
    #[cfg(test)]
    pub fn load_error(&self) -> Option<&str> {
        match self {
            Details::Loading => None,
            Details::Ready(details) => details.load_error.as_deref(),
            Details::Failed(error) => Some(error),
        }
    }

    /// What `new` changes in what is shown. The clock-tick fields of a ready room
    /// (`RoomDetails::same_state`) move on every read; alone they are a `Tick`, which repaints
    /// without the reload a real change brings.
    pub fn change_from(&self, new: &Details) -> DetailsChange {
        match (self, new) {
            (Details::Ready(old), Details::Ready(new)) if old.same_state(new) => {
                if old == new {
                    DetailsChange::None
                } else {
                    DetailsChange::Tick
                }
            }
            _ if self == new => DetailsChange::None,
            _ => DetailsChange::Changed,
        }
    }
}

#[derive(Debug, Default)]
pub struct Shell {
    entries: Option<Result<Vec<RoomEntry>, String>>,
    pub list: RoomList,
    pub show_missing: bool,
    hidden: Vec<String>,
    room_ids: HashMap<PathBuf, String>,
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

    /// The hidden rooms (`sidebar.hidden_rooms`): room ids, or the folder of a room without one.
    pub fn set_hidden(&mut self, hidden: Vec<String>) {
        if self.hidden != hidden {
            self.hidden = hidden;
            self.rebuild();
        }
    }

    pub fn hidden(&self) -> &[String] {
        &self.hidden
    }

    /// The ids of listed rooms, read with the registry, for matching the hidden list.
    pub fn set_room_ids(&mut self, ids: HashMap<PathBuf, String>) -> bool {
        if self.room_ids == ids {
            return false;
        }
        self.room_ids = ids;
        self.rebuild();
        true
    }

    /// One room's id, read when it is hidden, before the next registry read brings all of them.
    pub fn add_room_id(&mut self, room: PathBuf, id: String) {
        if self.room_ids.get(&room) != Some(&id) {
            self.room_ids.insert(room, id);
            self.rebuild();
        }
    }

    /// The key a room is hidden under: its id when known, else its folder.
    pub fn hide_key(&self, room: &Path) -> String {
        self.room_ids
            .get(room)
            .cloned()
            .unwrap_or_else(|| room.to_string_lossy().into_owned())
    }

    pub fn is_hidden(&self, room: &Path) -> bool {
        !self.hidden.is_empty()
            && (self
                .room_ids
                .get(room)
                .is_some_and(|id| self.hidden.contains(id))
                || self.hidden.iter().any(|key| Path::new(key) == room))
    }

    fn rebuild(&mut self) {
        let entries = match &self.entries {
            Some(Ok(entries)) => entries.as_slice(),
            _ => &[],
        };
        // Hidden rooms leave the list only; `entries` keeps them for the close-jobs check.
        let shown: Vec<RoomEntry>;
        let entries = if self.hidden.is_empty() {
            entries
        } else {
            shown = entries
                .iter()
                .filter(|entry| !self.is_hidden(&entry.room))
                .cloned()
                .collect();
            shown.as_slice()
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
            Some(Details::Loading | Details::Failed(_)) => &self.previous_quotas,
            None => &[],
        }
    }

    /// Brings back the last good state of a room selected again, before a failed read is
    /// applied to it, so that the failure does not replace it.
    pub fn recall(&mut self, path: &Path, last: &Details) {
        if self.selected.as_deref() == Some(path)
            && self.details == Some(Details::Loading)
            && matches!(last, Details::Ready(_))
        {
            self.details = Some(last.clone());
            self.previous_quotas = Vec::new();
        }
    }

    /// Applies a room read, keeping the freshest values even when only the clock-tick fields
    /// moved. A read for a room that is no longer selected is dropped. Returns what changed.
    pub fn set_details(
        &mut self,
        path: &Path,
        details: Result<RoomDetails, String>,
    ) -> DetailsChange {
        if self.selected.as_deref() != Some(path) {
            return DetailsChange::None;
        }
        let details = Details::after_read(self.details.as_ref(), details);
        let change = self
            .details
            .as_ref()
            .map_or(DetailsChange::Changed, |old| old.change_from(&details));
        if change == DetailsChange::None {
            return change;
        }
        // A room that cannot be read keeps the account quotas already on screen.
        if matches!(details, Details::Ready(_)) {
            self.previous_quotas = Vec::new();
        }
        self.details = Some(details);
        change
    }
}

/// A temporary folder in the folder the environment gives (`TMPDIR`).
#[cfg(test)]
pub(crate) fn test_temp_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("temporary folder")
}

/// Writes an executable script for a test to run. A shell writes it: had this process opened it
/// for writing, a child that another test's thread forked meanwhile would hold that handle until
/// its own exec, and running the script would fail with "text file busy".
#[cfg(all(test, unix))]
pub(crate) fn write_test_script(path: &std::path::Path, script: &str) {
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
            "sh",
            script,
        ])
        .arg(path)
        .status()
        .expect("/bin/sh runs");
    assert!(status.success(), "could not write {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::{
        room::{Chair, JobLine, JobState, Leader},
        *,
    };

    fn entry(room: &str, exists: bool, live: usize) -> RoomEntry {
        RoomEntry {
            room: room.into(),
            exists,
            temporary: false,
            project: exists.then(|| room.trim_start_matches('/').to_owned()),
            last_event: None,
            live_jobs: live,
            chairs_busy: 0,
            agents: Vec::new(),
            spend_5h: 0,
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
    fn hidden_rooms_leave_the_list_by_id_or_folder_but_stay_in_the_entries() {
        let mut shell = Shell::default();
        shell.set_entries(Ok(vec![
            entry("/a", true, 0),
            entry("/b", true, 1),
            entry("/c", true, 0),
        ]));
        shell.set_room_ids(HashMap::from([(PathBuf::from("/a"), "id-a".to_owned())]));
        assert_eq!(shell.hide_key(Path::new("/a")), "id-a");
        assert_eq!(shell.hide_key(Path::new("/c")), "/c");
        shell.set_hidden(vec!["id-a".into(), "/c".into()]);
        assert!(shell.is_hidden(Path::new("/a")) && shell.is_hidden(Path::new("/c")));
        assert_eq!(shell.list.rows.len(), 1);
        assert_eq!(shell.list.rows[0].path, Path::new("/b"));
        assert_eq!(shell.entries().len(), 3);
        // The id follows a renamed room.
        shell.set_entries(Ok(vec![entry("/a2", true, 0), entry("/b", true, 1)]));
        shell.set_room_ids(HashMap::from([(PathBuf::from("/a2"), "id-a".to_owned())]));
        assert_eq!(shell.list.rows.len(), 1);
        shell.set_hidden(Vec::new());
        assert_eq!(shell.list.rows.len(), 2);
    }

    #[test]
    fn drops_reads_for_a_room_that_is_no_longer_selected() {
        let mut shell = Shell::default();
        shell.select(Path::new("/a"));
        shell.select(Path::new("/b"));
        assert_eq!(shell.selection, 2);
        assert_eq!(
            shell.set_details(Path::new("/a"), Ok(details("/a"))),
            DetailsChange::None
        );
        assert_eq!(shell.details(), Some(&Details::Loading));
        assert_eq!(
            shell.set_details(Path::new("/b"), Ok(details("/b"))),
            DetailsChange::Changed
        );
        assert_eq!(
            shell.set_details(Path::new("/b"), Ok(details("/b"))),
            DetailsChange::None
        );
        assert_eq!(
            shell.set_details(Path::new("/b"), Err("folder is gone".into())),
            DetailsChange::Changed
        );
        let mut kept = details("/b");
        kept.load_error = Some("folder is gone".into());
        assert_eq!(shell.details(), Some(&Details::Ready(Box::new(kept))));
    }

    #[test]
    fn a_failed_read_shows_the_error_and_keeps_the_last_good_state() {
        let mut shell = Shell::default();
        let path = Path::new("/a");
        let error = || Err("reading /a/room.toml: unknown setting merge.new".to_owned());
        let shown_error = |shell: &Shell| shell.details().and_then(Details::load_error).is_some();

        // Never read: only the error.
        shell.select(path);
        assert_eq!(shell.set_details(path, error()), DetailsChange::Changed);
        assert!(matches!(shell.details(), Some(Details::Failed(_))));
        assert_eq!(shell.set_details(path, error()), DetailsChange::None);

        // Read, then failing: the details stay, with the error, until a read succeeds.
        shell.set_details(path, Ok(details("/a")));
        assert!(!shown_error(&shell));
        assert_eq!(shell.set_details(path, error()), DetailsChange::Changed);
        assert!(matches!(shell.details(), Some(Details::Ready(_))));
        assert!(shown_error(&shell));
        assert_eq!(shell.set_details(path, error()), DetailsChange::None);
        assert_eq!(
            shell.set_details(path, Ok(details("/a"))),
            DetailsChange::Changed
        );
        assert!(!shown_error(&shell));

        // Selected again: the state kept for the room survives the failure.
        let last = shell.details().unwrap().clone();
        shell.select(Path::new("/b"));
        shell.select(path);
        shell.recall(path, &last);
        shell.set_details(path, error());
        assert!(matches!(shell.details(), Some(Details::Ready(_))));
        assert!(shown_error(&shell));
    }

    #[test]
    fn keeps_account_quotas_visible_until_the_new_room_snapshot_arrives() {
        let mut shell = Shell::default();
        let first = Path::new("/a");
        let next = Path::new("/b");
        let latest = Path::new("/c");
        let mut room = details("/a");
        let row = QuotaRow {
            account_id: "codex".into(),
            detail: None,
            account: "work".into(),
            program: "copilot".into(),
            status: room::QuotaStatus::Error("Quota cache unavailable".into()),
        };
        room.quotas.push(row.clone());

        assert!(shell.quotas().is_empty());
        shell.select(first);
        assert!(shell.quotas().is_empty());
        assert_eq!(shell.set_details(first, Ok(room)), DetailsChange::Changed);
        assert_eq!(shell.quotas(), std::slice::from_ref(&row));

        shell.select(next);
        shell.select(latest);
        assert_eq!(
            shell.set_details(next, Ok(details("/b"))),
            DetailsChange::None
        );
        assert_eq!(shell.quotas(), std::slice::from_ref(&row));
        assert_eq!(
            shell.set_details(latest, Ok(details("/c"))),
            DetailsChange::Changed
        );
        assert!(shell.quotas().is_empty());
    }

    /// Issue 224: a read whose only differences are the clock-tick fields (a job's elapsed
    /// seconds, the quota ages) stores the fresh values but reports a `Tick`, not a reload.
    #[test]
    fn clock_ticks_repaint_without_a_reload() {
        let mut shell = Shell::default();
        shell.select(Path::new("/a"));
        let mut shown = details("/a");
        let line = JobLine {
            id: "j1".into(),
            chair: Some(1),
            agent: "codex".into(),
            program: "codex".into(),
            model: None,
            effort: None,
            role: None,
            state: JobState::Working,
            task: "t".into(),
            title: "t".into(),
            folder: "/work".into(),
            elapsed_seconds: 60,
            estimate_minutes: None,
            progress: None,
            finished: None,
            chair_freed: false,
            phase: None,
            conversation: None,
        };
        shown.chairs.push(Chair {
            number: 1,
            job: Some(line.clone()),
        });
        shown.jobs.push(line);
        shown.quota_age_seconds = Some(30);
        let first = shown.clone();
        assert_eq!(
            shell.set_details(Path::new("/a"), Ok(first.clone())),
            DetailsChange::Changed
        );

        // Five seconds later the same room reads again: the clock moved, nothing else did.
        let mut ticked = shown;
        ticked.jobs[0].elapsed_seconds += 5;
        ticked.chairs[0].job.as_mut().unwrap().elapsed_seconds += 5;
        ticked.quota_age_seconds = Some(35);
        assert_ne!(ticked, first);
        assert!(ticked.same_state(&first));
        assert_eq!(
            shell.set_details(Path::new("/a"), Ok(ticked)),
            DetailsChange::Tick
        );
        // The stored details carry the fresh clock for the repaint.
        let stored = match shell.details() {
            Some(Details::Ready(stored)) => stored.as_ref().clone(),
            _ => panic!("expected ready details"),
        };
        assert_eq!(stored.jobs[0].elapsed_seconds, 65);
        assert_eq!(
            shell.set_details(Path::new("/a"), Ok(stored.clone())),
            DetailsChange::None
        );

        // A real change is still a reload.
        let mut changed = stored;
        changed.unread = 1;
        assert_eq!(
            shell.set_details(Path::new("/a"), Ok(changed)),
            DetailsChange::Changed
        );
    }
}
