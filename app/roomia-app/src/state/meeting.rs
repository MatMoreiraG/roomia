//! Pure state for the Planning tab: room slot selection, setup drafts, archive navigation and
//! stale-refresh protection, built on [`roomia_core::meeting`]. No GPUI types and no I/O.
//!
//! **Stale-refresh protection:** each workspace room switch, refresh start or local write bumps a
//! monotonic `generation` counter. A refresh result carrying another room path or an older
//! generation is dropped without mutating state. A failed refresh keeps the last good [`Rooms`]
//! snapshot alongside the error, and a record that turns unreadable keeps its last good copy.

#![allow(dead_code)]

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use roomia_core::meeting::{
    Approval, Guest, Limits, MAX_GUESTS, Meeting, Seat, Setup, Status,
    slots::{Rooms, Slot},
};

use super::line_input::LineInput;

/// Maximum number of navigation entries kept in back/forward history.
const MAX_HISTORY: usize = 32;

/// Identifies one in-flight snapshot read of a workspace room's Planning state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshToken {
    pub room: PathBuf,
    pub generation: u64,
}

/// Result of applying a background [`Rooms`] refresh to [`PlanningTab`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// The snapshot matched the current room and generation and was applied.
    Applied,
    /// The read matched the current room and generation and failed; the previous snapshot was kept.
    Failed,
    /// The read belonged to another room or an outdated generation and was dropped.
    Stale,
}

/// A record listed apart from the meetings because it could not be read in full.
#[derive(Debug, PartialEq, Eq)]
pub struct DamagedRecord {
    /// The file name of the record.
    pub name: String,
    /// The parts that were unreadable; empty when nothing of the file could be read.
    pub problems: Vec<String>,
}

/// What is currently selected inside the Planning tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Selection {
    /// The room list ("All rooms"): active slots, empty slots and recent records.
    #[default]
    Overview,
    /// A configured meeting room slot by name (e.g. `"Atlas"`).
    Slot(String),
    /// A running meeting in [`Rooms::overflow`] by meeting ID.
    Overflow(String),
    /// A concluded or archived meeting in [`Rooms::recent`] by meeting ID.
    Archive(String),
}

/// Filter applied to the archive ("Recent minutes") list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveFilter {
    #[default]
    All,
    Concluded,
    Archived,
    /// Concluded meetings that ended incomplete and whose plan is not approved.
    Resumable,
}

/// Which section of a concluded or archived meeting is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveSection {
    #[default]
    Minutes,
    Plan,
    Transcript,
}

/// Reasons a [`SetupDraft`] cannot start yet, matching [`Meeting::start`] preconditions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartBlocker {
    MissingTopic,
    MissingLeader,
    NoGuests,
    TooManyGuests,
    BlankGuestRole(u8),
    InvalidLimits,
}

/// Editable setup form state for one empty meeting room slot.
#[derive(Clone, Debug, PartialEq)]
pub struct SetupDraft {
    pub slot: String,
    /// Backed by a persisted `Draft` or `Proposed` meeting on disk, if saved.
    pub meeting_id: Option<String>,
    pub status: Option<Status>,
    pub title: String,
    pub topic: String,
    pub leader: Option<Seat>,
    pub leader_chooses: bool,
    pub include_person: bool,
    pub guests: Vec<Guest>,
    pub limits: Limits,
    /// Guest seat whose Instructions panel is open, if any.
    pub editing_instructions: Option<u8>,
    /// Whether a "Let leader choose" proposal request is in flight.
    pub proposal_pending: bool,
    /// True when the user has local edits not yet saved to disk.
    pub dirty: bool,
    /// Whether the starting guests were added, so that removed ones do not come back.
    pub seeded: bool,
}

impl SetupDraft {
    pub fn new(slot: impl Into<String>, leader: Option<Seat>) -> Self {
        Self {
            slot: slot.into(),
            meeting_id: None,
            status: None,
            title: String::new(),
            topic: String::new(),
            leader,
            leader_chooses: false,
            include_person: true,
            guests: Vec::new(),
            limits: Limits::default(),
            editing_instructions: None,
            proposal_pending: false,
            dirty: false,
            seeded: false,
        }
    }

    /// Seeds a draft from a persisted `Draft` or `Proposed` meeting.
    pub fn from_meeting(slot: impl Into<String>, meeting: &Meeting) -> Self {
        let setup = meeting.setup();
        Self {
            slot: slot.into(),
            meeting_id: Some(meeting.id().to_owned()),
            status: Some(meeting.status()),
            title: meeting.title().to_owned(),
            topic: meeting.topic().to_owned(),
            leader: meeting.leader().cloned(),
            leader_chooses: setup.leader_chooses,
            include_person: setup.include_person,
            guests: setup.guests.clone(),
            limits: setup.limits,
            editing_instructions: None,
            proposal_pending: false,
            dirty: false,
            seeded: false,
        }
    }

    /// Converts the draft into the core [`Setup`] struct for persistence.
    pub fn to_setup(&self) -> Setup {
        Setup {
            leader_chooses: self.leader_chooses,
            include_person: self.include_person,
            guests: self.guests.clone(),
            limits: self.limits,
        }
    }

    pub fn set_title(&mut self, title: impl Into<String>) {
        let title = title.into();
        if self.title != title {
            self.title = title;
            self.dirty = true;
        }
    }

    pub fn set_topic(&mut self, topic: impl Into<String>) {
        let topic = topic.into();
        if self.topic != topic {
            self.topic = topic;
            self.dirty = true;
        }
    }

    pub fn set_leader(&mut self, leader: Option<Seat>) {
        if self.leader != leader {
            self.leader = leader;
            self.dirty = true;
        }
    }

    pub fn set_leader_chooses(&mut self, value: bool) {
        if self.leader_chooses != value {
            self.leader_chooses = value;
            self.dirty = true;
        }
    }

    pub fn set_include_person(&mut self, value: bool) {
        if self.include_person != value {
            self.include_person = value;
            self.dirty = true;
        }
    }

    pub fn set_limits(&mut self, limits: Limits) {
        if self.limits != limits {
            self.limits = limits;
            self.dirty = true;
        }
    }

    /// Adds a read-only guest (`can_edit = false`) in the lowest unused 1-based seat, up to
    /// [`MAX_GUESTS`]. Returns the assigned seat number, or `None` when full.
    pub fn add_guest(
        &mut self,
        runs_on: Seat,
        role: impl Into<String>,
        instructions: impl Into<String>,
    ) -> Option<u8> {
        if self.guests.len() >= MAX_GUESTS {
            return None;
        }
        let seat = (1..=u8::MAX).find(|&n| self.guests.iter().all(|g| g.seat != n))?;
        self.guests.push(Guest {
            seat,
            runs_on,
            role: role.into(),
            instructions: instructions.into(),
            can_edit: false,
        });
        self.dirty = true;
        Some(seat)
    }

    /// Removes the guest in `seat`. Closes the instructions panel if it was open for that guest.
    pub fn remove_guest(&mut self, seat: u8) -> bool {
        let before = self.guests.len();
        self.guests.retain(|guest| guest.seat != seat);
        if self.guests.len() == before {
            return false;
        }
        if self.editing_instructions == Some(seat) {
            self.editing_instructions = None;
        }
        self.dirty = true;
        true
    }

    pub fn guest(&self, seat: u8) -> Option<&Guest> {
        self.guests.iter().find(|guest| guest.seat == seat)
    }

    /// Updates a guest's account, model and effort.
    pub fn set_guest_runs_on(&mut self, seat: u8, runs_on: Seat) -> bool {
        let Some(guest) = self.guests.iter_mut().find(|guest| guest.seat == seat) else {
            return false;
        };
        if guest.runs_on != runs_on {
            guest.runs_on = runs_on;
            self.dirty = true;
        }
        true
    }

    /// Updates a guest's role name, instructions and edit permission.
    pub fn set_guest_instructions(
        &mut self,
        seat: u8,
        role: impl Into<String>,
        instructions: impl Into<String>,
        can_edit: bool,
    ) -> bool {
        let Some(guest) = self.guests.iter_mut().find(|guest| guest.seat == seat) else {
            return false;
        };
        let role = role.into();
        let instructions = instructions.into();
        if guest.role != role || guest.instructions != instructions || guest.can_edit != can_edit {
            guest.role = role;
            guest.instructions = instructions;
            guest.can_edit = can_edit;
            self.dirty = true;
        }
        true
    }

    pub fn open_instructions(&mut self, seat: u8) -> bool {
        if self.guest(seat).is_none() {
            return false;
        }
        self.editing_instructions = Some(seat);
        true
    }

