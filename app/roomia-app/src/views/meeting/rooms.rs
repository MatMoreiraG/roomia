//! Planning room list and overview: a left rail listing "All rooms" and each configured room slot,
//! paired with the overview page on the right ("In progress" and "Recent minutes").

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use chrono::Utc;
use gpui::{
    AnyElement, App, Context, Div, FontWeight, Global, InteractiveElement, IntoElement,
    KeyDownEvent, LineCap, LineJoin, MouseButton, ParentElement, PathBuilder, PathStyle,
    SharedString, StatefulInteractiveElement, StrokeOptions, Styled, Window, canvas, div, point,
    prelude::FluentBuilder, px, relative,
};
use roomia_core::meeting::{
    Meeting,
    slots::{Rooms, Slot},
};

use super::super::{
    RoomiaApp, hsla,
    widgets::{Icon, agent_icon, button, disabled, icon, note, quiet_button, wrapped_tip},
};
use crate::{
    state::icon_style,
    state::line_input::{self, Outcome},
    state::meeting::{
        ActiveView, Operation, PlanningTab, RoomEdit, RoomNameError, Selection, edited_room_names,
    },
    theme::{Color, Theme},
};

const RAIL_WIDTH_FRACTION: f32 = 0.20;
const RAIL_MIN_WIDTH: f32 = 124.0;
const OVERVIEW_MAX_WIDTH: f32 = 800.0;
const ROW_TEXT_MIN_WIDTH: f32 = 160.0;
const PAGE_ROWS: usize = 20;
/// The overview lists shown in pages, by the name used in their keys.
const RECENT: &str = "recent";
const DAMAGED: &str = "damaged";

