//! Planning view inside a leader pane: entered from the compact "Planning" control beside the
//! Chat/Terminal toggle. Entering always starts at the room list (`Selection::Overview`) held by
//! [`crate::state::meeting::PlanningTab`].

mod conductor;
mod conversation;
mod edit_review;
mod instructions;
mod proposal;
mod records;
mod rooms;
mod setup;
mod spending;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::Utc;
use gpui::{
    AnyElement, Context, IntoElement, LineCap, LineJoin, ParentElement, PathBuilder, PathStyle,
    SharedString, StatefulInteractiveElement, StrokeOptions, Styled, Task, Window, canvas, div,
    point, px,
};
use roomia_core::{
    meeting::{Seat, slots::Rooms},
    room::Room,
    test_runner::nextest_hint_wanted,
};

use super::{Details, RoomiaApp, Tab, widgets::wrapped_tip};
use crate::state::{
    meeting::{Operation, Operations, PlanningTab, RefreshOutcome},
    meeting_catalog::{self, ParticipantCatalog},
    room::Leader,
};

/// Per-room Planning view state for the leader panes.
#[derive(Default)]
pub(super) struct MeetingViews {
    /// Rooms whose leader pane currently shows the Planning view.
    open: HashSet<PathBuf>,
    edits: HashMap<edit_review::Key, edit_review::State>,
    /// Pure Planning tab state per workspace room.
    tabs: HashMap<PathBuf, PlanningTab>,
    /// The open participant details dialog, scoped to its room and meeting.
    role: Option<(PathBuf, String, roomia_core::meeting::Speaker)>,
    /// Cached participant catalog per workspace room.
    catalogs: HashMap<PathBuf, ParticipantCatalog>,
    /// Transient UI state for the meeting setup form per workspace room.
    setup: HashMap<PathBuf, setup::SetupUiState>,
    /// In-flight background [`Rooms::load`] tasks per workspace room, with the catalog on entry.
    refresh_tasks: HashMap<PathBuf, Task<()>>,
    /// Whether the loop that refreshes the visible Planning views runs.
    watching: bool,
    /// Starts and Resumes in flight and their failures.
    operations: Operations,
    /// The task of each operation in `operations`. It outlives the view.
    operation_tasks: HashMap<Operation, Task<()>>,
    /// The conductors of the running meetings. They outlive the view.
    conductors: conductor::Conductors,
    /// "Let leader choose" requests per workspace room and slot. They outlive the view.
    proposals: HashMap<(PathBuf, String), proposal::Run>,
    /// Keyboard focus of the room name field in the rail.
    name_focus: Option<gpui::FocusHandle>,
    /// Room list saves per workspace room. They outlive the view.
    name_tasks: HashMap<PathBuf, Task<()>>,
    /// The one check per workspace room for the cargo-nextest hint. It outlives the view.
    nextest_tasks: HashMap<PathBuf, Task<()>>,
    /// Rooms that show the cargo-nextest hint, until the view that showed it is left.
    nextest_hints: HashSet<PathBuf>,
}

impl MeetingViews {
    pub(super) fn is_open(&self, room: &Path) -> bool {
        self.open.contains(room)
    }

    /// Enters Planning for `room`, always starting at the room list (`Selection::Overview`).
    pub(super) fn enter(&mut self, room: &Path) {
        self.open.insert(room.to_owned());
        let tab = self.tabs.entry(room.to_owned()).or_default();
        tab.set_room(room.to_owned());
        tab.enter_tab();
        if let Some(ui) = self.setup.get_mut(room) {
            ui.clear_transient();
        }
    }

    fn close_role(&mut self, room: &Path) {
        if self.role.as_ref().is_some_and(|(path, _, _)| path == room) {
            self.role = None;
        }
    }

    pub(super) fn leave(&mut self, room: &Path) -> bool {
        self.close_role(room);
        self.edits
            .retain(|key, state| key.room != room || matches!(state, edit_review::State::Busy));
        if self.refresh_tasks.remove(room).is_some()
            && let Some(tab) = self.tabs.get_mut(room)
        {
            tab.invalidate_refresh();
        }
        if let Some(ui) = self.setup.get_mut(room) {
            ui.clear_transient();
        }
        let was_open = self.open.remove(room);
        // The hint shows once. One that arrives while the view is closed waits for the return.
        if was_open {
            self.nextest_hints.remove(room);
        }
        // A failure that arrives while the view is closed waits for the return.
        if was_open {
            self.operations.dismiss_errors(room);
        }
        was_open
    }