    pub fn close_instructions(&mut self) {
        self.editing_instructions = None;
    }

    pub fn begin_proposal(&mut self) {
        self.proposal_pending = true;
    }

    pub fn cancel_proposal(&mut self) {
        self.proposal_pending = false;
    }

    /// Applies a leader-proposed guest list when it matches this draft's `meeting_id` (or when
    /// the draft has no `meeting_id` yet). Returns `false` if the proposal targets another draft.
    pub fn apply_proposal(&mut self, meeting_id: &str, guests: Vec<Guest>) -> bool {
        if self
            .meeting_id
            .as_deref()
            .is_some_and(|current| current != meeting_id)
        {
            return false;
        }
        if guests.len() > MAX_GUESTS {
            return false;
        }
        self.meeting_id = Some(meeting_id.to_owned());
        self.status = Some(Status::Proposed);
        self.guests = guests;
        self.proposal_pending = false;
        self.dirty = false;
        if let Some(seat) = self.editing_instructions
            && self.guest(seat).is_none()
        {
            self.editing_instructions = None;
        }
        true
    }

    /// Records that this draft was persisted as `meeting`.
    pub fn mark_saved(&mut self, meeting: &Meeting) {
        self.meeting_id = Some(meeting.id().to_owned());
        self.status = Some(meeting.status());
        self.dirty = false;
    }

    /// Resets the draft to a clean empty form for the same slot.
    pub fn reset(&mut self, leader: Option<Seat>) {
        let slot = std::mem::take(&mut self.slot);
        *self = Self::new(slot, leader);
    }

    /// Lists every precondition preventing [`Meeting::start`].
    pub fn start_blockers(&self) -> Vec<StartBlocker> {
        let mut blockers = Vec::new();
        if self.topic.trim().is_empty() {
            blockers.push(StartBlocker::MissingTopic);
        }
        if self.leader.is_none() {
            blockers.push(StartBlocker::MissingLeader);
        }
        if self.guests.is_empty() {
            blockers.push(StartBlocker::NoGuests);
        } else if self.guests.len() > MAX_GUESTS {
            blockers.push(StartBlocker::TooManyGuests);
        }
        for guest in &self.guests {
            if guest.role.trim().is_empty() {
                blockers.push(StartBlocker::BlankGuestRole(guest.seat));
            }
        }
        if self.limits.rounds == Some(0) || self.limits.minutes == Some(0) {
            blockers.push(StartBlocker::InvalidLimits);
        }
        blockers
    }

    pub fn can_start(&self) -> bool {
        self.start_blockers().is_empty()
    }
}

/// Resolved view for the Planning tab's main content pane.
#[derive(Debug)]
pub enum ActiveView<'a> {
    /// The room list: active rooms, empty slots and recent minutes.
    Overview,
    /// A running meeting in a configured slot or in overflow.
    Live {
        slot: Option<&'a str>,
        meeting: &'a Meeting,
    },
    /// An empty configured slot with its editable setup draft.
    Setup {
        slot: &'a str,
        draft: &'a SetupDraft,
        persisted: Option<&'a Meeting>,
    },
    /// A concluded or archived meeting from [`Rooms::recent`].
    Archive {
        meeting: &'a Meeting,
        section: ArchiveSection,
    },
}

/// A Start or Resume, named by what it acts on, never by the view that asked for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Operation {
    /// Starting a meeting; one at a time per workspace room.
    Start(PathBuf),
    /// Resuming one concluded meeting.
    Resume(PathBuf, String),
}

impl Operation {
    fn room(&self) -> &Path {
        match self {
            Self::Start(room) | Self::Resume(room, _) => room,
        }
    }
}

/// The Starts and Resumes in flight and the failures of the finished ones. Leaving Planning
/// keeps what is in flight.
#[derive(Debug, Default)]
pub struct Operations {
    pending: HashSet<Operation>,
    errors: HashMap<Operation, String>,
}

impl Operations {
    /// Marks `operation` as in flight and drops its last failure. Returns `false` when it
    /// already is, so the caller must not run it twice.
    pub fn begin(&mut self, operation: &Operation) -> bool {
        if !self.pending.insert(operation.clone()) {
            return false;
        }
        self.errors.remove(operation);
        true
    }

    pub fn finish(&mut self, operation: &Operation, result: Result<(), String>) {
        self.pending.remove(operation);
        if let Err(error) = result {
            self.errors.insert(operation.clone(), error);
        }
    }

    pub fn is_pending(&self, operation: &Operation) -> bool {
        self.pending.contains(operation)
    }

    pub fn error(&self, operation: &Operation) -> Option<&str> {
        self.errors.get(operation).map(String::as_str)
    }

    pub fn dismiss_error(&mut self, operation: &Operation) {
        self.errors.remove(operation);
    }

    /// Drops the failures of `room`, leaving what is in flight.
    pub fn dismiss_errors(&mut self, room: &Path) {
        self.errors.retain(|operation, _| operation.room() != room);
    }
}

/// Where the person's last answer to a meeting's plan stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanAnswer {
    /// The approval (`approve`) or rejection is being saved.
    Saving { approve: bool },
    /// It was not recorded, for this reason.
    Failed(String),
}

/// The plan answers in flight and the failed ones, by workspace room and meeting ID. An answer
/// only records what the person decided; it starts no job.
#[derive(Debug, Default)]
pub struct PlanAnswers(HashMap<(PathBuf, String), PlanAnswer>);

impl PlanAnswers {
    /// Marks an answer as in flight and drops the last failure. Returns `false` when one already
    /// is, so a plan is never approved and rejected at once.
    pub fn begin(&mut self, room: &Path, id: &str, approve: bool) -> bool {
        if matches!(self.get(room, id), Some(PlanAnswer::Saving { .. })) {
            return false;
        }
        self.0.insert(
            (room.to_owned(), id.to_owned()),
            PlanAnswer::Saving { approve },
        );
        true
    }

    pub fn finish(&mut self, room: &Path, id: &str, result: Result<(), String>) {
        let key = (room.to_owned(), id.to_owned());
        match result {
            Ok(()) => {
                self.0.remove(&key);
            }
            Err(error) => {
                self.0.insert(key, PlanAnswer::Failed(error));
            }
        }
    }

    pub fn get(&self, room: &Path, id: &str) -> Option<&PlanAnswer> {
        self.0.get(&(room.to_owned(), id.to_owned()))
    }
}

/// Why a meeting room could not be added or renamed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomNameError {
    Empty,
    Duplicate,
    Occupied(String),
    Missing(String),
    /// The room list or a meeting record cannot be read, so occupancy is unknown.
    Unreadable,
    /// A meeting is being started or proposed for the room.
    Busy,
    /// Saving failed with this message.
    Failed(String),
}

/// The meeting room name being typed in the rail.
#[derive(Debug)]
pub struct RoomEdit {
    /// The room being renamed, or `None` when adding one.
    pub target: Option<String>,
    pub input: LineInput,
    pub error: Option<RoomNameError>,
    pub saving: bool,
}

/// The ordered room names after adding `name`, or renaming `target` to it. `None` when nothing
/// changes.
pub fn edited_room_names(
    rooms: &Rooms,
    target: Option<&str>,
    name: &str,
) -> Result<Option<Vec<String>>, RoomNameError> {
    if !rooms.unreadable.is_empty() || rooms.slots.is_empty() {
        return Err(RoomNameError::Unreadable);
    }
    let name = name.trim();
    let mut names: Vec<String> = rooms.slots.iter().map(|slot| slot.name.clone()).collect();
    let index = match target {
        Some(target) => {
            let Some(index) = names.iter().position(|other| other == target) else {
                return Err(RoomNameError::Missing(target.to_owned()));
            };
            if rooms.slots[index].active.is_some() {
                return Err(RoomNameError::Occupied(target.to_owned()));
            }
            Some(index)
        }
        None => None,
    };
    if name.is_empty() {
        return Err(RoomNameError::Empty);
    }
    if target == Some(name) {
        return Ok(None);
    }
    if names.iter().any(|other| other == name) {
        return Err(RoomNameError::Duplicate);
    }
    match index {
        Some(index) => names[index] = name.to_owned(),
        None => names.push(name.to_owned()),
    }
    Ok(Some(names))
}