/// The page shown of each paged overview list of a workspace room, from 0.
#[derive(Default)]
struct ListPages(HashMap<(PathBuf, &'static str), usize>);

impl Global for ListPages {}

/// The page to show of a list with `count` rows: the chosen one, or the last if the list shrank.
fn list_page(room: &Path, list: &'static str, count: usize, cx: &App) -> usize {
    cx.try_global::<ListPages>()
        .and_then(|pages| pages.0.get(&(room.to_owned(), list)).copied())
        .unwrap_or(0)
        .min(count.saturating_sub(1) / PAGE_ROWS)
}

impl RoomiaApp {
    /// Renders the Planning room rail on the left and the active Planning page on the right.
    pub(super) fn planning_rooms_view(&self, room: &Path, cx: &mut Context<Self>) -> AnyElement {
        let Some(tab) = self.meetings.tab(room) else {
            return div().flex_1().min_w_0().min_h_0().into_any_element();
        };
        let c = &self.theme.colors;
        let s = &self.theme.sizes;

        div()
            .id(SharedString::from(format!(
                "planning-rooms-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_row()
            .gap(px(s.pad))
            .border_t_1()
            .border_color(hsla(c.line))
            .child(self.planning_rail(room, tab, cx))
            .child(self.planning_right_pane(room, tab, cx))
            .into_any_element()
    }

    fn planning_rail(&self, room: &Path, tab: &PlanningTab, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;

        let overview_selected = matches!(tab.selection(), Selection::Overview);
        let room_path = room.to_owned();

        let all_rooms_btn = rail_button_shell(
            theme,
            SharedString::from(format!("planning-all-rooms-{}", room.display())),
            overview_selected,
        )
        .flex_none()
        .h(px(38.))
        .justify_center()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.))
                .child(planning_icon(PlanningIcon::Grid, 15., c.muted))
                .min_w_0()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(14.))
                        .text_color(hsla(if overview_selected { c.text } else { c.muted }))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(words::all_rooms()),
                ),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(tab) = this.meetings.tab_mut(&room_path)
                && tab.open_overview()
            {
                this.meetings.close_role(&room_path);
                cx.notify();
            }
        }));

        let mut rail = div()
            .id(SharedString::from(format!(
                "planning-rail-{}",
                room.display()
            )))
            .flex_none()
            .w(relative(RAIL_WIDTH_FRACTION))
            .min_w(px(RAIL_MIN_WIDTH))
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(6.))
            .pt(px(11.))
            .pr(px(10.))
            .border_r_1()
            .border_color(hsla(c.line))
            .overflow_y_scroll()
            .child(all_rooms_btn);

        let edit = tab.room_edit();
        for (index, slot) in tab.slots().iter().enumerate() {
            rail = match edit.filter(|edit| edit.target.as_deref() == Some(&slot.name)) {
                Some(edit) => rail.child(self.planning_room_field(room, edit, cx)),
                None => rail.child(self.planning_rail_slot(room, tab, index, slot, cx)),
            };
        }

        // The field for a new room follows the list. So does one whose room is gone, so that its
        // error can be read.
        let trailing = edit.filter(|edit| {
            edit.target
                .as_ref()
                .is_none_or(|target| tab.slots().iter().all(|slot| slot.name != *target))
        });
        if let Some(edit) = trailing {
            rail = rail.child(self.planning_room_field(room, edit, cx));
        } else if tab.can_configure_rooms() && !self.start_pending(room) {
            let room_path = room.to_owned();
            rail = rail.child(
                quiet_button(
                    theme,
                    SharedString::from(format!("planning-add-room-{}", room.display())),
                    words::add_room(),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_room_field(&room_path, None, window, cx);
                })),
            );
        } else if !tab.rooms().unreadable.is_empty() {
            rail = rail.child(note(theme, words::room_error(&RoomNameError::Unreadable)));
        }

        rail.into_any_element()
    }

    fn planning_rail_slot(
        &self,
        room: &Path,
        tab: &PlanningTab,
        index: usize,
        slot: &Slot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;

        let is_current = matches!(tab.selection(), Selection::Slot(name) if name == &slot.name);
        let live = slot.active.as_ref();
        let subtitle: SharedString = match live {
            Some(meeting) => words::round_topic(meeting.round(), meeting_headline(meeting)).into(),
            None => words::empty().into(),
        };
        let indicator = match live {
            Some(_) => status_dot(c.teal).into_any_element(),
            None => icon(Icon::Plus, 16., c.faint).into_any_element(),
        };
        let renamable = live.is_none()
            && tab.can_configure_rooms()
            && !self.start_pending(room)
            && !self.proposal_pending(room, &slot.name);
        // Rename shows while the card is hovered or the control has the keyboard. It is made
        // transparent, not invisible, so that Tab still reaches it.
        let group = SharedString::from(format!("planning-room-card-{index}-{}", room.display()));
        let rename = renamable.then(|| {
            let room_path = room.to_owned();
            let target = slot.name.clone();
            div()
                .id(SharedString::from(format!(
                    "planning-rename-{index}-{}",
                    room.display()
                )))
                .flex_none()
                .focusable()
                .tab_stop(true)
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.))
                .focus_visible(|style| style.opacity(1.))
                .tooltip(wrapped_tip(
                    words::rename_room().into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    theme.sizes.chair_tooltip_width,
                ))
                .child(icon(Icon::Gear, 13., c.faint))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_room_field(&room_path, Some(&target), window, cx);
                }))
        });
        let room_path = room.to_owned();
        let slot_name = slot.name.clone();

        rail_button_shell(
            theme,
            SharedString::from(format!("planning-slot-{index}-{}", room.display())),
            is_current,
        )
        .group(group)
        .flex_none()
        .min_h(px(64.))
        .justify_center()
        .py(px(11.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(9.))
                .min_w_0()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(14.))
                        .text_color(hsla(if is_current { c.text } else { c.muted }))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(slot.name.clone()),
                )
                .children(rename)
                .child(indicator),
        )
        .child(
            div()
                .text_size(px(12.))
                .line_height(px(12. * 1.42))
                .text_color(hsla(c.faint))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(subtitle),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(tab) = this.meetings.tab_mut(&room_path)
                && tab.select_slot(&slot_name)
            {
                this.meetings.close_role(&room_path);
                this.meetings.ensure_setup_ui(&room_path, cx);
                this.sync_planning_leader(&room_path);
                if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                    ui.clear_transient();
                }
                cx.notify();
            }
        }))
        .into_any_element()
    }

    fn start_pending(&self, room: &Path) -> bool {
        self.meetings
            .operations
            .is_pending(&Operation::Start(room.to_owned()))
    }

    /// The name field, in place of the renamed room's row or after the list.
    fn planning_room_field(
        &self,
        room: &Path,
        edit: &RoomEdit,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let (before, after) = edit.input.split();
        let shown = match (edit.saving, before.is_empty() && after.is_empty()) {
            (true, _) => format!("{before}{after}"),
            (false, true) => format!("▏{}", words::room_name()),
            (false, false) => format!("{before}▏{after}"),
        };
        let hint = if edit.saving {
            words::saving()
        } else {
            words::edit_hint()
        };
        let room_click = room.to_owned();
        let room_key = room.to_owned();

        let mut field = div()
            .id(SharedString::from(format!(
                "planning-room-name-{}",
                room.display()
            )))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(3.))
            .px(px(11.))
            .py(px(9.))
            .rounded(px(theme.radii.input))
            .border_1()
            .border_color(hsla(c.accent_2))
            .bg(hsla(c.raised))
            .cursor_text()
            .child(
                div()
                    .text_size(px(14.))
                    .text_color(hsla(c.ink))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(shown),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(hsla(c.faint))
                    .child(hint),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.focus_room_field(&room_click, window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.room_field_key(&room_key, event, cx);
            }));

        if let Some(error) = &edit.error {
            field = field.child(
                div()
                    .text_size(px(12.))
                    .text_color(hsla(c.bad))
                    .child(words::room_error(error)),
            );
        }
        if let Some(focus) = &self.meetings.name_focus {
            field = field.track_focus(focus);
        }
        field.into_any_element()
    }

    fn open_room_field(
        &mut self,
        room: &Path,
        target: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .meetings
            .tab_mut(room)
            .is_some_and(|tab| tab.begin_room_edit(target))
        {
            self.focus_room_field(room, window, cx);
        }
    }

    fn focus_room_field(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            ui.clear_transient();
        }
        self.meetings
            .name_focus
            .get_or_insert_with(|| cx.focus_handle())
            .focus(window, cx);
        cx.notify();
    }

    fn room_field_key(&mut self, room: &Path, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let m = &event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if key == "tab" {
            return;
        }
        let Some(tab) = self.meetings.tab_mut(room) else {
            return;
        };
        let Some(edit) = tab.room_edit_mut() else {
            return;
        };
        let outcome = if (m.control || m.platform) && key == "v" {
            let pasted = cx
                .read_clipboard(gpui::ClipboardKind::Standard)
                .and_then(|item| item.text());
            for ch in pasted.iter().flat_map(|text| text.chars()) {
                let ch = if ch.is_whitespace() { ' ' } else { ch };
                let mut buf = [0u8; 4];
                let text = ch.encode_utf8(&mut buf);
                edit.input.key(text, Some(text));
            }
            Outcome::Edited
        } else {
            let typed =
                line_input::typed(event.keystroke.key_char.as_deref(), m.control, m.platform);
            edit.input.key(key, typed)
        };
        match outcome {
            Outcome::Edited => edit.error = None,
            Outcome::Submit => self.save_room_field(room, cx),
            Outcome::Cancel => tab.cancel_room_edit(),
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn save_room_field(&mut self, room: &Path, cx: &mut Context<Self>) {
        let target = self
            .meetings
            .tab(room)
            .and_then(PlanningTab::room_edit)
            .and_then(|edit| edit.target.clone());
        let busy = self.start_pending(room)
            || target
                .as_deref()
                .is_some_and(|target| self.proposal_pending(room, target));
        let Some(tab) = self.meetings.tab_mut(room) else {
            return;
        };
        if busy {
            if let Some(edit) = tab.room_edit_mut() {
                edit.error = Some(RoomNameError::Busy);
            }
            return;
        }
        let Some((target, name)) = tab.begin_room_save() else {
            return;
        };
        let room_path = room.to_owned();
        let load_path = room_path.clone();
        let old = target.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { save_room_name(&load_path, target.as_deref(), &name) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (result, warning) = match result {
                    Ok((rooms, warning)) => (Ok(rooms), warning),
                    Err(error) => (Err(error), None),
                };
                // A finished proposal of the old name must not show on a later room with it.
                if result.is_ok()
                    && let Some(old) = old
                {
                    this.meetings.proposals.remove(&(room_path.clone(), old));
                }
                if let Some(tab) = this.meetings.tab_mut(&room_path) {
                    tab.finish_room_save(result);
                    if let Some(warning) = warning {
                        tab.set_room_warning(warning);
                    }
                }
                this.sync_planning_leader(&room_path);
                cx.notify();
            });
        });
        self.meetings.name_tasks.insert(room.to_owned(), task);
    }

    fn planning_right_pane(
        &self,
        room: &Path,
        tab: &PlanningTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match tab.active_view() {
            ActiveView::Overview => self.planning_overview(room, tab, cx),
            ActiveView::Setup { slot, draft, .. } => {
                self.planning_setup_view(room, slot, draft, cx)
            }
            ActiveView::Live { meeting, .. } => {
                self.planning_conversation(room, meeting, meeting_headline(meeting), cx)
            }
            ActiveView::Archive { meeting, .. } => self.planning_records_view(room, meeting, cx),
        }
    }

    fn planning_overview(
        &self,
        room: &Path,
        tab: &PlanningTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let available = tab.available_slot_count();
        let total = tab.slots().len();

        let mut header = div()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .min_w_0()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(s.h2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(words::rooms_title()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    // An unreadable room list has no slots to count.
                    .when(total > 0, |el| {
                        el.child(words::slots_available(available, total))
                    }),
            );

        // Nothing is known about the rooms before the first read.
        let loaded = tab.is_loaded();
        if !loaded {
            header = div()
                .text_size(px(s.h2))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.ink))
                .child(words::rooms_title());
        }

        if available > 0 {
            let room_path = room.to_owned();
            header = header.child(
                button(
                    theme,
                    SharedString::from(format!("planning-new-meeting-{}", room.display())),
                    words::new_meeting(),
                    true,
                )
                // The label is already in the button, so the icon is added after and shown first.
                .flex_row_reverse()
                .child(icon(Icon::Plus, 15., c.button_text))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(tab) = this.meetings.tab_mut(&room_path)
                        && tab.select_first_empty_slot().is_some()
                    {
                        this.meetings.ensure_setup_ui(&room_path, cx);
                        this.sync_planning_leader(&room_path);
                        if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                            ui.clear_transient();
                        }
                        cx.notify();
                    }
                })),
            );
        }

        let live_slots: Vec<(&str, &Meeting)> = tab
            .slots()
            .iter()
            .filter_map(|slot| slot.active.as_ref().map(|m| (slot.name.as_str(), m)))
            .collect();
        let overflow = tab.overflow();
        let live_count = live_slots.len() + overflow.len();

        let mut in_progress = div().flex().flex_col().child(
            div()
                .flex()
                .items_center()
                .gap(px(9.))
                .mt(px(26.))
                .mb(px(10.))
                .child(status_dot(c.teal))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(14.))
                        .text_color(hsla(c.text))
                        .child(words::in_progress()),
                )
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(live_count.to_string()),
                ),
        );

        if live_count == 0 {
            in_progress = in_progress.child(note(theme, words::none_in_progress()));
        } else {
            for (index, (slot_name, meeting)) in live_slots.into_iter().enumerate() {
                let meta = words::slot_round(slot_name, meeting.round());
                let room_path = room.to_owned();
                let target_slot = slot_name.to_owned();
                in_progress = in_progress.child(
                    self.meeting_row(
                        room,
                        SharedString::from(format!("planning-live-{index}-{}", room.display())),
                        meta,
                        meeting,
                        false,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && tab.select_slot(&target_slot)
                        {
                            cx.notify();
                        }
                    })),
                );
            }
            for (index, meeting) in overflow.iter().enumerate() {
                let meta = match meeting.slot() {
                    Some(slot_name) => words::slot_round(slot_name, meeting.round()),
                    None => words::round(meeting.round()),
                };
                let room_path = room.to_owned();
                let meeting_id = meeting.id().to_owned();
                in_progress = in_progress.child(
                    self.meeting_row(
                        room,
                        SharedString::from(format!("planning-overflow-{index}-{}", room.display())),
                        meta,
                        meeting,
                        false,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && tab.select_overflow(&meeting_id)
                        {
                            cx.notify();
                        }
                    })),
                );
            }
        }

        let recent = tab.filtered_recent();
        let mut recent_section = div().flex().flex_col().child(
            div()
                .flex()
                .items_center()
                .gap(px(9.))
                .mt(px(26.))
                .mb(px(10.))
                .child(planning_icon(PlanningIcon::Book, 15., c.text))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(14.))
                        .text_color(hsla(c.text))
                        .child(words::recent_minutes()),
                ),
        );

        if recent.is_empty() {
            recent_section = recent_section.child(note(theme, words::no_recent_minutes()));
        } else {
            let count = recent.len();
            let page = list_page(room, RECENT, count, cx);
            let rows = recent.into_iter().enumerate();
            for (index, meeting) in rows.skip(page * PAGE_ROWS).take(PAGE_ROWS) {
                let meta = match meeting.slot() {
                    Some(slot_name) => words::slot_ended(slot_name),
                    None => words::ended().to_owned(),
                };
                let room_path = room.to_owned();
                let meeting_id = meeting.id().to_owned();
                recent_section = recent_section.child(
                    self.meeting_row(
                        room,
                        SharedString::from(format!("planning-recent-{index}-{}", room.display())),
                        meta,
                        meeting,
                        true,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && tab.select_archive(&meeting_id)
                        {
                            cx.notify();
                        }
                    })),
                );
            }
            let labels = [words::newer(), words::older()];
            recent_section =
                recent_section.children(self.list_pager(room, RECENT, labels, page, count, cx));
        }

        let mut content = div()
            .w(relative(0.96))
            .px(px(6.))
            .py(px(20.))
            .max_w(px(OVERVIEW_MAX_WIDTH))
            .mx_auto()
            .flex()
            .flex_col()
            .child(header);

        if let Some(error) = tab.load_error() {
            let room_path = room.to_owned();
            content = content.child(
                div()
                    .pt(px(s.pad_small))
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.bad))
                            .child(error.to_owned()),
                    )
                    .child(
                        button(
                            theme,
                            SharedString::from(format!("planning-retry-{}", room.display())),
                            words::retry(),
                            false,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.refresh_planning(&room_path, cx);
                        })),
                    ),
            );
        }
        if let Some(warning) = tab.room_warning() {
            content = content.child(
                div()
                    .pt(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(warning.to_owned()),
            );
        }
        if self.meetings.nextest_hints.contains(room) {
            content = content.child(
                div()
                    .pt(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::nextest_hint()),
            );
        }

        if loaded {
            content = content.child(in_progress).child(recent_section);
        } else if tab.is_first_load() {
            content = content.child(note(theme, words::loading()));
        }

        let damaged = tab.damaged_records();
        if !damaged.is_empty() {
            let mut section = div().flex().flex_col().child(
                div()
                    .mt(px(26.))
                    .mb(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(14.))
                    .text_color(hsla(c.text))
                    .child(words::damaged_records(damaged.len())),
            );
            let count = damaged.len();
            let page = list_page(room, DAMAGED, count, cx);
            for record in damaged.into_iter().skip(page * PAGE_ROWS).take(PAGE_ROWS) {
                let problems = if record.problems.is_empty() {
                    words::unreadable().to_owned()
                } else {
                    record.problems.join("\n")
                };
                section = section.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .p(px(16.))
                        .mb(px(7.))
                        .rounded(px(theme.radii.button))
                        .bg(hsla(c.quiet))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(hsla(c.text))
                                .child(record.name),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(hsla(c.warn))
                                .child(problems),
                        ),
                );
            }
            let labels = [words::previous(), words::next()];
            section = section.children(self.list_pager(room, DAMAGED, labels, page, count, cx));
            content = content.child(section);
        }

        div()
            .id(SharedString::from(format!(
                "planning-overview-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .child(content)
            .into_any_element()
    }

    /// The page buttons and row range under a list of `count` rows, or nothing if one page holds
    /// them all. `labels` name the page before and the page after.
    fn list_pager(
        &self,
        room: &Path,
        list: &'static str,
        labels: [&'static str; 2],
        page: usize,
        count: usize,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if count <= PAGE_ROWS {
            return None;
        }
        let theme = &self.theme;
        let first = page * PAGE_ROWS;
        let last = count.min(first + PAGE_ROWS);
        let [before, after] = labels;
        let before = self.page_button(room, list, "before", before, page.checked_sub(1), cx);
        let next_page = (last < count).then_some(page + 1);
        let after = self.page_button(room, list, "after", after, next_page, cx);
        Some(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(theme.sizes.pad_small))
                .child(before)
                .child(note(theme, words::page_range(first + 1, last, count)))
                .child(after),
        )
    }

    /// A button that shows page `target` of `list`, disabled without one.
    fn page_button(
        &self,
        room: &Path,
        list: &'static str,
        side: &str,
        label: &'static str,
        target: Option<usize>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let element = button(
            theme,
            SharedString::from(format!("planning-{list}-{side}-{}", room.display())),
            label,
            false,
        );
        let Some(target) = target else {
            return disabled(element, theme, false);
        };
        let key = (room.to_owned(), list);
        element.on_click(cx.listener(move |_, _, _, cx| {
            cx.default_global::<ListPages>()
                .0
                .insert(key.clone(), target);
            cx.notify();
        }))
    }
}

/// Saves the new room list from a fresh read of it, then moves the renamed room's saved drafts
/// to the new name. The second value reports a draft that could not be moved.
fn save_room_name(
    room: &Path,
    target: Option<&str>,
    name: &str,
) -> Result<(Rooms, Option<String>), RoomNameError> {
    let failed = |error: anyhow::Error| RoomNameError::Failed(format!("{error:#}"));
    let rooms = Rooms::load(room).map_err(failed)?;
    let Some(names) = edited_room_names(&rooms, target, name)? else {
        return Ok((rooms, None));
    };
    Rooms::configure(room, &names).map_err(failed)?;
    let mut warning = None;
    if let Some(target) = target {
        for draft in rooms.drafts.iter().filter(|m| m.slot() == Some(target)) {
            if let Err(error) = Meeting::update(room, draft.id(), Utc::now(), |meeting| {
                meeting.select_slot(name)
            }) {
                warning = Some(format!("{error:#}"));
            }
        }
    }
    Ok((Rooms::load(room).map_err(failed)?, warning))
}

fn rail_button_shell(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    current: bool,
) -> gpui::Stateful<Div> {
    let c = &theme.colors;

    div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .gap(px(3.))
        .px(px(11.))
        .rounded(px(theme.radii.button))
        .border_1()
        .cursor_pointer()
        .when(current, |el| {
            el.border_color(hsla(c.accent_2)).bg(hsla(c.wash))
        })
        .when(!current, |el| {
            el.border_color(hsla(c.accent_2.alpha(0.0)))
                .bg(hsla(c.quiet))
                .hover(|style| style.bg(hsla(c.hover)))
        })
}

impl RoomiaApp {
    fn meeting_row(
        &self,
        room: &Path,
        id: impl Into<gpui::ElementId>,
        meta: String,
        meeting: &Meeting,
        ended: bool,
    ) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let catalog = self.meetings.catalog(room);
        let seats = meeting
            .leader()
            .into_iter()
            .chain(meeting.setup().guests.iter().map(|guest| &guest.runs_on));
        // On a narrow row the icons that do not fit wrap out of sight, so that the topic keeps
        // its room.
        let attendees = div()
            .min_w_0()
            .h(px(17.))
            .overflow_hidden()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(9.))
            .children(seats.map(|seat| {
                let program = catalog
                    .and_then(|catalog| catalog.find(&seat.account, seat.model.as_deref()))
                    .map_or(seat.account.as_str(), |entry| entry.program.as_str());
                agent_icon(
                    icon_style::icon(theme, &seat.account, program),
                    17.,
                    theme.tint(program),
                )
            }))
            .when(meeting.person_joined(), |row| {
                row.child(icon(Icon::Person, 15., c.muted))
            });
        let headline = meeting_headline(meeting).to_owned();
        let preview = meeting_preview(meeting);

        let mut body = div()
            .flex_1()
            .min_w(px(ROW_TEXT_MIN_WIDTH))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(12. * 1.42))
                    .text_color(hsla(c.muted))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(meta),
            )
            .child(
                div()
                    .text_size(px(15.))
                    .line_height(px(15. * 1.42))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(headline),
            );

        if let Some(preview) = preview {
            body = body.child(
                div()
                    .text_size(px(13.))
                    .line_height(px(13. * 1.42))
                    .text_color(hsla(c.muted))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(preview),
            );
        }

        div()
            .id(id)
            .w_full()
            .flex()
            .items_center()
            .gap(px(14.))
            .p(px(16.))
            .mb(px(7.))
            .rounded(px(theme.radii.button))
            .bg(hsla(c.quiet))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .child(
                div()
                    .flex_none()
                    .p(px(9.))
                    .rounded_full()
                    .bg(hsla(c.wash))
                    .child(planning_icon(
                        if ended {
                            PlanningIcon::Book
                        } else {
                            PlanningIcon::Chat
                        },
                        19.,
                        c.cyan,
                    )),
            )
            .child(body)
            .child(attendees)
            .child(
                div()
                    .flex_none()
                    .text_size(px(13.))
                    .line_height(px(13. * 1.42))
                    .text_color(hsla(c.blue))
                    .child(if ended {
                        words::minutes()
                    } else {
                        words::open()
                    }),
            )
            .child(planning_icon(PlanningIcon::Right, 14., c.muted))
    }
}