    pub(super) fn tab(&self, room: &Path) -> Option<&PlanningTab> {
        self.tabs.get(room)
    }

    pub(super) fn tab_mut(&mut self, room: &Path) -> Option<&mut PlanningTab> {
        self.tabs.get_mut(room)
    }

    fn catalog(&self, room: &Path) -> Option<&ParticipantCatalog> {
        self.catalogs.get(room)
    }

    fn set_catalog(&mut self, room: &Path, catalog: ParticipantCatalog) {
        self.catalogs.insert(room.to_owned(), catalog);
    }

    fn setup_ui(&self, room: &Path) -> Option<&setup::SetupUiState> {
        self.setup.get(room)
    }

    fn setup_ui_mut(&mut self, room: &Path) -> Option<&mut setup::SetupUiState> {
        self.setup.get_mut(room)
    }

    fn ensure_setup_ui(
        &mut self,
        room: &Path,
        cx: &mut Context<RoomiaApp>,
    ) -> &mut setup::SetupUiState {
        self.setup
            .entry(room.to_owned())
            .or_insert_with(|| setup::SetupUiState::new(cx.focus_handle()))
    }

    /// Edits the topic of `slot`; moving to another slot drops the Start failure.
    fn sync_topic(
        &mut self,
        room: &Path,
        slot: &str,
        topic: &str,
        cx: &mut Context<RoomiaApp>,
    ) -> &mut setup::SetupUiState {
        let ui = self
            .setup
            .entry(room.to_owned())
            .or_insert_with(|| setup::SetupUiState::new(cx.focus_handle()));
        if ui.sync_topic(slot, topic) {
            self.operations
                .dismiss_error(&Operation::Start(room.to_owned()));
        }
        ui
    }

    fn dismiss_start_error(&mut self, room: &Path) {
        self.operations
            .dismiss_error(&Operation::Start(room.to_owned()));
    }

    fn finish(&mut self, operation: &Operation, result: Result<(), String>) {
        self.operation_tasks.remove(operation);
        self.operations.finish(operation, result);
    }
}

impl RoomiaApp {
    /// Whether the leader pane of `room` currently shows the Planning view.
    pub(super) fn shows_planning(&self, room: &Path) -> bool {
        self.meetings.is_open(room)
    }

    /// Leaves the Planning view for `room`, returning whether it was open.
    pub(super) fn leave_planning(&mut self, room: &Path) -> bool {
        self.meetings.leave(room)
    }