/// Pure state of the Planning tab for one workspace room.
#[derive(Debug, Default)]
pub struct PlanningTab {
    room: Option<PathBuf>,
    default_leader: Option<Seat>,
    generation: u64,
    loaded: bool,
    loading: bool,
    load_error: Option<String>,
    /// A problem left by a local write, kept until the next one or the next entry.
    room_warning: Option<String>,
    /// Bumped when an applied refresh changes what there is to show.
    revision: u64,
    rooms: Rooms,
    selection: Selection,
    drafts: HashMap<String, SetupDraft>,
    archive_filter: ArchiveFilter,
    archive_query: String,
    archive_section: ArchiveSection,
    back_stack: Vec<Selection>,
    forward_stack: Vec<Selection>,
    room_edit: Option<RoomEdit>,
}

impl PlanningTab {
    pub fn new() -> Self {
        Self::default()
    }

    // ---- workspace room binding & stale-refresh protection ----

    pub fn room(&self) -> Option<&Path> {
        self.room.as_deref()
    }

    /// Binds the tab to a workspace room. Returns `false` when already bound to `room`.
    /// Switching rooms invalidates in-flight refreshes and resets selection, drafts and history.
    pub fn set_room(&mut self, room: PathBuf) -> bool {
        if self.room.as_deref() == Some(room.as_path()) {
            return false;
        }
        self.room = Some(room);
        self.generation = self.generation.wrapping_add(1);
        self.loaded = false;
        self.loading = false;
        self.load_error = None;
        self.room_warning = None;
        self.rooms = Rooms::default();
        self.selection = Selection::Overview;
        self.drafts.clear();
        self.archive_filter = ArchiveFilter::All;
        self.archive_query.clear();
        self.archive_section = ArchiveSection::Minutes;
        self.back_stack.clear();
        self.forward_stack.clear();
        self.room_edit = None;
        true
    }

    pub fn default_leader(&self) -> Option<&Seat> {
        self.default_leader.as_ref()
    }

