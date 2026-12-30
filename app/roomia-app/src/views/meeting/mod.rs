//! Planning view inside a leader pane: entered from the compact "Planning" control beside the
//! Chat/Terminal toggle. Entering always starts at the room list (`Selection::Overview`) held by
//! [`crate::state::meeting::PlanningTab`].

mod conversation;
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
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, div, prelude::FluentBuilder, px,
};
use roomia_core::meeting::{Seat, slots::Rooms};

use super::{Details, RoomiaApp, hsla, widgets::wrapped_tip};
use crate::state::{
    meeting::{PlanningTab, RefreshOutcome},
    meeting_catalog::{self, ParticipantCatalog},
    room::Leader,
};

/// Per-room Planning view state for the leader panes.
#[derive(Default)]
pub(super) struct MeetingViews {
    /// Rooms whose leader pane currently shows the Planning view.
    open: HashSet<PathBuf>,
    /// Pure Planning tab state per workspace room.
    tabs: HashMap<PathBuf, PlanningTab>,
    /// The open participant details dialog, scoped to its room and meeting.
    role: Option<(PathBuf, String, roomia_core::meeting::Speaker)>,
    /// Cached participant catalog per workspace room.
    catalogs: HashMap<PathBuf, ParticipantCatalog>,
    /// Transient UI state for the meeting setup form per workspace room.
    setup: HashMap<PathBuf, setup::SetupUiState>,
    /// In-flight background [`Rooms::load`] + catalog load tasks per workspace room.
    refresh_tasks: HashMap<PathBuf, Task<()>>,
    /// In-flight background meeting start tasks per workspace room.
    start_tasks: HashMap<PathBuf, Task<()>>,
    /// In-flight meeting resume tasks per (workspace room, meeting).
    resume_tasks: HashMap<(PathBuf, String), Task<()>>,
    /// The last resume failure per (workspace room, meeting).
    resume_errors: HashMap<(PathBuf, String), String>,
    /// "Let leader choose" requests per workspace room and slot. They outlive the view.
    proposals: HashMap<(PathBuf, String), proposal::Run>,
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
        self.refresh_tasks.remove(room);
        self.start_tasks.remove(room);
        self.resume_tasks
            .retain(|(path, _), _| path.as_path() != room);
        self.resume_errors
            .retain(|(path, _), _| path.as_path() != room);
        if let Some(ui) = self.setup.get_mut(room) {
            ui.clear_transient();
        }
        self.open.remove(room)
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

    fn set_start_task(&mut self, room: &Path, task: Task<()>) {
        self.start_tasks.insert(room.to_owned(), task);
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

    /// Compact "Planning" toggle placed beside the Chat/Terminal toggle in the leader pane header.
    pub(super) fn planning_view_button(&self, room: &Path, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let active = self.shows_planning(room);
        let id = SharedString::from(format!("leader-planning-{}", room.display()));
        let tip = if active {
            words::back_to_leader()
        } else {
            words::open_planning()
        };
        let room = room.to_owned();
        div()
            .id(id)
            .flex()
            .flex_none()
            .h(px(s.chair_line_height()))
            .px(px(s.pad_small))
            .items_center()
            .justify_center()
            .rounded(px(theme.radii.button))
            .text_size(px(s.text_small))
            .cursor_pointer()
            .text_color(hsla(if active { c.text } else { c.faint }))
            .when(active, |el| el.bg(hsla(c.raised)))
            .when(!active, |el| {
                el.hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
            })
            .tooltip(wrapped_tip(
                tip.into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ))
            .child(words::planning())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_planning(&room, window, cx);
            }))
            .into_any_element()
    }

    fn toggle_planning(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.meetings.is_open(room) {
            self.meetings.leave(room);
        } else {
            self.meetings.enter(room);
            self.meetings.ensure_setup_ui(room, cx);
            self.sync_planning_leader(room);
            self.refresh_planning(room, cx);
        }
        if self.shell.selected() == Some(room) {
            self.focus_leader_pane(window, cx);
        }
        cx.notify();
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
                    cx.notify();
                }
            });
        });
        self.meetings.refresh_tasks.insert(room.to_owned(), task);
    }

    /// The Planning view body for `room`.
    pub(super) fn planning_view(&self, room: &Path, cx: &mut Context<Self>) -> AnyElement {
        self.planning_rooms_view(room, cx)
    }
}

mod words {
    use roomia_i18n::t;

    pub fn planning() -> &'static str {
        t("meeting.planning", "Planning")
    }
    pub fn open_planning() -> &'static str {
        t("meeting.open_planning", "Open Planning")
    }
    pub fn back_to_leader() -> &'static str {
        t("meeting.back_to_leader", "Back to leader")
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
}