fn status_dot(color: Color) -> Div {
    div()
        .size(px(6.))
        .rounded_full()
        .flex_none()
        .bg(hsla(color))
}

pub(super) enum PlanningIcon {
    Grid,
    Book,
    Chat,
    Right,
}

pub(super) fn planning_icon(kind: PlanningIcon, size: f32, color: Color) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = size / 24.;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let width = 1.7 * unit;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            match kind {
                PlanningIcon::Grid => {
                    for (x, y) in [(4., 4.), (14., 4.), (4., 14.), (14., 14.)] {
                        p.move_to(o(x, y));
                        p.line_to(o(x + 6., y));
                        p.line_to(o(x + 6., y + 6.));
                        p.line_to(o(x, y + 6.));
                        p.line_to(o(x, y));
                    }
                }
                PlanningIcon::Right => {
                    p.move_to(o(9., 6.));
                    p.line_to(o(15., 12.));
                    p.line_to(o(9., 18.));
                }
                PlanningIcon::Book => {
                    p.move_to(o(12., 6.));
                    p.curve_to(o(2., 5.), o(8., 3.));
                    p.line_to(o(2., 19.));
                    p.curve_to(o(12., 20.), o(8., 17.));
                    p.curve_to(o(22., 19.), o(16., 17.));
                    p.line_to(o(22., 5.));
                    p.curve_to(o(12., 6.), o(16., 3.));
                    p.line_to(o(12., 20.));
                }
                PlanningIcon::Chat => {
                    p.move_to(o(6., 4.));
                    p.line_to(o(18., 4.));
                    p.curve_to(o(21., 7.), o(21., 4.));
                    p.line_to(o(21., 16.));
                    p.curve_to(o(18., 18.), o(21., 18.));
                    p.line_to(o(9., 18.));
                    p.line_to(o(4., 21.));
                    p.line_to(o(4., 7.));
                    p.curve_to(o(6., 4.), o(4., 4.));
                    p.move_to(o(8., 9.));
                    p.line_to(o(17., 9.));
                    p.move_to(o(8., 13.));
                    p.line_to(o(13., 13.));
                }
            }
            if let Ok(path) = p.build() {
                window.paint_path(path, hsla(color));
            }
        },
    )
    .size(px(size))
    .flex_none()
}