    pub fn set_default_leader(&mut self, leader: Option<Seat>) {
        self.default_leader = leader;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Whether nothing has been read yet and no read has failed.
    pub fn is_first_load(&self) -> bool {
        !self.loaded && self.load_error.is_none()
    }

    pub fn room_warning(&self) -> Option<&str> {
        self.room_warning.as_deref()
    }

    pub fn set_room_warning(&mut self, warning: String) {
        self.room_warning = Some(warning);
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Starts a periodic refresh, unless one is still being read: a newer generation would drop
    /// it, so a slow read would never be applied.
    pub fn begin_poll(&mut self) -> Option<RefreshToken> {
        if self.loading {
            return None;
        }
        self.begin_refresh()
    }

    /// Starts a new refresh and returns the token the background task must pass back to
    /// [`Self::apply_refresh`]. Returns `None` when no workspace room is bound.
    pub fn begin_refresh(&mut self) -> Option<RefreshToken> {
        let room = self.room.clone()?;
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        Some(RefreshToken {
            room,
            generation: self.generation,
        })
    }

    /// Invalidates any in-flight refresh without starting a new one (e.g. before a local write).
    pub fn invalidate_refresh(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.loading = false;
    }

    /// Applies the result of a background [`Rooms::load`], dropping stale responses that belong to
    /// another room or an earlier generation.
    pub fn apply_refresh(
        &mut self,
        token: RefreshToken,
        result: Result<Rooms, String>,
    ) -> RefreshOutcome {
        if self.room.as_deref() != Some(token.room.as_path()) || token.generation != self.generation
        {
            return RefreshOutcome::Stale;
        }
        self.loading = false;
        match result {
            Ok(mut rooms) => {
                keep_unreadable_records(&self.rooms, &mut rooms);
                if !self.loaded || self.load_error.is_some() || !same_rooms(&self.rooms, &rooms) {
                    self.revision = self.revision.wrapping_add(1);
                }
                let watched = match self.active_view() {
                    ActiveView::Live { meeting, .. } => Some(meeting.id().to_owned()),
                    _ => None,
                };
                self.rooms = rooms;
                self.loaded = true;
                self.load_error = None;
                self.reconcile_after_refresh();
                // A watched meeting that ended is followed to its minutes.
                if let Some(id) = watched
                    && self.rooms.recent.iter().any(|meeting| meeting.id() == id)
                {
                    self.selection = Selection::Archive(id);
                    self.archive_section = ArchiveSection::Minutes;
                }
                RefreshOutcome::Applied
            }
            Err(error) => {
                if self.load_error.as_ref() != Some(&error) {
                    self.revision = self.revision.wrapping_add(1);
                }
                self.load_error = Some(error);
                RefreshOutcome::Failed
            }
        }
    }

    // ---- snapshot reads ----

    pub fn rooms(&self) -> &Rooms {
        &self.rooms
    }

    pub fn slots(&self) -> &[Slot] {
        &self.rooms.slots
    }

    pub fn active_slot_count(&self) -> usize {
        self.rooms
            .slots
            .iter()
            .filter(|slot| slot.active.is_some())
            .count()
    }

    pub fn available_slot_count(&self) -> usize {
        self.rooms
            .slots
            .iter()
            .filter(|slot| slot.active.is_none())
            .count()
    }

    pub fn overflow(&self) -> &[Meeting] {
        &self.rooms.overflow
    }

    pub fn recent(&self) -> &[Meeting] {
        &self.rooms.recent
    }

    pub fn drafts_on_disk(&self) -> &[Meeting] {
        &self.rooms.drafts
    }

    /// Whether the room config, any meeting file, or any loaded meeting reported unreadable data.
    pub fn has_damage(&self) -> bool {
        !self.rooms.unreadable.is_empty()
            || !self.rooms.damage.is_empty()
            || self
                .rooms
                .slots
                .iter()
                .filter_map(|slot| slot.active.as_ref())
                .chain(self.rooms.overflow.iter())
                .chain(self.rooms.drafts.iter())
                .chain(self.rooms.recent.iter())
                .any(|meeting| !meeting.damage().is_empty())
    }

    /// The unreadable files, then the room list and meetings that were read only in part.
    pub fn damaged_records(&self) -> Vec<DamagedRecord> {
        let rooms = &self.rooms;
        let mut records: Vec<DamagedRecord> = rooms
            .unreadable
            .iter()
            .map(|path| DamagedRecord {
                name: path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                problems: Vec::new(),
            })
            .collect();
        if !rooms.damage.is_empty() {
            records.push(DamagedRecord {
                name: "rooms.config.json".into(),
                problems: rooms.damage.clone(),
            });
        }
        let meetings = rooms
            .slots
            .iter()
            .filter_map(|slot| slot.active.as_ref())
            .chain(&rooms.overflow)
            .chain(&rooms.drafts)
            .chain(&rooms.recent);
        records.extend(
            meetings
                .filter(|meeting| !meeting.damage().is_empty())
                .map(|meeting| DamagedRecord {
                    name: format!("{}.json", meeting.id()),
                    problems: meeting.damage().to_vec(),
                }),
        );
        records
    }

    // ---- adding and renaming rooms ----

    /// Whether the room list can be changed: it and every meeting record were read.
    pub fn can_configure_rooms(&self) -> bool {
        self.loaded && self.rooms.unreadable.is_empty() && !self.rooms.slots.is_empty()
    }

    pub fn room_edit(&self) -> Option<&RoomEdit> {
        self.room_edit.as_ref()
    }

    /// Opens the name field to add a room (`None`) or rename an idle one.
    pub fn begin_room_edit(&mut self, target: Option<&str>) -> bool {
        let idle = target.is_none_or(|target| {
            self.rooms
                .slots
                .iter()
                .any(|slot| slot.name == target && slot.active.is_none())
        });
        if !idle
            || !self.can_configure_rooms()
            || self.room_edit.as_ref().is_some_and(|edit| edit.saving)
        {
            return false;
        }
        self.room_edit = Some(RoomEdit {
            target: target.map(str::to_owned),
            input: LineInput::new(target.unwrap_or_default()),
            error: None,
            saving: false,
        });
        true
    }

    /// The open name field, unless it is being saved.
    pub fn room_edit_mut(&mut self) -> Option<&mut RoomEdit> {
        self.room_edit.as_mut().filter(|edit| !edit.saving)
    }

    pub fn cancel_room_edit(&mut self) {
        self.room_edit.take_if(|edit| !edit.saving);
    }

    /// Validates the typed name and returns what to save as `(target, name)`. An unchanged name
    /// closes the field; an invalid one keeps it open with its error.
    pub fn begin_room_save(&mut self) -> Option<(Option<String>, String)> {
        let edit = self.room_edit.as_mut().filter(|edit| !edit.saving)?;
        let name = edit.input.text().trim().to_owned();
        match edited_room_names(&self.rooms, edit.target.as_deref(), &name) {
            Ok(Some(_)) => {
                edit.saving = true;
                edit.error = None;
                self.room_warning = None;
                let target = edit.target.clone();
                self.invalidate_refresh();
                Some((target, name))
            }
            Ok(None) => {
                self.room_edit = None;
                None
            }
            Err(error) => {
                edit.error = Some(error);
                None
            }
        }
    }

    /// Applies the saved room list, carrying a renamed room's draft and selection to its new
    /// name. A failure keeps the field open with the typed name.
    pub fn finish_room_save(&mut self, result: Result<Rooms, RoomNameError>) {
        let Some(mut edit) = self.room_edit.take_if(|edit| edit.saving) else {
            return;
        };
        match result {
            Ok(rooms) => {
                if let Some(old) = edit.target.as_deref() {
                    self.move_room(old, edit.input.text().trim());
                }
                if let Some(token) = self.begin_refresh() {
                    self.apply_refresh(token, Ok(rooms));
                    self.ensure_selected_draft();
                }
            }
            Err(error) => {
                edit.saving = false;
                edit.error = Some(error);
                self.room_edit = Some(edit);
            }
        }
    }

    fn move_room(&mut self, old: &str, new: &str) {
        if let Some(mut draft) = self.drafts.remove(old) {
            draft.slot = new.to_owned();
            self.drafts.insert(new.to_owned(), draft);
        }
        let history = self
            .back_stack
            .iter_mut()
            .chain(self.forward_stack.iter_mut());
        for selection in history.chain([&mut self.selection]) {
            if matches!(selection, Selection::Slot(name) if name == old) {
                *selection = Selection::Slot(new.to_owned());
            }
        }
    }

    // ---- room and meeting selection ----

    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    /// Always enters the Planning tab through the room list ("All rooms").
    pub fn enter_tab(&mut self) {
        self.selection = Selection::Overview;
        self.back_stack.clear();
        self.forward_stack.clear();
        self.room_warning = None;
        // A save in flight still has to move the renamed room's draft.
        self.room_edit.take_if(|edit| !edit.saving);
    }

    pub fn open_overview(&mut self) -> bool {
        self.navigate_to(Selection::Overview)
    }

    /// Selects a configured meeting room slot by name. If the slot is empty, ensures an editable
    /// [`SetupDraft`] exists for it (seeded from a matching persisted draft/proposal if any).
    pub fn select_slot(&mut self, name: &str) -> bool {
        let Some(slot) = self.rooms.slots.iter().find(|slot| slot.name == name) else {
            return false;
        };
        let is_empty = slot.active.is_none();
        if is_empty {
            self.ensure_draft(name);
        }
        self.navigate_to(Selection::Slot(name.to_owned()))
    }

    /// Selects the first empty configured slot (for "+ New meeting") and returns its name.
    pub fn select_first_empty_slot(&mut self) -> Option<String> {
        let name = self
            .rooms
            .slots
            .iter()
            .find(|slot| slot.active.is_none())
            .map(|slot| slot.name.clone())?;
        self.select_slot(&name);
        Some(name)
    }

    /// Selects a running meeting from [`Rooms::overflow`].
    pub fn select_overflow(&mut self, meeting_id: &str) -> bool {
        if !self
            .rooms
            .overflow
            .iter()
            .any(|meeting| meeting.id() == meeting_id)
        {
            return false;
        }
        self.navigate_to(Selection::Overflow(meeting_id.to_owned()))
    }

    /// Selects a concluded or archived meeting from [`Rooms::recent`].
    pub fn select_archive(&mut self, meeting_id: &str) -> bool {
        if !self
            .rooms
            .recent
            .iter()
            .any(|meeting| meeting.id() == meeting_id)
        {
            return false;
        }
        let changed = self.navigate_to(Selection::Archive(meeting_id.to_owned()));
        if changed {
            self.archive_section = ArchiveSection::Minutes;
        }
        changed
    }

    /// Selects any known meeting by ID, routing to its active slot, overflow, draft slot, or
    /// archive entry.
    pub fn select_meeting(&mut self, meeting_id: &str) -> bool {
        if let Some(slot_name) = self
            .rooms
            .slots
            .iter()
            .find(|slot| {
                slot.active
                    .as_ref()
                    .is_some_and(|meeting| meeting.id() == meeting_id)
            })
            .map(|slot| slot.name.clone())
        {
            return self.select_slot(&slot_name);
        }
        if self
            .rooms
            .overflow
            .iter()
            .any(|meeting| meeting.id() == meeting_id)
        {
            return self.select_overflow(meeting_id);
        }
        if let Some(draft_meeting) = self
            .rooms
            .drafts
            .iter()
            .find(|meeting| meeting.id() == meeting_id)
            .cloned()
        {
            let target_slot = draft_meeting
                .slot()
                .filter(|name| {
                    self.rooms
                        .slots
                        .iter()
                        .any(|slot| slot.name == *name && slot.active.is_none())
                })
                .map(str::to_owned)
                .or_else(|| {
                    self.rooms
                        .slots
                        .iter()
                        .find(|slot| slot.active.is_none())
                        .map(|slot| slot.name.clone())
                });
            if let Some(slot_name) = target_slot {
                let should_seed = self
                    .drafts
                    .get(&slot_name)
                    .is_none_or(|existing| !existing.dirty);
                if should_seed {
                    self.drafts.insert(
                        slot_name.clone(),
                        SetupDraft::from_meeting(slot_name.clone(), &draft_meeting),
                    );
                }
                return self.select_slot(&slot_name);
            }
            return false;
        }
        self.select_archive(meeting_id)
    }

    /// Resolves what the Planning content area should render for the current selection.
    pub fn active_view(&self) -> ActiveView<'_> {
        match &self.selection {
            Selection::Overview => ActiveView::Overview,
            Selection::Slot(name) => {
                let Some(slot) = self.rooms.slots.iter().find(|slot| slot.name == *name) else {
                    return ActiveView::Overview;
                };
                if let Some(meeting) = slot.active.as_ref() {
                    return ActiveView::Live {
                        slot: Some(&slot.name),
                        meeting,
                    };
                }
                let Some(draft) = self.drafts.get(name) else {
                    return ActiveView::Overview;
                };
                let persisted = self.persisted_draft_for_slot(name, draft.meeting_id.as_deref());
                ActiveView::Setup {
                    slot: &slot.name,
                    draft,
                    persisted,
                }
            }
            Selection::Overflow(id) => match self
                .rooms
                .overflow
                .iter()
                .find(|meeting| meeting.id() == id)
            {
                Some(meeting) => ActiveView::Live {
                    slot: None,
                    meeting,
                },
                None => ActiveView::Overview,
            },
            Selection::Archive(id) => {
                match self.rooms.recent.iter().find(|meeting| meeting.id() == id) {
                    Some(meeting) => ActiveView::Archive {
                        meeting,
                        section: self.archive_section,
                    },
                    None => ActiveView::Overview,
                }
            }
        }
    }

    /// Returns the currently selected persisted meeting, if viewing a live or archived meeting.
    pub fn selected_meeting(&self) -> Option<&Meeting> {
        match self.active_view() {
            ActiveView::Live { meeting, .. } | ActiveView::Archive { meeting, .. } => Some(meeting),
            ActiveView::Overview | ActiveView::Setup { .. } => None,
        }
    }

    // ---- setup drafts ----

    pub fn draft(&self, slot: &str) -> Option<&SetupDraft> {
        self.drafts.get(slot)
    }

    pub fn draft_mut(&mut self, slot: &str) -> Option<&mut SetupDraft> {
        self.drafts.get_mut(slot)
    }

    pub fn selected_draft(&self) -> Option<&SetupDraft> {
        let Selection::Slot(name) = &self.selection else {
            return None;
        };
        let slot = self.rooms.slots.iter().find(|slot| slot.name == *name)?;
        if slot.active.is_some() {
            return None;
        }
        self.drafts.get(name)
    }

    pub fn selected_draft_mut(&mut self) -> Option<&mut SetupDraft> {
        let Selection::Slot(name) = &self.selection else {
            return None;
        };
        let is_empty = self
            .rooms
            .slots
            .iter()
            .find(|slot| slot.name == *name)
            .is_some_and(|slot| slot.active.is_none());
        if !is_empty {
            return None;
        }
        self.drafts.get_mut(name)
    }

    /// Resets the setup draft for `slot` back to an empty draft (or drops it if `slot` is not
    /// currently selected).
    pub fn clear_draft(&mut self, slot: &str) -> bool {
        let existed = self.drafts.remove(slot).is_some();
        if matches!(&self.selection, Selection::Slot(selected) if selected == slot)
            && self
                .rooms
                .slots
                .iter()
                .any(|s| s.name == slot && s.active.is_none())
        {
            self.drafts.insert(
                slot.to_owned(),
                SetupDraft::new(slot, self.default_leader.clone()),
            );
        }
        existed
    }

    // ---- archive navigation ----

    pub fn archive_filter(&self) -> ArchiveFilter {
        self.archive_filter
    }

    pub fn set_archive_filter(&mut self, filter: ArchiveFilter) {
        self.archive_filter = filter;
    }

    pub fn archive_query(&self) -> &str {
        &self.archive_query
    }

    pub fn set_archive_query(&mut self, query: impl Into<String>) {
        self.archive_query = query.into();
    }

    pub fn archive_section(&self) -> ArchiveSection {
        self.archive_section
    }

    pub fn set_archive_section(&mut self, section: ArchiveSection) {
        self.archive_section = section;
    }

    /// Whether a concluded meeting can still be resumed by the person.
    pub fn is_resumable(meeting: &Meeting) -> bool {
        meeting.status() == Status::Concluded
            && meeting.incomplete()
            && meeting
                .plan()
                .is_none_or(|plan| plan.approval != Approval::Approved)
    }

    /// Concluded and archived meetings matching the current archive filter and query, in
    /// most-recently-updated order.
    pub fn filtered_recent(&self) -> Vec<&Meeting> {
        let query = self.archive_query.trim().to_ascii_lowercase();
        self.rooms
            .recent
            .iter()
            .filter(|meeting| match self.archive_filter {
                ArchiveFilter::All => true,
                ArchiveFilter::Concluded => meeting.status() == Status::Concluded,
                ArchiveFilter::Archived => meeting.status() == Status::Archived,
                ArchiveFilter::Resumable => Self::is_resumable(meeting),
            })
            .filter(|meeting| {
                if query.is_empty() {
                    return true;
                }
                meeting.id().to_ascii_lowercase().contains(&query)
                    || meeting.title().to_ascii_lowercase().contains(&query)
                    || meeting.topic().to_ascii_lowercase().contains(&query)
                    || meeting
                        .slot()
                        .is_some_and(|slot| slot.to_ascii_lowercase().contains(&query))
            })
            .collect()
    }

    /// 0-based index and total count of the selected archive meeting within
    /// [`Self::filtered_recent`].
    pub fn archive_position(&self) -> Option<(usize, usize)> {
        let Selection::Archive(id) = &self.selection else {
            return None;
        };
        let list = self.filtered_recent();
        let index = list.iter().position(|meeting| meeting.id() == id)?;
        Some((index, list.len()))
    }

    /// Moves to the next (older) meeting in [`Self::filtered_recent`].
    pub fn select_next_archive(&mut self) -> bool {
        let Selection::Archive(id) = &self.selection else {
            return false;
        };
        let next_id = {
            let list = self.filtered_recent();
            list.iter()
                .position(|meeting| meeting.id() == id)
                .and_then(|index| list.get(index + 1))
                .map(|meeting| meeting.id().to_owned())
        };
        match next_id {
            Some(next_id) => self.select_archive(&next_id),
            None => false,
        }
    }

    /// Moves to the previous (newer) meeting in [`Self::filtered_recent`].
    pub fn select_prev_archive(&mut self) -> bool {
        let Selection::Archive(id) = &self.selection else {
            return false;
        };
        let prev_id = {
            let list = self.filtered_recent();
            list.iter()
                .position(|meeting| meeting.id() == id)
                .and_then(|index| index.checked_sub(1))
                .and_then(|index| list.get(index))
                .map(|meeting| meeting.id().to_owned())
        };
        match prev_id {
            Some(prev_id) => self.select_archive(&prev_id),
            None => false,
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.back_stack.iter().any(|target| self.is_valid(target))
    }

    pub fn can_go_forward(&self) -> bool {
        self.forward_stack
            .iter()
            .any(|target| self.is_valid(target))
    }

    /// Steps back in Planning navigation history, skipping any target that no longer exists.
    pub fn go_back(&mut self) -> bool {
        while let Some(target) = self.back_stack.pop() {
            if !self.is_valid(&target) || target == self.selection {
                continue;
            }
            let current = std::mem::replace(&mut self.selection, target);
            push_bounded(&mut self.forward_stack, current);
            self.ensure_selected_draft();
            return true;
        }
        false
    }

    /// Steps forward in Planning navigation history, skipping any target that no longer exists.
    pub fn go_forward(&mut self) -> bool {
        while let Some(target) = self.forward_stack.pop() {
            if !self.is_valid(&target) || target == self.selection {
                continue;
            }
            let current = std::mem::replace(&mut self.selection, target);
            push_bounded(&mut self.back_stack, current);
            self.ensure_selected_draft();
            return true;
        }
        false
    }

    // ---- internals ----

    fn navigate_to(&mut self, target: Selection) -> bool {
        if self.selection == target {
            return false;
        }
        let previous = std::mem::replace(&mut self.selection, target);
        push_bounded(&mut self.back_stack, previous);
        self.forward_stack.clear();
        true
    }

    fn is_valid(&self, target: &Selection) -> bool {
        match target {
            Selection::Overview => true,
            Selection::Slot(name) => self.rooms.slots.iter().any(|slot| slot.name == *name),
            Selection::Overflow(id) => self.rooms.overflow.iter().any(|meeting| meeting.id() == id),
            Selection::Archive(id) => self.rooms.recent.iter().any(|meeting| meeting.id() == id),
        }
    }

    fn persisted_draft_for_slot<'a>(
        &'a self,
        slot: &str,
        meeting_id: Option<&str>,
    ) -> Option<&'a Meeting> {
        if let Some(id) = meeting_id
            && let Some(found) = self.rooms.drafts.iter().find(|meeting| meeting.id() == id)
        {
            return Some(found);
        }
        self.rooms
            .drafts
            .iter()
            .rfind(|meeting| meeting.slot() == Some(slot))
    }