    /// The "Planning" segment of the leader pane header's view switch.
    pub(super) fn planning_view_button(&self, room: &Path, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let active = self.shows_planning(room);
        let id = SharedString::from(format!("leader-planning-{}", room.display()));
        let tip = if active {
            words::all_rooms()
        } else {
            words::open_planning()
        };
        let room = room.to_owned();
        self.view_segment(id, active, true)
            .tooltip(wrapped_tip(
                tip.into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ))
            .gap(px(6.))
            .px(px(7.))
            .text_size(px(12.))
            .child(planning_chair_glyph())
            .child(words::planning())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.click_planning(&room, window, cx);
            }))
            .into_any_element()
    }

    fn click_planning(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if !self.meetings.is_open(room) {
            self.toggle_planning(room, window, cx);
            return;
        }
        if let Some(tab) = self.meetings.tab_mut(room)
            && tab.open_overview()
        {
            self.meetings.close_role(room);
        }
        if self.shell.selected() == Some(room) {
            self.focus_leader_pane(window, cx);
        }
        cx.notify();
    }

    fn toggle_planning(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.meetings.is_open(room) {
            self.meetings.leave(room);
        } else {
            self.meetings.enter(room);
            self.meetings.ensure_setup_ui(room, cx);
            self.sync_planning_leader(room);
            self.refresh_planning(room, cx);
            self.check_nextest(room, cx);
            self.watch_planning(cx);
        }
        if self.shell.selected() == Some(room) {
            self.focus_leader_pane(window, cx);
        }
        cx.notify();
    }

    /// Looks once per room whether to recommend cargo-nextest, off the UI thread.
    fn check_nextest(&mut self, room: &Path, cx: &mut Context<Self>) {
        if self.meetings.nextest_tasks.contains_key(room) {
            return;
        }
        let room_path = room.to_owned();
        let load_path = room_path.clone();
        let task = cx.spawn(async move |this, cx| {
            let wanted = cx
                .background_executor()
                .spawn(async move {
                    Room::open(&load_path).is_ok_and(|room| nextest_hint_wanted(&room))
                })
                .await;
            if wanted {
                let _ = this.update(cx, |this, cx| {
                    this.meetings.nextest_hints.insert(room_path);
                    cx.notify();
                });
            }
        });
        self.meetings.nextest_tasks.insert(room.to_owned(), task);
    }

    pub(super) fn sync_planning_leader(&mut self, room: &Path) {
        let details = self.pane_details(room);
        let configured = match details {
            Some(Details::Ready(details)) => match &details.leader {
                Leader::Configured { account, .. } => Some(account),
                Leader::None | Leader::Problem(_) => None,
            },
            _ => None,
        };
        let leader = configured
            .or_else(|| self.active_leader_account(room, details))
            .map(|account| Seat {
                account: account.clone(),
                model: None,
                effort: None,
            });
        if let Some(tab) = self.meetings.tab_mut(room) {
            tab.set_default_leader(leader.clone());
            if let Some(draft) = tab.selected_draft_mut()
                && draft.leader.is_none()
                && leader.is_some()
            {
                draft.leader = leader;
            }
        }
        self.setup_seed_guests(room);
    }

    fn refresh_planning(&mut self, room: &Path, cx: &mut Context<Self>) {
        self.sync_planning_leader(room);
        let Some(token) = self
            .meetings
            .tab_mut(room)
            .and_then(PlanningTab::begin_refresh)
        else {
            return;
        };
        let room_path = room.to_owned();
        let load_path = room_path.clone();
        let settings = Arc::clone(&self.settings);
        let task = cx.spawn(async move |this, cx| {
            let (result, catalog) = cx
                .background_executor()
                .spawn(async move {
                    let rooms = Rooms::load(&load_path).map_err(|error| format!("{error:#}"));
                    let catalog = meeting_catalog::load(Some(&load_path), &settings, Utc::now());
                    (rooms, catalog)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let outcome = this
                    .meetings
                    .tab_mut(&room_path)
                    .map(|tab| tab.apply_refresh(token, result));
                if let Some(outcome) = outcome
                    && outcome != RefreshOutcome::Stale
                {
                    this.meetings.set_catalog(&room_path, catalog);
                    this.sync_planning_leader(&room_path);
                    this.sync_conductors(&room_path, cx);
                    cx.notify();
                }
            });
        });
        self.meetings.refresh_tasks.insert(room.to_owned(), task);
    }

    /// Reads the visible Planning views again while any is open, so that what other programs do
    /// to their meetings shows.
    fn watch_planning(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.meetings.watching, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((every, presence)) =
                    this.read_with(cx, |app, _| app.poll_wait(app.settings.poll.room_ms))
                else {
                    return;
                };
                presence.pause(every, cx.background_executor()).await;
                let watching = this.update(cx, |this, cx| {
                    this.meetings.watching = !this.meetings.open.is_empty();
                    // The chair chat covers the panes unless it is docked beside them.
                    if this.shown_tab() == Tab::Leader
                        && (this.chat.is_none() || this.docked_chat().is_some())
                    {
                        for room in this.visible_pane_rooms() {
                            if this.meetings.is_open(&room) {
                                this.poll_planning(&room, cx);
                            }
                        }
                    }
                    this.meetings.watching
                });
                if !matches!(watching, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
    }

    /// Reads the rooms of `room` again, repainting only when they changed.
    fn poll_planning(&mut self, room: &Path, cx: &mut Context<Self>) {
        self.recover_guest_edits(room, cx);
        let Some(tab) = self.meetings.tab_mut(room) else {
            return;
        };
        let revision = tab.revision();
        let Some(token) = tab.begin_poll() else {
            return;
        };
        let room_path = room.to_owned();
        let load_path = room_path.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { Rooms::load(&load_path).map_err(|error| format!("{error:#}")) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(tab) = this.meetings.tab_mut(&room_path) else {
                    return;
                };
                tab.apply_refresh(token, result);
                if tab.revision() != revision {
                    this.sync_planning_leader(&room_path);
                    cx.notify();
                }
                this.sync_conductors(&room_path, cx);
            });
        });
        self.meetings.refresh_tasks.insert(room.to_owned(), task);
    }

    /// The Planning view body for `room`.
    pub(super) fn planning_view(&self, room: &Path, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .children(self.conductor_notices(room, cx))
            .child(self.planning_rooms_view(room, cx))
            .children(self.guest_edits(room, cx))
            .children(self.planning_role(room, cx))
            .into_any_element()
    }
}