fn meeting_headline(meeting: &Meeting) -> &str {
    let topic = meeting.topic().trim();
    if !topic.is_empty() {
        return topic;
    }
    let title = meeting.title().trim();
    if !title.is_empty() {
        return title;
    }
    meeting.id()
}

fn meeting_preview(meeting: &Meeting) -> Option<String> {
    meeting
        .plan()
        .and_then(|plan| plain_preview(&plan.decision))
        .or_else(|| {
            meeting
                .turns()
                .iter()
                .rev()
                .find_map(|turn| plain_preview(&turn.text))
        })
        .or_else(|| minutes_preview(meeting.minutes()))
}

/// The first line of the minutes that says more than the row already shows: the topic and the
/// participants are passed over.
fn minutes_preview(minutes: &str) -> Option<String> {
    let mut passed_over = false;
    minutes.lines().find_map(|line| {
        if let Some(section) = line.trim().strip_prefix("## ") {
            passed_over = matches!(section, "Topic" | "Participants");
        }
        if passed_over {
            None
        } else {
            plain_preview(line)
        }
    })
}

/// `text` on one line, without Markdown headings, list markers or emphasis; `None` if nothing
/// else is left.
fn plain_preview(text: &str) -> Option<String> {
    let words: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| {
            let rest = line.trim_start_matches('#');
            rest.len() == line.len() || !(rest.is_empty() || rest.starts_with(char::is_whitespace))
        })
        .flat_map(|line| line.strip_prefix("- ").unwrap_or(line).split_whitespace())
        .collect();
    let joined = words.join(" ").replace("**", "");
    let plain = joined.trim_matches('_');
    (!plain.is_empty()).then(|| plain.to_owned())
}