    fn ensure_draft(&mut self, slot: &str) {
        if self.drafts.contains_key(slot) {
            return;
        }
        let draft = match self.persisted_draft_for_slot(slot, None) {
            Some(meeting) => SetupDraft::from_meeting(slot, meeting),
            None => SetupDraft::new(slot, self.default_leader.clone()),
        };
        self.drafts.insert(slot.to_owned(), draft);
    }

    fn ensure_selected_draft(&mut self) {
        let Selection::Slot(name) = &self.selection else {
            return;
        };
        let is_empty = self
            .rooms
            .slots
            .iter()
            .find(|slot| slot.name == *name)
            .is_some_and(|slot| slot.active.is_none());
        if is_empty {
            let name = name.clone();
            self.ensure_draft(&name);
        }
    }

    fn reconcile_after_refresh(&mut self) {
        // Drop clean drafts for slots that no longer exist, and drafts whose meeting started.
        let slot_names: Vec<String> = self
            .rooms
            .slots
            .iter()
            .map(|slot| slot.name.clone())
            .collect();
        let active_ids: Vec<String> = self
            .rooms
            .slots
            .iter()
            .filter_map(|slot| slot.active.as_ref().map(|m| m.id().to_owned()))
            .chain(self.rooms.overflow.iter().map(|m| m.id().to_owned()))
            .collect();

        self.drafts.retain(|slot, draft| {
            let started = draft
                .meeting_id
                .as_deref()
                .is_some_and(|id| active_ids.iter().any(|active| active == id));
            if started {
                return false;
            }
            slot_names.iter().any(|name| name == slot) || draft.dirty
        });

        // Refresh clean drafts from matching persisted Draft/Proposed records without touching
        // unsaved user edits.
        for slot in &self.rooms.slots {
            if slot.active.is_some() {
                continue;
            }
            let persisted = self
                .drafts
                .get(&slot.name)
                .and_then(|draft| {
                    self.persisted_draft_for_slot(&slot.name, draft.meeting_id.as_deref())
                })
                .or_else(|| self.persisted_draft_for_slot(&slot.name, None))
                .cloned();
            if let Some(existing) = self.drafts.get_mut(&slot.name) {
                if existing.dirty {
                    continue;
                }
                if let Some(meeting) = persisted {
                    let editing = existing.editing_instructions;
                    let mut updated = SetupDraft::from_meeting(slot.name.clone(), &meeting);
                    if let Some(seat) = editing
                        && updated.guest(seat).is_some()
                    {
                        updated.editing_instructions = Some(seat);
                    }
                    *existing = updated;
                } else if existing.meeting_id.is_some() {
                    existing.reset(self.default_leader.clone());
                }
            }
        }

        // Follow moved meetings or fall back to Overview when the selected target disappeared.
        match self.selection.clone() {
            Selection::Overview => {}
            Selection::Slot(name) => {
                if !self.rooms.slots.iter().any(|slot| slot.name == name) {
                    self.selection = Selection::Overview;
                } else {
                    self.ensure_selected_draft();
                }
            }
            Selection::Overflow(id) => {
                if self.rooms.overflow.iter().any(|m| m.id() == id) {
                    return;
                }
                if let Some(slot) = self
                    .rooms
                    .slots
                    .iter()
                    .find(|slot| slot.active.as_ref().is_some_and(|m| m.id() == id))
                {
                    self.selection = Selection::Slot(slot.name.clone());
                } else if self.rooms.recent.iter().any(|m| m.id() == id) {
                    self.selection = Selection::Archive(id);
                } else {
                    self.selection = Selection::Overview;
                }
            }
            Selection::Archive(id) => {
                if self.rooms.recent.iter().any(|m| m.id() == id) {
                    return;
                }
                if let Some(slot) = self
                    .rooms
                    .slots
                    .iter()
                    .find(|slot| slot.active.as_ref().is_some_and(|m| m.id() == id))
                {
                    self.selection = Selection::Slot(slot.name.clone());
                } else if self.rooms.overflow.iter().any(|m| m.id() == id) {
                    self.selection = Selection::Overflow(id);
                } else {
                    self.selection = Selection::Overview;
                }
            }
        }
    }
}

