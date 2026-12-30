//! Planning view inside a leader pane: entered from the compact "Planning" control beside the
//! Chat/Terminal toggle. Entering always starts at the room list (`Selection::Overview`) held by
//! [`crate::state::meeting::PlanningTab`].

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};

use super::{RoomiaApp, hsla, widgets::wrapped_tip};
use crate::state::meeting::{ActiveView, PlanningTab};

/// Per-room Planning view state for the leader panes.
#[derive(Default)]
pub(super) struct MeetingViews {
    /// Rooms whose leader pane currently shows the Planning view.
    open: HashSet<PathBuf>,
    /// Pure Planning tab state per workspace room.
    tabs: HashMap<PathBuf, PlanningTab>,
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
    }

    pub(super) fn leave(&mut self, room: &Path) -> bool {
        self.open.remove(room)
    }

    pub(super) fn tab(&self, room: &Path) -> Option<&PlanningTab> {
        self.tabs.get(room)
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
        }
        if self.shell.selected() == Some(room) {
            self.focus_leader_pane(window, cx);
        }
        cx.notify();
    }

    /// The Planning view body for `room`. Until the room list view exists, renders a placeholder
    /// for `ActiveView::Overview` from [`PlanningTab`].
    pub(super) fn planning_view(&self, room: &Path, _cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let title = match self.meetings.tab(room).map(PlanningTab::active_view) {
            Some(ActiveView::Overview) | None => words::all_rooms(),
            _ => words::planning(),
        };
        div()
            .id(SharedString::from(format!(
                "planning-placeholder-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(s.icon_gap))
            .p(px(s.pad))
            .text_color(hsla(c.faint))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(c.muted))
                    .child(title),
            )
            .child(words::room_list_placeholder())
            .into_any_element()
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
    pub fn all_rooms() -> &'static str {
        t("meeting.all_rooms", "All rooms")
    }
    pub fn room_list_placeholder() -> &'static str {
        t(
            "meeting.room_list_placeholder",
            "The Planning room list will appear here.",
        )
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