/// The mockup's `chair` icon (`design.js`, 24 unit box, stroke 1.7), drawn in the text colour
/// of the segment so it follows its hover.
fn planning_chair_glyph() -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = 15. / 24.;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let width = 1.7 * unit;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            p.move_to(o(6., 13.));
            p.line_to(o(6., 6.));
            p.curve_to(o(9., 3.), o(6., 3.));
            p.line_to(o(15., 3.));
            p.curve_to(o(18., 6.), o(18., 3.));
            p.line_to(o(18., 13.));
            p.move_to(o(5., 13.));
            p.line_to(o(19., 13.));
            let seat_radius = point(px(2. * unit), px(2. * unit));
            p.arc_to(seat_radius, px(0.), false, true, o(19., 17.));
            p.line_to(o(5., 17.));
            p.arc_to(seat_radius, px(0.), false, true, o(5., 13.));
            p.close();
            p.move_to(o(6., 17.));
            p.line_to(o(6., 21.));
            p.move_to(o(18., 17.));
            p.line_to(o(18., 21.));
            if let Ok(path) = p.build() {
                window.paint_path(path, window.text_style().color);
            }
        },
    )
    .size(px(15.))
    .flex_none()
}

mod words {
    use roomia_i18n::t;

    pub fn planning() -> &'static str {
        t("meeting.planning", "Planning")
    }
    pub fn open_planning() -> &'static str {
        t("meeting.open_planning", "Open Planning")
    }
    pub fn all_rooms() -> &'static str {
        t("meeting.all_rooms", "All rooms")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::meeting::Selection;

    #[test]
    fn entering_planning_always_starts_at_the_room_list() {
        let mut views = MeetingViews::default();
        let room = Path::new("/tmp/room");

        views.enter(room);
        assert!(views.is_open(room));
        assert_eq!(views.tab(room).unwrap().room(), Some(room));
        assert_eq!(views.tab(room).unwrap().selection(), &Selection::Overview);

        assert!(views.leave(room));
        assert!(!views.is_open(room));

        views.enter(room);
        assert_eq!(views.tab(room).unwrap().selection(), &Selection::Overview);
    }

    #[test]
    fn leaving_planning_keeps_start_and_resume_running() {
        let mut views = MeetingViews::default();
        let room = Path::new("/tmp/room");
        let start = Operation::Start(room.to_owned());
        let resume = Operation::Resume(room.to_owned(), "m1".to_owned());

        views.enter(room);
        for operation in [&start, &resume] {
            assert!(views.operations.begin(operation));
            views
                .operation_tasks
                .insert(operation.clone(), Task::ready(()));
        }
        views.leave(room);
        views.enter(room);
        for operation in [&start, &resume] {
            assert!(views.operation_tasks.contains_key(operation));
            assert!(!views.operations.begin(operation));
        }
    }

    #[test]
    fn a_failure_while_away_is_shown_on_return() {
        let mut views = MeetingViews::default();
        let room = Path::new("/tmp/room");
        let start = Operation::Start(room.to_owned());

        views.enter(room);
        views.operations.begin(&start);
        views.leave(room);
        views.finish(&start, Err("no quota".to_owned()));
        views.leave(room);
        views.enter(room);
        assert_eq!(views.operations.error(&start), Some("no quota"));

        views.leave(room);
        assert_eq!(views.operations.error(&start), None);
    }
}