/// Carries the last good copy of what `next` could not read over from `previous`, so a damaged
/// file does not take its room or meeting off the screen.
fn keep_unreadable_records(previous: &Rooms, next: &mut Rooms) {
    if next.unreadable.is_empty() {
        return;
    }
    // Only an unreadable room list leaves no rooms: keep the last names and seat the running
    // meetings in them.
    if next.slots.is_empty() {
        for old in &previous.slots {
            let seated = next
                .overflow
                .iter()
                .position(|meeting| meeting.slot() == Some(&old.name));
            next.slots.push(Slot {
                name: old.name.clone(),
                active: seated.map(|index| next.overflow.remove(index)),
            });
        }
    }
    let unreadable = next.unreadable.clone();
    let lost = |meeting: &&Meeting| {
        unreadable
            .iter()
            .any(|path| path.file_stem().is_some_and(|stem| stem == meeting.id()))
    };
    for old in &previous.slots {
        let Some(meeting) = old.active.as_ref().filter(lost) else {
            continue;
        };
        match next
            .slots
            .iter_mut()
            .find(|slot| slot.name == old.name && slot.active.is_none())
        {
            Some(slot) => slot.active = Some(meeting.clone()),
            None => next.overflow.push(meeting.clone()),
        }
    }
    next.overflow
        .extend(previous.overflow.iter().filter(lost).cloned());
    next.drafts
        .extend(previous.drafts.iter().filter(lost).cloned());
    // `recent` is newest first: each copy goes back where it was.
    for (index, meeting) in previous.recent.iter().enumerate() {
        if lost(&meeting) {
            next.recent
                .insert(index.min(next.recent.len()), meeting.clone());
        }
    }
}

fn same_rooms(a: &Rooms, b: &Rooms) -> bool {
    a.slots.len() == b.slots.len()
        && a.slots
            .iter()
            .zip(&b.slots)
            .all(|(a, b)| a.name == b.name && a.active == b.active)
        && a.overflow == b.overflow
        && a.drafts == b.drafts
        && a.recent == b.recent
        && a.unreadable == b.unreadable
        && a.damage == b.damage
}