mod words {
    use roomia_i18n::t;

    use crate::state::meeting::RoomNameError;

    pub fn loading() -> &'static str {
        t("meeting.rooms_loading", "Loading meeting rooms…")
    }
    pub fn nextest_hint() -> String {
        t(
            "meeting.nextest_hint",
            "Optional: cargo-nextest runs the merge gate's tests side by side. It is missing or too old. Install it with: {command}",
        )
        .replace("{command}", roomia_core::test_runner::NEXTEST_INSTALL)
    }
    pub fn damaged_records(count: usize) -> String {
        t("meeting.damaged_records", "Damaged records ({count})")
            .replace("{count}", &count.to_string())
    }
    pub fn unreadable() -> &'static str {
        t("meeting.damaged_unreadable", "This file cannot be read.")
    }
    pub fn add_room() -> &'static str {
        t("meeting.room_add", "Add room")
    }
    pub fn rename_room() -> &'static str {
        t("meeting.room_rename", "Rename room")
    }
    pub fn room_name() -> &'static str {
        t("meeting.room_name", "Room name")
    }
    pub fn edit_hint() -> &'static str {
        t("meeting.room_edit_hint", "Enter saves · Esc cancels")
    }
    pub fn saving() -> &'static str {
        t("meeting.room_saving", "Saving…")
    }
    pub fn room_error(error: &RoomNameError) -> String {
        match error {
            RoomNameError::Empty => t("meeting.room_name_empty", "Enter a room name.").to_owned(),
            RoomNameError::Duplicate => {
                t("meeting.room_name_taken", "Another room has that name.").to_owned()
            }
            RoomNameError::Occupied(room) => {
                t("meeting.room_occupied", "{room} is occupied.").replace("{room}", room)
            }
            RoomNameError::Missing(room) => {
                t("meeting.room_missing", "{room} no longer exists.").replace("{room}", room)
            }
            RoomNameError::Unreadable => t(
                "meeting.room_unreadable",
                "Rooms cannot change while a record is unreadable.",
            )
            .to_owned(),
            RoomNameError::Busy => t(
                "meeting.room_busy",
                "Wait for the meeting request to finish.",
            )
            .to_owned(),
            RoomNameError::Failed(error) => error.clone(),
        }
    }

    pub fn all_rooms() -> &'static str {
        t("meeting.all_rooms", "All rooms")
    }
    pub fn empty() -> &'static str {
        t("meeting.empty", "Empty")
    }
    pub fn round_topic(n: u32, topic: &str) -> String {
        t("meeting.round_topic", "Round {n} · {topic}")
            .replace("{n}", &n.to_string())
            .replace("{topic}", topic)
    }
    pub fn rooms_title() -> &'static str {
        t("meeting.rooms_title", "Meeting rooms")
    }
    pub fn slots_available(available: usize, total: usize) -> String {
        t(
            "meeting.slots_available",
            "{available} of {total} available",
        )
        .replace("{available}", &available.to_string())
        .replace("{total}", &total.to_string())
    }
    pub fn new_meeting() -> &'static str {
        t("meeting.new_meeting", "New meeting")
    }
    pub fn in_progress() -> &'static str {
        t("meeting.in_progress_title", "In progress")
    }
    pub fn newer() -> &'static str {
        t("meeting.recent_newer", "Newer")
    }
    pub fn older() -> &'static str {
        t("meeting.recent_older", "Older")
    }
    pub fn previous() -> &'static str {
        t("meeting.damaged_previous", "Previous")
    }
    pub fn next() -> &'static str {
        t("meeting.damaged_next", "Next")
    }
    pub fn retry() -> &'static str {
        t("meeting.rooms_retry", "Retry")
    }
    pub fn page_range(first: usize, last: usize, total: usize) -> String {
        t("meeting.recent_range", "{first}–{last} of {total}")
            .replace("{first}", &first.to_string())
            .replace("{last}", &last.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn none_in_progress() -> &'static str {
        t("meeting.none_in_progress", "No meetings in progress.")
    }
    pub fn recent_minutes() -> &'static str {
        t("meeting.recent_minutes", "Recent minutes")
    }
    pub fn no_recent_minutes() -> &'static str {
        t("meeting.no_recent_minutes", "No recent minutes.")
    }
    pub fn slot_round(slot: &str, n: u32) -> String {
        t("meeting.slot_round", "{slot} · Round {n}")
            .replace("{slot}", slot)
            .replace("{n}", &n.to_string())
    }
    pub fn round(n: u32) -> String {
        t("meeting.round", "Round {n}").replace("{n}", &n.to_string())
    }
    pub fn slot_ended(slot: &str) -> String {
        t("meeting.slot_ended", "{slot} · Ended").replace("{slot}", slot)
    }
    pub fn ended() -> &'static str {
        t("meeting.ended", "Ended")
    }
    pub fn open() -> &'static str {
        t("meeting.open", "Open")
    }
    pub fn minutes() -> &'static str {
        t("meeting.minutes", "Minutes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_have_no_markdown_markers() {
        assert_eq!(
            plain_preview("## Decision\n- **Ship** the app\nfirst").as_deref(),
            Some("Ship the app first")
        );
        assert_eq!(
            plain_preview("#12 is still open").as_deref(),
            Some("#12 is still open")
        );
        assert_eq!(plain_preview("# Minutes: Atlas\n"), None);
    }

    #[test]
    fn minutes_preview_passes_over_the_title_topic_and_participants() {
        let minutes = "# Minutes: Atlas\n\n## Topic\n\nShip it?\n\n## Participants\n\n\
                       - Person\n\n## Round 1\n\n_Round incomplete._\n";
        assert_eq!(
            minutes_preview(minutes).as_deref(),
            Some("Round incomplete.")
        );
        assert_eq!(minutes_preview("# Minutes\n\n## Topic\n\nShip it?\n"), None);
    }
}