fn push_bounded(stack: &mut Vec<Selection>, item: Selection) {
    if stack.len() >= MAX_HISTORY {
        stack.remove(0);
    }
    stack.push(item);
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta, Utc};
    use roomia_core::{adapter::Effort, meeting::Actor};

    use super::*;

    #[test]
    fn an_operation_in_flight_cannot_begin_twice() {
        let mut operations = Operations::default();
        let start = Operation::Start("/room".into());

        assert!(operations.begin(&start));
        operations.dismiss_errors(Path::new("/room"));
        assert!(operations.is_pending(&start));
        assert!(!operations.begin(&start));
        assert!(operations.begin(&Operation::Resume("/room".into(), "m1".into())));

        operations.finish(&start, Ok(()));
        assert!(!operations.is_pending(&start));
        assert!(operations.begin(&start));
    }

    #[test]
    fn a_failure_stays_until_dismissed_or_retried() {
        let mut operations = Operations::default();
        let resume = Operation::Resume("/room".into(), "m1".into());

        operations.begin(&resume);
        operations.finish(&resume, Err("busy".into()));
        operations.dismiss_errors(Path::new("/other"));
        assert_eq!(operations.error(&resume), Some("busy"));

        assert!(operations.begin(&resume));
        assert_eq!(operations.error(&resume), None);
        operations.finish(&resume, Err("busy".into()));
        operations.dismiss_errors(Path::new("/room"));
        assert_eq!(operations.error(&resume), None);
    }

    #[test]
    fn a_plan_takes_one_answer_at_a_time_and_keeps_its_failure() {
        let room = Path::new("/room");
        let mut answers = PlanAnswers::default();

        assert!(answers.begin(room, "m1", true));
        assert!(!answers.begin(room, "m1", false));
        assert_eq!(
            answers.get(room, "m1"),
            Some(&PlanAnswer::Saving { approve: true })
        );
        assert!(answers.begin(room, "m2", false));

        answers.finish(room, "m1", Err("the plan changed".into()));
        assert_eq!(
            answers.get(room, "m1"),
            Some(&PlanAnswer::Failed("the plan changed".into()))
        );
        assert!(answers.begin(room, "m1", false));
        answers.finish(room, "m1", Ok(()));
        assert_eq!(answers.get(room, "m1"), None);
        assert_eq!(
            answers.get(room, "m2"),
            Some(&PlanAnswer::Saving { approve: false })
        );
    }

    fn ts(offset_secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + offset_secs, 0).expect("valid timestamp")
    }

    fn seat(account: &str) -> Seat {
        Seat {
            account: account.to_owned(),
            model: None,
            effort: Some(Effort::High),
        }
    }

    fn guest(number: u8, account: &str, role: &str) -> Guest {
        Guest {
            seat: number,
            runs_on: seat(account),
            role: role.to_owned(),
            instructions: "Review carefully.".to_owned(),
            can_edit: false,
        }
    }

    fn start_meeting(room: &Path, id: &str, slot: &str, now: DateTime<Utc>) {
        Meeting::update(room, id, now, |meeting| {
            meeting.select_slot(slot)?;
            meeting.set_leader(seat("claude"))?;
            meeting.set_setup(Setup {
                guests: vec![guest(1, "codex", "Architect")],
                ..Setup::default()
            })?;
            meeting.start(Actor::Person, now)
        })
        .expect("meeting starts");
    }

    #[test]
    fn enters_through_overview_and_selects_active_or_empty_slots() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        Rooms::configure(room, &["Atlas".into(), "Cedar".into()]).unwrap();
        let live = Meeting::create(room, "macOS", "What ships first?", ts(0)).unwrap();
        start_meeting(room, live.id(), "Atlas", ts(1));

        let mut tab = PlanningTab::new();
        tab.set_default_leader(Some(seat("claude")));
        assert!(tab.set_room(room.to_path_buf()));
        let token = tab.begin_refresh().unwrap();
        assert_eq!(
            tab.apply_refresh(token, Ok(Rooms::load(room).unwrap())),
            RefreshOutcome::Applied
        );

        assert_eq!(tab.selection(), &Selection::Overview);
        assert!(matches!(tab.active_view(), ActiveView::Overview));
        assert_eq!(tab.active_slot_count(), 1);
        assert_eq!(tab.available_slot_count(), 1);

        // Selecting an occupied slot shows the live meeting.
        assert!(tab.select_slot("Atlas"));
        assert!(matches!(
            tab.active_view(),
            ActiveView::Live {
                slot: Some("Atlas"),
                meeting,
            } if meeting.id() == live.id()
        ));

        // Selecting an empty slot opens a setup draft seeded with the default leader.
        assert_eq!(tab.select_first_empty_slot().as_deref(), Some("Cedar"));
        assert!(matches!(
            tab.active_view(),
            ActiveView::Setup {
                slot: "Cedar",
                draft,
                persisted: None,
            } if draft.leader.as_ref().map(|s| s.account.as_str()) == Some("claude")
        ));

        // Re-entering the Planning tab always returns to the room list.
        tab.enter_tab();
        assert_eq!(tab.selection(), &Selection::Overview);
        assert!(!tab.can_go_back());
    }

    #[test]
    fn stale_refresh_is_dropped_and_failed_refresh_keeps_last_good_snapshot() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        Rooms::configure(dir_a.path(), &["Atlas".into()]).unwrap();
        Rooms::configure(dir_b.path(), &["Orbit".into(), "Horizon".into()]).unwrap();

        let mut tab = PlanningTab::new();
        tab.set_room(dir_a.path().to_path_buf());
        let old_token = tab.begin_refresh().unwrap();
        let newer_token = tab.begin_refresh().unwrap();

        // Older generation for the same room is dropped.
        assert_eq!(
            tab.apply_refresh(old_token, Ok(Rooms::load(dir_a.path()).unwrap())),
            RefreshOutcome::Stale
        );
        assert!(!tab.is_loaded());

        // Current generation applies.
        assert_eq!(
            tab.apply_refresh(newer_token, Ok(Rooms::load(dir_a.path()).unwrap())),
            RefreshOutcome::Applied
        );
        assert!(tab.is_loaded());
        assert_eq!(tab.slots().len(), 1);

        // Failed refresh preserves the previous snapshot and records the error.
        let fail_token = tab.begin_refresh().unwrap();
        assert_eq!(
            tab.apply_refresh(fail_token, Err("disk unreadable".into())),
            RefreshOutcome::Failed
        );
        assert_eq!(tab.load_error(), Some("disk unreadable"));
        assert_eq!(tab.slots().len(), 1);

        // In-flight refresh for room A is dropped after switching to room B.
        let room_a_token = tab.begin_refresh().unwrap();
        assert!(tab.set_room(dir_b.path().to_path_buf()));
        assert_eq!(
            tab.apply_refresh(room_a_token, Ok(Rooms::load(dir_a.path()).unwrap())),
            RefreshOutcome::Stale
        );
        let room_b_token = tab.begin_refresh().unwrap();
        assert_eq!(
            tab.apply_refresh(room_b_token, Ok(Rooms::load(dir_b.path()).unwrap())),
            RefreshOutcome::Applied
        );
        assert_eq!(tab.slots().len(), 2);
        assert_eq!(tab.slots()[0].name, "Orbit");
    }

    #[test]
    fn setup_draft_validates_guests_and_survives_background_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        Rooms::configure(room, &["Atlas".into()]).unwrap();
        let saved = Meeting::create(room, "Draft title", "Original topic", ts(0)).unwrap();
        Meeting::update(room, saved.id(), ts(1), |m| m.select_slot("Atlas")).unwrap();

        let mut tab = PlanningTab::new();
        tab.set_room(room.to_path_buf());
        let token = tab.begin_refresh().unwrap();
        tab.apply_refresh(token, Ok(Rooms::load(room).unwrap()));

        // Selecting Atlas seeds from the persisted draft on disk.
        assert!(tab.select_slot("Atlas"));
        let draft = tab.selected_draft_mut().unwrap();
        assert_eq!(draft.topic, "Original topic");
        assert!(!draft.dirty);
        assert!(!draft.can_start());
        assert_eq!(
            draft.start_blockers(),
            vec![StartBlocker::MissingLeader, StartBlocker::NoGuests]
        );

        // Editing locally marks the draft dirty; guests default to read-only.
        draft.set_topic("Edited topic");
        draft.set_leader(Some(seat("claude")));
        let g1 = draft
            .add_guest(seat("codex"), "Architect", "Design the API.")
            .unwrap();
        let g2 = draft
            .add_guest(seat("gemini"), "Critic", "Find failure modes.")
            .unwrap();
        let g3 = draft
            .add_guest(seat("opencode"), "Researcher", "Check references.")
            .unwrap();
        assert!(draft.add_guest(seat("copilot"), "Extra", "").is_none());
        assert_eq!((g1, g2, g3), (1, 2, 3));
        assert!(!draft.guest(g1).unwrap().can_edit);
        assert!(draft.can_start());

        // Removing guest 2 and adding another reuses seat 2; instructions panel closes on remove.
        assert!(draft.open_instructions(g2));
        assert_eq!(draft.editing_instructions, Some(g2));
        assert!(draft.remove_guest(g2));
        assert_eq!(draft.editing_instructions, None);
        assert_eq!(
            draft.add_guest(seat("copilot"), "QA", "Test edges."),
            Some(2)
        );
        assert!(draft.set_guest_instructions(2, "", "Blank role", true));
        assert_eq!(
            draft.start_blockers(),
            vec![StartBlocker::BlankGuestRole(2)]
        );
        assert!(draft.set_guest_instructions(2, "QA", "Test edges.", true));
        assert!(draft.guest(2).unwrap().can_edit);
        assert!(draft.can_start());

        // Background refresh does NOT clobber dirty local edits.
        let token = tab.begin_refresh().unwrap();
        tab.apply_refresh(token, Ok(Rooms::load(room).unwrap()));
        assert_eq!(tab.selected_draft().unwrap().topic, "Edited topic");
        assert!(tab.selected_draft().unwrap().dirty);

        // Leader proposal targeting another draft is ignored; matching proposal updates the draft.
        let draft = tab.selected_draft_mut().unwrap();
        draft.begin_proposal();
        assert!(!draft.apply_proposal("other-id", vec![guest(1, "codex", "Reviewer")]));
        assert!(draft.proposal_pending);
        assert!(draft.apply_proposal(saved.id(), vec![guest(1, "codex", "Reviewer")]));
        assert!(!draft.proposal_pending);
        assert!(!draft.dirty);
        assert_eq!(draft.status, Some(Status::Proposed));
        assert_eq!(draft.guests.len(), 1);
    }

    #[test]
    fn archive_navigation_filters_steps_and_tracks_history() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        Rooms::configure(room, &["Atlas".into(), "Cedar".into()]).unwrap();

        let m1 = Meeting::create(room, "Auth", "Token refresh", ts(0)).unwrap();
        start_meeting(room, m1.id(), "Atlas", ts(1));
        Meeting::update(room, m1.id(), ts(10), |m| m.conclude(true, ts(10))).unwrap();

        let m2 = Meeting::create(room, "Graph", "Camera stability", ts(20)).unwrap();
        start_meeting(room, m2.id(), "Cedar", ts(21));
        Meeting::update(room, m2.id(), ts(30), |m| {
            m.conclude(false, ts(30))?;
            m.archive()
        })
        .unwrap();

        let m3 = Meeting::create(room, "Build", "macOS packaging", ts(40)).unwrap();
        start_meeting(room, m3.id(), "Atlas", ts(41));
        Meeting::update(room, m3.id(), ts(50), |m| m.conclude(false, ts(50))).unwrap();

        let mut tab = PlanningTab::new();
        tab.set_room(room.to_path_buf());
        let token = tab.begin_refresh().unwrap();
        tab.apply_refresh(token, Ok(Rooms::load(room).unwrap()));

        // Recent is ordered newest-updated first: m3, m2, m1.
        let ids: Vec<&str> = tab.filtered_recent().iter().map(|m| m.id()).collect();
        assert_eq!(ids, vec![m3.id(), m2.id(), m1.id()]);

        // Step next / prev across recent meetings.
        assert!(tab.select_archive(m3.id()));
        assert_eq!(tab.archive_position(), Some((0, 3)));
        assert!(!tab.select_prev_archive());
        assert!(tab.select_next_archive());
        assert_eq!(tab.selection(), &Selection::Archive(m2.id().to_owned()));
        assert_eq!(tab.archive_position(), Some((1, 3)));
        assert!(tab.select_next_archive());
        assert_eq!(tab.selection(), &Selection::Archive(m1.id().to_owned()));
        assert!(!tab.select_next_archive());

        // Back / forward history works across Overview and Archive entries.
        assert!(tab.go_back());
        assert_eq!(tab.selection(), &Selection::Archive(m2.id().to_owned()));
        assert!(tab.go_back());
        assert_eq!(tab.selection(), &Selection::Archive(m3.id().to_owned()));
        assert!(tab.go_back());
        assert_eq!(tab.selection(), &Selection::Overview);
        assert!(!tab.go_back());
        assert!(tab.go_forward());
        assert_eq!(tab.selection(), &Selection::Archive(m3.id().to_owned()));

        // Filter by resumable and query text.
        tab.set_archive_filter(ArchiveFilter::Resumable);
        let resumable: Vec<&str> = tab.filtered_recent().iter().map(|m| m.id()).collect();
        assert_eq!(resumable, vec![m1.id()]);

        tab.set_archive_filter(ArchiveFilter::All);
        tab.set_archive_query("camera");
        let matched: Vec<&str> = tab.filtered_recent().iter().map(|m| m.id()).collect();
        assert_eq!(matched, vec![m2.id()]);
        tab.set_archive_query("");

        // If an archived/concluded meeting is resumed on disk, refresh follows it to its live slot.
        assert!(tab.select_archive(m1.id()));
        Meeting::update(room, m1.id(), ts(60) + TimeDelta::seconds(5), |m| {
            m.resume(Actor::Person, Limits::default(), ts(65))
        })
        .unwrap();
        let token = tab.begin_refresh().unwrap();
        tab.apply_refresh(token, Ok(Rooms::load(room).unwrap()));
        assert_eq!(tab.selection(), &Selection::Slot("Atlas".to_owned()));
        assert!(matches!(
            tab.active_view(),
            ActiveView::Live {
                slot: Some("Atlas"),
                meeting,
            } if meeting.id() == m1.id()
        ));
    }

    fn planning_tab(room: &Path) -> PlanningTab {
        let mut tab = PlanningTab::new();
        tab.set_room(room.to_owned());
        let token = tab.begin_refresh().unwrap();
        tab.apply_refresh(token, Ok(Rooms::load(room).unwrap()));
        tab
    }

    fn room_names(tab: &PlanningTab) -> Vec<&str> {
        tab.slots().iter().map(|slot| slot.name.as_str()).collect()
    }

    fn type_name(tab: &mut PlanningTab, name: &str) {
        tab.room_edit_mut().unwrap().input = LineInput::new(name);
    }

    #[test]
    fn a_renamed_room_keeps_its_draft_and_selection() {
        let dir = tempfile::tempdir().unwrap();
        let mut tab = planning_tab(dir.path());
        assert!(tab.select_slot("Cedar"));
        tab.selected_draft_mut().unwrap().set_topic("Keep me");

        assert!(tab.begin_room_edit(Some("Cedar")));
        type_name(&mut tab, "  Birch ");
        let saved = tab.begin_room_save();
        assert_eq!(saved, Some((Some("Cedar".into()), "Birch".into())));
        assert!(tab.room_edit_mut().is_none());

        let names = edited_room_names(tab.rooms(), Some("Cedar"), "Birch")
            .unwrap()
            .unwrap();
        Rooms::configure(dir.path(), &names).unwrap();
        tab.finish_room_save(Ok(Rooms::load(dir.path()).unwrap()));

        assert!(tab.room_edit().is_none());
        assert_eq!(tab.selection(), &Selection::Slot("Birch".into()));
        let draft = tab.selected_draft().unwrap();
        assert_eq!(
            (draft.slot.as_str(), draft.topic.as_str()),
            ("Birch", "Keep me")
        );
        assert!(tab.draft("Cedar").is_none());
        let reopened = planning_tab(dir.path());
        assert_eq!(
            room_names(&reopened),
            ["Atlas", "Birch", "Orbit", "Horizon"]
        );
    }

    #[test]
    fn an_added_room_is_last_after_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let tab = planning_tab(dir.path());
        let names = edited_room_names(tab.rooms(), None, "Annex")
            .unwrap()
            .unwrap();
        Rooms::configure(dir.path(), &names).unwrap();
        let reopened = planning_tab(dir.path());
        assert_eq!(
            room_names(&reopened),
            ["Atlas", "Cedar", "Orbit", "Horizon", "Annex"]
        );
    }

    #[test]
    fn invalid_names_and_failed_saves_keep_the_field_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut tab = planning_tab(dir.path());
        assert!(tab.begin_room_edit(None));
        for (name, error) in [
            ("  ", RoomNameError::Empty),
            ("Atlas", RoomNameError::Duplicate),
        ] {
            type_name(&mut tab, name);
            assert_eq!(tab.begin_room_save(), None);
            assert_eq!(tab.room_edit().unwrap().error, Some(error));
        }

        type_name(&mut tab, "Annex");
        assert!(tab.begin_room_save().is_some());
        tab.enter_tab();
        tab.finish_room_save(Err(RoomNameError::Failed("disk full".into())));
        let edit = tab.room_edit().unwrap();
        assert_eq!(edit.input.text(), "Annex");
        assert!(!edit.saving);

        assert!(tab.begin_room_edit(Some("Atlas")));
        assert_eq!(tab.begin_room_save(), None);
        assert!(tab.room_edit().is_none());
    }

    #[test]
    fn occupied_and_unreadable_rooms_are_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let meeting = Meeting::create(dir.path(), "A", "Topic", Utc::now()).unwrap();
        let mut rooms = Rooms {
            slots: vec![Slot {
                name: "Atlas".into(),
                active: Some(meeting),
            }],
            ..Rooms::default()
        };
        assert_eq!(
            edited_room_names(&rooms, Some("Atlas"), "Birch"),
            Err(RoomNameError::Occupied("Atlas".into()))
        );
        assert!(edited_room_names(&rooms, None, "Birch").is_ok());

        rooms.unreadable.push("damaged.json".into());
        assert_eq!(
            edited_room_names(&rooms, None, "Birch"),
            Err(RoomNameError::Unreadable)
        );
    }

    fn poll(tab: &mut PlanningTab, room: &Path) {
        let token = tab.begin_poll().unwrap();
        tab.apply_refresh(token, Ok(Rooms::load(room).unwrap()));
    }

    fn record_file(room: &Path, id: &str) -> PathBuf {
        let mut folders = vec![room.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.ends_with(format!("{id}.json")) {
                    return path;
                }
            }
        }
        panic!("no file for record {id}");
    }

    #[test]
    fn a_poll_waits_for_the_read_in_flight_and_counts_only_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut tab = PlanningTab::new();
        tab.set_room(dir.path().to_owned());
        assert!(tab.is_first_load());
        let token = tab.begin_refresh().unwrap();
        assert_eq!(tab.begin_poll(), None);
        tab.apply_refresh(token, Ok(Rooms::load(dir.path()).unwrap()));
        assert!(!tab.is_first_load());

        let revision = tab.revision();
        poll(&mut tab, dir.path());
        assert_eq!(tab.revision(), revision);
        Meeting::create(dir.path(), "A", "Topic", ts(0)).unwrap();
        poll(&mut tab, dir.path());
        assert_ne!(tab.revision(), revision);
    }

    #[test]
    fn a_watched_meeting_that_ends_elsewhere_shows_its_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        let live = Meeting::create(room, "A", "Topic", ts(0)).unwrap();
        start_meeting(room, live.id(), "Atlas", ts(1));
        let mut tab = planning_tab(room);
        assert!(tab.select_slot("Atlas"));

        Meeting::update(room, live.id(), ts(2), |m| m.conclude(false, ts(2))).unwrap();
        poll(&mut tab, room);
        assert_eq!(tab.selection(), &Selection::Archive(live.id().to_owned()));
    }

    #[test]
    fn a_meeting_that_turns_unreadable_keeps_its_last_good_copy() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        let live = Meeting::create(room, "A", "Topic", ts(0)).unwrap();
        start_meeting(room, live.id(), "Cedar", ts(1));
        let mut tab = planning_tab(room);
        assert!(tab.damaged_records().is_empty());

        std::fs::write(record_file(room, live.id()), "{").unwrap();
        for _ in 0..2 {
            poll(&mut tab, room);
            assert_eq!(tab.slots()[1].active.as_ref().unwrap().id(), live.id());
            assert_eq!(
                tab.damaged_records(),
                [DamagedRecord {
                    name: format!("{}.json", live.id()),
                    problems: Vec::new(),
                }]
            );
        }
    }

    #[test]
    fn an_unreadable_room_list_keeps_the_last_names_and_seats() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        Rooms::configure(room, &["One".into(), "Two".into()]).unwrap();
        let live = Meeting::create(room, "A", "Topic", ts(0)).unwrap();
        start_meeting(room, live.id(), "Two", ts(1));
        let mut tab = planning_tab(room);

        std::fs::write(record_file(room, "rooms.config"), "{").unwrap();
        poll(&mut tab, room);
        assert_eq!(room_names(&tab), ["One", "Two"]);
        assert_eq!(tab.slots()[1].active.as_ref().unwrap().id(), live.id());
        assert!(tab.overflow().is_empty());
        assert!(!tab.can_configure_rooms());
    }
}
