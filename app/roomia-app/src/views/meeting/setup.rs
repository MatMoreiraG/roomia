//! Meeting setup page (plan row M06): compact configuration form for an empty meeting room slot.
//!
//! Layout:
//! - Topic single-line input
//! - Fixed room leader display
//! - Guest list (1 to 3 guests) with compact Account / Model / Effort selectors on one row
//!   (unavailable choices stay visible and disabled with their reason) and add/remove controls
//! - Instructions button per guest, opening the editor in [`super::instructions`]
//! - "Include me" checkbox and Start button (disabled with its reason until valid)

use std::{path::Path, sync::Arc};

use chrono::{Local, Utc};
use gpui::{
    AnyElement, Context, Div, ElementId, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, deferred, div, prelude::FluentBuilder, px,
};
use roomia_core::{
    adapter::Effort,
    instances::Agent,
    meeting::{Actor, Guest, MAX_GUESTS, Meeting, Status, slots::Rooms, validate::Participant},
    roles,
    room::Room,
    route,
    settings::ModelPermission,
};

use super::{
    super::{
        Details, RoomiaApp, hsla,
        widgets::{Icon, button, icon, menu_card, note, wrapped_tip},
    },
    instructions::InstructionsEditor,
    proposal::words::start_waits,
};
use crate::{
    state::{
        line_input::{self, LineInput, Outcome},
        meeting::{SetupDraft, StartBlocker},
        meeting_catalog::{
            self, Availability, EffortOption, ParticipantCatalog, ParticipantOption, SeatRejection,
        },
        room::Leader,
    },
    theme::Theme,
};

const SETUP_MAX_WIDTH: f32 = 760.0;
const QUIET_ALPHA: f32 = 0.06;
const DISABLED_ALPHA: f32 = 0.04;
const ACCOUNT_COL_MIN: f32 = 112.0;
const MODEL_COL_MIN: f32 = 168.0;
const EFFORT_COL_MIN: f32 = 88.0;

/// Which selector dropdown on a guest row is currently open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SelectorKind {
    Account,
    Model,
    Effort,
}

/// Transient UI state for one room's meeting setup form.
pub(super) struct SetupUiState {
    pub focus: FocusHandle,
    pub topic_input: LineInput,
    pub topic_slot: Option<String>,
    pub topic_focused: bool,
    pub open_menu: Option<(u8, SelectorKind)>,
    pub starting: bool,
    pub start_error: Option<String>,
    pub instructions: Option<InstructionsEditor>,
}

impl SetupUiState {
    pub(super) fn new(focus: FocusHandle) -> Self {
        Self {
            focus,
            topic_input: LineInput::default(),
            topic_slot: None,
            topic_focused: false,
            open_menu: None,
            starting: false,
            start_error: None,
            instructions: None,
        }
    }

    pub(super) fn clear_transient(&mut self) {
        self.topic_focused = false;
        self.open_menu = None;
        self.start_error = None;
        self.instructions = None;
    }

    pub(super) fn sync_topic(&mut self, slot: &str, topic: &str) {
        let switched_slot = self.topic_slot.as_deref() != Some(slot);
        if switched_slot || (!self.topic_focused && self.topic_input.text() != topic) {
            self.topic_input = LineInput::new(topic);
            self.topic_slot = Some(slot.to_owned());
            if switched_slot {
                self.topic_focused = false;
                self.open_menu = None;
                self.start_error = None;
            }
        }
    }
}

impl RoomiaApp {
    /// Renders the compact meeting setup page for an empty configured room slot.
    pub(super) fn planning_setup_view(
        &self,
        room: &Path,
        slot: &str,
        draft: &SetupDraft,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;

        let empty_catalog = ParticipantCatalog::default();
        let catalog = self.meetings.catalog(room).unwrap_or(&empty_catalog);
        let ui = self.meetings.setup_ui(room);

        let room_leader = match self.pane_details(room) {
            Some(Details::Ready(details)) => Some(&details.leader),
            _ => None,
        };
        let pending = self.proposal_pending(room, slot);
        let blocker = if pending {
            Some(start_waits().to_owned())
        } else {
            start_block_reason(draft, catalog)
        };
        let starting = ui.is_some_and(|state| state.starting);
        let start_error = ui.and_then(|state| state.start_error.as_deref());
        let open_menu = ui.and_then(|state| state.open_menu);

        // Header: slot name + subtle draft/proposed status pill.
        let status_badge = match draft.status {
            Some(Status::Proposed) => Some(words::status_proposed()),
            Some(Status::Draft) => Some(words::status_draft()),
            _ => None,
        };
        let header = div()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .min_w_0()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(s.text_title))
                    .text_color(hsla(c.text))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(slot.to_owned()),
            )
            .when_some(status_badge, |el, label| {
                el.child(
                    div()
                        .flex_none()
                        .px(px(s.pad_small * 0.75))
                        .py(px(s.tiny * 0.5))
                        .rounded(px(theme.radii.pill))
                        .bg(hsla(c.text.alpha(QUIET_ALPHA)))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(label),
                )
            });

        // Topic input row.
        let topic_section = self.setup_topic_field(room, slot, draft, ui, cx);

        // Fixed leader row.
        let leader_section = self.setup_leader_row(draft, room_leader);

        // Guest list section.
        let guests_section = self.setup_guests_section(room, slot, draft, catalog, open_menu, cx);

        // Footer: "Include me" checkbox + Start button & reason.
        let footer = self.setup_footer(room, slot, draft, blocker.as_deref(), starting, cx);

        let mut content = div()
            .w_full()
            .max_w(px(SETUP_MAX_WIDTH))
            .mx_auto()
            .flex()
            .flex_col()
            .gap(px(s.pad))
            .child(header)
            .child(inert(topic_section, pending))
            .child(leader_section)
            .child(guests_section)
            .child(footer);

        if let Some(error) = start_error {
            content = content.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.to_owned()),
            );
        }

        let room_bg = room.to_owned();
        let page = div()
            .id(SharedString::from(format!(
                "planning-setup-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad))
            .py(px(s.pad))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if let Some(ui) = this.meetings.setup_ui_mut(&room_bg)
                        && (ui.open_menu.is_some() || ui.topic_focused)
                    {
                        ui.open_menu = None;
                        ui.topic_focused = false;
                        cx.notify();
                    }
                }),
            )
            .child(content);

        // The dialog is a sibling of the page so that it stays put while the page scrolls.
        div()
            .relative()
            .flex_1()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .child(page)
            .children(self.setup_instructions_dialog(room, slot, draft, cx))
            .into_any_element()
    }

    fn setup_topic_field(
        &self,
        room: &Path,
        slot: &str,
        draft: &SetupDraft,
        ui: Option<&SetupUiState>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;

        let focused = ui
            .is_some_and(|state| state.topic_focused && state.topic_slot.as_deref() == Some(slot));
        let (before, after) = match ui {
            Some(state) if state.topic_slot.as_deref() == Some(slot) => state.topic_input.split(),
            _ => (draft.topic.clone(), String::new()),
        };
        let empty = before.is_empty() && after.is_empty();
        let shown = match (focused, empty) {
            (true, _) => format!("{before}▏{after}"),
            (false, true) => words::topic_placeholder().to_owned(),
            (false, false) => format!("{before}{after}"),
        };

        let room_click = room.to_owned();
        let slot_click = slot.to_owned();
        let room_key = room.to_owned();
        let slot_key = slot.to_owned();

        let mut field = div()
            .id(SharedString::from(format!(
                "planning-setup-topic-{}",
                room.display()
            )))
            .w_full()
            .h(px(s.button + s.small + s.tiny))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .bg(hsla(c.text.alpha(QUIET_ALPHA)))
            .cursor_text()
            .text_size(px(s.text))
            .text_color(hsla(if empty && !focused { c.faint } else { c.text }))
            .child(shown)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    let topic = this
                        .meetings
                        .tab(&room_click)
                        .and_then(|tab| tab.draft(&slot_click))
                        .map(|d| d.topic.clone())
                        .unwrap_or_default();
                    let ui = this.meetings.ensure_setup_ui(&room_click, cx);
                    ui.sync_topic(&slot_click, &topic);
                    ui.open_menu = None;
                    ui.topic_focused = true;
                    ui.focus.focus(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.setup_topic_key(&room_key, &slot_key, event, cx);
            }));

        if let Some(state) = ui {
            field = field.track_focus(&state.focus);
        }

        div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(section_label(theme, words::topic()))
            .child(field)
    }

    fn setup_topic_key(
        &mut self,
        room: &Path,
        slot: &str,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        if self.proposal_pending(room, slot) {
            return;
        }
        let current_topic = self
            .meetings
            .tab(room)
            .and_then(|tab| tab.draft(slot))
            .map(|d| d.topic.clone())
            .unwrap_or_default();
        let m = &event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();

        // Handle clipboard paste for single-line topic input.
        if (m.control || m.platform) && key == "v" {
            if let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let ui = self.meetings.ensure_setup_ui(room, cx);
                ui.sync_topic(slot, &current_topic);
                for ch in pasted.chars() {
                    let mapped = if matches!(ch, '\n' | '\r' | '\t') {
                        ' '
                    } else if ch.is_control() {
                        continue;
                    } else {
                        ch
                    };
                    let mut buf = [0u8; 4];
                    let text = mapped.encode_utf8(&mut buf);
                    ui.topic_input.key(text, Some(text));
                }
                let updated = ui.topic_input.text();
                ui.start_error = None;
                if let Some(draft) = self
                    .meetings
                    .tab_mut(room)
                    .and_then(|tab| tab.draft_mut(slot))
                {
                    draft.set_topic(updated);
                }
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }

        let typed = line_input::typed(event.keystroke.key_char.as_deref(), m.control, m.platform);
        let ui = self.meetings.ensure_setup_ui(room, cx);
        ui.sync_topic(slot, &current_topic);
        let outcome = ui.topic_input.key(key, typed);
        match outcome {
            Outcome::Edited => {
                let updated = ui.topic_input.text();
                ui.start_error = None;
                if let Some(draft) = self
                    .meetings
                    .tab_mut(room)
                    .and_then(|tab| tab.draft_mut(slot))
                {
                    draft.set_topic(updated);
                }
            }
            Outcome::Submit | Outcome::Cancel => {
                ui.topic_focused = false;
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn setup_leader_row(&self, draft: &SetupDraft, room_leader: Option<&Leader>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;

        let (leader_text, is_missing) = match (&draft.leader, room_leader) {
            (Some(seat), Some(Leader::Configured { account, program }))
                if account == &seat.account && program != account =>
            {
                (format!("{} ({program})", seat.account), false)
            }
            (Some(seat), _) => {
                let mut label = seat.account.clone();
                if let Some(model) = &seat.model {
                    label.push_str(" · ");
                    label.push_str(model);
                }
                if let Some(effort) = seat.effort {
                    label.push_str(" · ");
                    label.push_str(effort.name());
                }
                (label, false)
            }
            (None, Some(Leader::Problem(problem))) => (problem.clone(), true),
            (None, _) => (words::leader_none().to_owned(), true),
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad_small))
            .py(px(s.small + s.tiny))
            .rounded(px(theme.radii.row))
            .bg(hsla(c.text.alpha(QUIET_ALPHA)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(s.text_small))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(hsla(c.muted))
                            .child(words::leader()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(s.text_label))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(hsla(if is_missing { c.bad } else { c.text }))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(leader_text),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::leader_fixed()),
            )
    }

    fn setup_guests_section(
        &self,
        room: &Path,
        slot: &str,
        draft: &SetupDraft,
        catalog: &ParticipantCatalog,
        open_menu: Option<(u8, SelectorKind)>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;

        let pending = self.proposal_pending(room, slot);
        let at_limit = draft.guests.len() >= MAX_GUESTS;
        let has_selectable = catalog.selectable().next().is_some();
        let can_add = !at_limit && has_selectable && !pending;
        let add_tip = if at_limit {
            Some(words::guests_limit_reached(MAX_GUESTS))
        } else if !has_selectable {
            Some(words::guests_none_available().to_owned())
        } else {
            None
        };

        let room_add = room.to_owned();
        let slot_add = slot.to_owned();
        let add_btn = div()
            .id(SharedString::from(format!(
                "planning-setup-add-guest-{}",
                room.display()
            )))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .h(px(s.button + s.tiny))
            .px(px(s.pad_small))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if can_add { c.line } else { c.line_soft }))
            .text_size(px(s.text_small))
            .font_weight(FontWeight::MEDIUM)
            .text_color(hsla(if can_add { c.text } else { c.faint }))
            .when(can_add, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.setup_add_guest(&room_add, &slot_add, cx);
                    }))
            })
            .when_some(add_tip, |el, tip| {
                el.tooltip(wrapped_tip(
                    tip.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
            })
            .child(icon(
                Icon::Plus,
                s.icon_small,
                if can_add { c.text } else { c.faint },
            ))
            .child(words::add_guest());

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .child(section_label(theme, words::guests()))
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(words::guests_count(draft.guests.len(), MAX_GUESTS)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(add_btn)
                    .child(self.proposal_button(room, slot, draft, cx)),
            );

        let mut list = div().flex().flex_col().gap(px(s.small));

        if draft.guests.is_empty() {
            let empty_text = if has_selectable {
                words::guests_empty(MAX_GUESTS)
            } else {
                words::guests_none_available().to_owned()
            };
            list = list.child(note(theme, empty_text));
        } else {
            for guest in &draft.guests {
                list = list.child(self.setup_guest_row(room, slot, guest, catalog, open_menu, cx));
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .child(header)
            .children(self.proposal_status(room, slot, draft, cx))
            .child(inert(list, pending))
    }

    fn setup_guest_row(
        &self,
        room: &Path,
        slot: &str,
        guest: &Guest,
        catalog: &ParticipantCatalog,
        open_menu: Option<(u8, SelectorKind)>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let seat = guest.seat;

        let validation = catalog.validate_seat(&guest.runs_on);
        let current_entry = catalog.find(&guest.runs_on.account, guest.runs_on.model.as_deref());

        let account_selector = self.setup_account_selector(
            room,
            slot,
            guest,
            catalog,
            open_menu == Some((seat, SelectorKind::Account)),
            cx,
        );
        let model_selector = self.setup_model_selector(
            room,
            slot,
            guest,
            catalog,
            current_entry,
            open_menu == Some((seat, SelectorKind::Model)),
            cx,
        );
        let effort_selector = self.setup_effort_selector(
            room,
            slot,
            guest,
            current_entry,
            open_menu == Some((seat, SelectorKind::Effort)),
            cx,
        );

        let room_rm = room.to_owned();
        let slot_rm = slot.to_owned();
        let remove_btn = div()
            .id(SharedString::from(format!(
                "planning-setup-remove-{seat}-{}",
                room.display()
            )))
            .flex_none()
            .size(px(s.button + s.small))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme.radii.button))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .tooltip(wrapped_tip(
                words::remove_guest().into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.setup_remove_guest(&room_rm, &slot_rm, seat, cx);
            }))
            .child(icon(Icon::Close, s.icon_small, c.muted));

        let row = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.small))
            .p(px(s.small))
            .rounded(px(theme.radii.row))
            .bg(hsla(c.text.alpha(QUIET_ALPHA)))
            .child(
                div()
                    .flex_none()
                    .w(px(22.0))
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(c.faint))
                    .child(format!("#{seat}")),
            )
            .child(account_selector)
            .child(model_selector)
            .child(effort_selector)
            .child(self.setup_instructions_button(room, slot, guest, cx))
            .child(remove_btn);

        let mut container = div().flex().flex_col().gap(px(s.tiny)).child(row);

        if let Err(rejection) = validation {
            container = container.child(
                div()
                    .pl(px(s.pad))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(seat_rejection_reason(&rejection)),
            );
        }

        container
    }

    fn setup_account_selector(
        &self,
        room: &Path,
        slot: &str,
        guest: &Guest,
        catalog: &ParticipantCatalog,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let seat = guest.seat;
        let current_account = guest.runs_on.account.clone();
        let has_error = matches!(
            catalog.validate_seat(&guest.runs_on),
            Err(SeatRejection::UnknownAccount)
        );

        let room_toggle = room.to_owned();
        let trigger = selector_trigger(
            theme,
            SharedString::from(format!("setup-account-{seat}-{}", room.display())),
            &current_account,
            open,
            has_error,
            true,
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| {
            this.setup_toggle_menu(&room_toggle, seat, SelectorKind::Account, cx);
        }));

        let menu = open.then(|| {
            let accounts = catalog.accounts();
            let mut card = menu_card(
                theme,
                SharedString::from(format!("setup-account-menu-{seat}-{}", room.display())),
            )
            .right_auto()
            .min_w_full()
            .whitespace_nowrap();

            for (index, account) in accounts.into_iter().enumerate() {
                let selectable = catalog
                    .for_account(account)
                    .any(ParticipantOption::is_selectable);
                let selected = account == current_account;
                let row_id = ElementId::NamedInteger(
                    SharedString::from(format!("setup-acc-{seat}-{}", room.display())),
                    index as u64,
                );
                if selectable {
                    let room_pick = room.to_owned();
                    let slot_pick = slot.to_owned();
                    let picked_account = account.to_owned();
                    card = card.child(
                        div()
                            .id(row_id)
                            .flex_none()
                            .px(px(s.pad_small))
                            .py(px(s.tiny))
                            .cursor_pointer()
                            .text_size(px(s.text_label))
                            .text_color(hsla(if selected { c.accent_2 } else { c.text }))
                            .when(selected, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.setup_pick_account(
                                    &room_pick,
                                    &slot_pick,
                                    seat,
                                    &picked_account,
                                    cx,
                                );
                            }))
                            .child(account.to_owned()),
                    );
                } else {
                    let reason = account_unavailability_reason(catalog, account);
                    card = card.child(disabled_menu_row(theme, row_id, account, &reason));
                }
            }
            deferred(card).with_priority(1)
        });

        div()
            .relative()
            .flex_1()
            .min_w(px(ACCOUNT_COL_MIN))
            .child(trigger)
            .when_some(menu, |el, card| el.child(card))
    }

    #[allow(clippy::too_many_arguments)]
    fn setup_model_selector(
        &self,
        room: &Path,
        slot: &str,
        guest: &Guest,
        catalog: &ParticipantCatalog,
        current_entry: Option<&ParticipantOption>,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let seat = guest.seat;
        let entries: Vec<&ParticipantOption> =
            catalog.for_account(&guest.runs_on.account).collect();

        let shown_label: String = match current_entry {
            Some(entry) if entry.model.is_some() => entry.label.clone(),
            Some(_) => words::default_model().to_owned(),
            None => guest
                .runs_on
                .model
                .clone()
                .unwrap_or_else(|| words::default_model().to_owned()),
        };

        let only_default =
            entries.len() <= 1 && entries.first().is_none_or(|entry| entry.model.is_none());
        let has_error = matches!(
            catalog.validate_seat(&guest.runs_on),
            Err(SeatRejection::UnknownModel
                | SeatRejection::ModelBlocked
                | SeatRejection::Unavailable(_))
        );

        let room_toggle = room.to_owned();
        let trigger = selector_trigger(
            theme,
            SharedString::from(format!("setup-model-{seat}-{}", room.display())),
            &shown_label,
            open && !only_default,
            has_error,
            !only_default,
        )
        .when(!only_default, |el| {
            el.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.setup_toggle_menu(&room_toggle, seat, SelectorKind::Model, cx);
                }))
        });

        let menu = (open && !only_default).then(|| {
            let mut card = menu_card(
                theme,
                SharedString::from(format!("setup-model-menu-{seat}-{}", room.display())),
            )
            .right_auto()
            .min_w_full()
            .whitespace_nowrap();

            for (index, entry) in entries.iter().enumerate() {
                let label = if entry.model.is_some() {
                    entry.label.as_str()
                } else {
                    words::default_model()
                };
                let selected = entry.model == guest.runs_on.model;
                let row_id = ElementId::NamedInteger(
                    SharedString::from(format!("setup-mdl-{seat}-{}", room.display())),
                    index as u64,
                );
                if entry.is_selectable() {
                    let room_pick = room.to_owned();
                    let slot_pick = slot.to_owned();
                    let picked_model = entry.model.clone();
                    let degraded = match &entry.availability {
                        Availability::Degraded { provider } => {
                            Some(words::reason_degraded(provider))
                        }
                        _ => None,
                    };
                    card = card.child(
                        div()
                            .id(row_id)
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(s.pad_small))
                            .px(px(s.pad_small))
                            .py(px(s.tiny))
                            .cursor_pointer()
                            .text_size(px(s.text_label))
                            .text_color(hsla(if selected { c.accent_2 } else { c.text }))
                            .when(selected, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.setup_pick_model(
                                    &room_pick,
                                    &slot_pick,
                                    seat,
                                    picked_model.as_deref(),
                                    cx,
                                );
                            }))
                            .child(label.to_owned())
                            .when_some(degraded, |el, note_text| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.warn))
                                        .child(note_text),
                                )
                            }),
                    );
                } else {
                    let reason = participant_unavailability_reason(entry);
                    card = card.child(disabled_menu_row(theme, row_id, label, &reason));
                }
            }
            deferred(card).with_priority(1)
        });

        div()
            .relative()
            .flex_grow(2.0)
            .flex_shrink(1.0)
            .flex_basis(px(MODEL_COL_MIN))
            .min_w(px(MODEL_COL_MIN))
            .child(trigger)
            .when_some(menu, |el, card| el.child(card))
    }

    fn setup_effort_selector(
        &self,
        room: &Path,
        slot: &str,
        guest: &Guest,
        current_entry: Option<&ParticipantOption>,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let seat = guest.seat;

        let takes_effort = current_entry.is_some_and(ParticipantOption::takes_effort);
        if !takes_effort {
            let pill = selector_trigger(
                theme,
                SharedString::from(format!("setup-effort-{seat}-{}", room.display())),
                words::no_effort(),
                false,
                false,
                false,
            )
            .tooltip(wrapped_tip(
                words::effort_not_supported().into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ));
            return div()
                .relative()
                .flex_none()
                .w(px(EFFORT_COL_MIN))
                .child(pill);
        }

        let shown_label = guest
            .runs_on
            .effort
            .map_or(words::default_effort(), Effort::name);
        let has_error = current_entry.is_some_and(|entry| {
            guest.runs_on.effort.is_some_and(|effort| {
                !entry
                    .efforts
                    .iter()
                    .any(|opt| opt.effort == Some(effort) && opt.is_selectable())
            })
        });

        let room_toggle = room.to_owned();
        let trigger = selector_trigger(
            theme,
            SharedString::from(format!("setup-effort-{seat}-{}", room.display())),
            shown_label,
            open,
            has_error,
            true,
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| {
            this.setup_toggle_menu(&room_toggle, seat, SelectorKind::Effort, cx);
        }));

        let menu = open.then(|| {
            let efforts = current_entry.map_or(&[][..], |entry| entry.efforts.as_slice());
            let mut card = menu_card(
                theme,
                SharedString::from(format!("setup-effort-menu-{seat}-{}", room.display())),
            )
            .right_auto()
            .min_w_full()
            .whitespace_nowrap();

            for (index, option) in efforts.iter().enumerate() {
                let selected = option.effort.is_some() && option.effort == guest.runs_on.effort;
                let row_id = ElementId::NamedInteger(
                    SharedString::from(format!("setup-eff-{seat}-{}", room.display())),
                    index as u64,
                );
                if option.is_selectable() {
                    let room_pick = room.to_owned();
                    let slot_pick = slot.to_owned();
                    let picked_effort = option.effort;
                    card = card.child(
                        div()
                            .id(row_id)
                            .flex_none()
                            .px(px(s.pad_small))
                            .py(px(s.tiny))
                            .cursor_pointer()
                            .text_size(px(s.text_label))
                            .text_color(hsla(if selected { c.accent_2 } else { c.text }))
                            .when(selected, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.setup_pick_effort(
                                    &room_pick,
                                    &slot_pick,
                                    seat,
                                    picked_effort,
                                    cx,
                                );
                            }))
                            .child(option.id.clone()),
                    );
                } else {
                    let reason = effort_unavailability_reason(option);
                    card = card.child(disabled_menu_row(theme, row_id, &option.id, &reason));
                }
            }
            deferred(card).with_priority(1)
        });

        div()
            .relative()
            .flex_none()
            .w(px(EFFORT_COL_MIN))
            .child(trigger)
            .when_some(menu, |el, card| el.child(card))
    }

    fn setup_footer(
        &self,
        room: &Path,
        slot: &str,
        draft: &SetupDraft,
        blocker: Option<&str>,
        starting: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;

        let checked = draft.include_person;
        let room_inc = room.to_owned();
        let slot_inc = slot.to_owned();
        let include_me = div()
            .id(SharedString::from(format!(
                "planning-setup-include-me-{}",
                room.display()
            )))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .py(px(s.tiny))
            .cursor_pointer()
            .text_size(px(s.text_label))
            .text_color(hsla(c.text))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(draft) = this
                    .meetings
                    .tab_mut(&room_inc)
                    .and_then(|tab| tab.draft_mut(&slot_inc))
                {
                    draft.set_include_person(!draft.include_person);
                    if let Some(ui) = this.meetings.setup_ui_mut(&room_inc) {
                        ui.open_menu = None;
                        ui.topic_focused = false;
                    }
                    cx.notify();
                }
            }))
            .child(check_box(theme, checked))
            .child(words::include_me());

        let start_enabled = blocker.is_none() && !starting;
        let start_label = if starting {
            words::starting()
        } else {
            words::start_meeting()
        };

        let start_control: AnyElement = if start_enabled {
            let room_start = room.to_owned();
            let slot_start = slot.to_owned();
            button(
                theme,
                SharedString::from(format!("planning-setup-start-{}", room.display())),
                start_label,
                true,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.setup_start_meeting(&room_start, &slot_start, cx);
            }))
            .into_any_element()
        } else {
            let disabled = div()
                .id(SharedString::from(format!(
                    "planning-setup-start-disabled-{}",
                    room.display()
                )))
                .flex_none()
                .flex()
                .items_center()
                .h(px(s.button + s.small))
                .px(px(s.pad))
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.line_soft))
                .bg(hsla(c.text.alpha(DISABLED_ALPHA)))
                .text_size(px(s.text_label))
                .font_weight(FontWeight::MEDIUM)
                .text_color(hsla(c.faint))
                .child(start_label);
            match blocker {
                Some(reason) => disabled
                    .tooltip(wrapped_tip(
                        reason.to_owned().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                        s.chair_tooltip_width,
                    ))
                    .into_any_element(),
                None => disabled.into_any_element(),
            }
        };

        div()
            .pt(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line_soft))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .child(include_me)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .min_w_0()
                    .when_some(blocker, |el, reason| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(reason.to_owned()),
                        )
                    })
                    .child(start_control),
            )
    }

    // ---- setup actions ----

    fn setup_toggle_menu(
        &mut self,
        room: &Path,
        seat: u8,
        kind: SelectorKind,
        cx: &mut Context<Self>,
    ) {
        let ui = self.meetings.ensure_setup_ui(room, cx);
        ui.topic_focused = false;
        ui.open_menu = if ui.open_menu == Some((seat, kind)) {
            None
        } else {
            Some((seat, kind))
        };
        cx.notify();
    }

    fn setup_add_guest(&mut self, room: &Path, slot: &str, cx: &mut Context<Self>) {
        let Some(catalog) = self.meetings.catalog(room) else {
            return;
        };
        let existing_accounts: Vec<String> = self
            .meetings
            .tab(room)
            .and_then(|tab| tab.draft(slot))
            .map(|draft| {
                draft
                    .guests
                    .iter()
                    .map(|g| g.runs_on.account.clone())
                    .collect()
            })
            .unwrap_or_default();
        let Some(participant) = pick_default_participant(catalog, &existing_accounts) else {
            return;
        };
        let seat_value = participant.to_seat(participant.default_effort);
        if let Some(draft) = self.meetings.tab_mut(room).and_then(|t| t.draft_mut(slot)) {
            let next_seat = (1..=MAX_GUESTS as u8)
                .find(|&n| draft.guests.iter().all(|g| g.seat != n))
                .unwrap_or(1);
            draft.add_guest(seat_value, words::guest_default_role(next_seat), "");
        }
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            ui.open_menu = None;
            ui.topic_focused = false;
            ui.start_error = None;
        }
        cx.notify();
    }

    fn setup_remove_guest(&mut self, room: &Path, slot: &str, seat: u8, cx: &mut Context<Self>) {
        if let Some(draft) = self.meetings.tab_mut(room).and_then(|t| t.draft_mut(slot)) {
            draft.remove_guest(seat);
        }
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            if matches!(ui.open_menu, Some((open_seat, _)) if open_seat == seat) {
                ui.open_menu = None;
            }
            ui.topic_focused = false;
            ui.start_error = None;
        }
        cx.notify();
    }

    fn setup_pick_account(
        &mut self,
        room: &Path,
        slot: &str,
        seat: u8,
        account: &str,
        cx: &mut Context<Self>,
    ) {
        let next_seat = self.meetings.catalog(room).and_then(|catalog| {
            catalog
                .for_account(account)
                .find(|entry| entry.is_selectable())
                .map(|entry| entry.to_seat(entry.default_effort))
        });
        let Some(runs_on) = next_seat else {
            return;
        };
        if let Some(draft) = self.meetings.tab_mut(room).and_then(|t| t.draft_mut(slot)) {
            draft.set_guest_runs_on(seat, runs_on);
        }
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            ui.open_menu = None;
            ui.start_error = None;
        }
        cx.notify();
    }

    fn setup_pick_model(
        &mut self,
        room: &Path,
        slot: &str,
        seat: u8,
        model: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .meetings
            .tab(room)
            .and_then(|t| t.draft(slot))
            .and_then(|d| d.guest(seat))
            .map(|g| g.runs_on.clone());
        let Some(current) = current else {
            return;
        };
        let next_seat = self.meetings.catalog(room).and_then(|catalog| {
            let entry = catalog.find(&current.account, model)?;
            if !entry.is_selectable() {
                return None;
            }
            let kept_effort = current.effort.filter(|&effort| {
                entry
                    .efforts
                    .iter()
                    .any(|opt| opt.effort == Some(effort) && opt.is_selectable())
            });
            Some(entry.to_seat(kept_effort.or(entry.default_effort)))
        });
        let Some(runs_on) = next_seat else {
            return;
        };
        if let Some(draft) = self.meetings.tab_mut(room).and_then(|t| t.draft_mut(slot)) {
            draft.set_guest_runs_on(seat, runs_on);
        }
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            ui.open_menu = None;
            ui.start_error = None;
        }
        cx.notify();
    }

    fn setup_pick_effort(
        &mut self,
        room: &Path,
        slot: &str,
        seat: u8,
        effort: Option<Effort>,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .meetings
            .tab(room)
            .and_then(|t| t.draft(slot))
            .and_then(|d| d.guest(seat))
            .map(|g| g.runs_on.clone());
        let Some(mut runs_on) = current else {
            return;
        };
        runs_on.effort = effort;
        if let Some(draft) = self.meetings.tab_mut(room).and_then(|t| t.draft_mut(slot)) {
            draft.set_guest_runs_on(seat, runs_on);
        }
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            ui.open_menu = None;
            ui.start_error = None;
        }
        cx.notify();
    }

    fn setup_start_meeting(&mut self, room: &Path, slot: &str, cx: &mut Context<Self>) {
        let empty_catalog = ParticipantCatalog::default();
        let catalog = self.meetings.catalog(room).unwrap_or(&empty_catalog);
        let Some(draft) = self.meetings.tab(room).and_then(|t| t.draft(slot)).cloned() else {
            return;
        };
        if start_block_reason(&draft, catalog).is_some() {
            return;
        }
        let ui = self.meetings.ensure_setup_ui(room, cx);
        if ui.starting {
            return;
        }
        ui.starting = true;
        ui.start_error = None;
        ui.open_menu = None;
        ui.topic_focused = false;

        if let Some(tab) = self.meetings.tab_mut(room) {
            tab.invalidate_refresh();
        }

        let room_path = room.to_owned();
        let load_path = room_path.clone();
        let slot_name = slot.to_owned();
        let slot_for_ui = slot_name.clone();
        let title = if draft.title.trim().is_empty() {
            slot_name.clone()
        } else {
            draft.title.clone()
        };
        let topic = draft.topic.clone();
        let meeting_id = draft.meeting_id.clone();
        let leader = draft.leader.clone();
        let setup = draft.to_setup();
        let settings = Arc::clone(&self.settings);

        let task = cx.spawn(async move |this, cx| {
            type StartErr = (String, Option<String>, Option<ParticipantCatalog>);
            let result: Result<(Rooms, ParticipantCatalog), StartErr> = cx
                .background_executor()
                .spawn(async move {
                    let now = Utc::now();
                    let room_handle =
                        Room::open(&load_path).map_err(|e| (format!("{e:#}"), None, None))?;
                    let route_settings = route::Settings::load(&load_path)
                        .map_err(|e| (format!("{e:#}"), None, None))?;
                    let policy = roles::Policy::load(&room_handle)
                        .map_err(|e| (format!("{e:#}"), None, None))?;
                    let catalog = meeting_catalog::load(Some(&load_path), &settings, now);
                    let participants = catalog_to_participants(&catalog);

                    let (id, created_new) = match meeting_id {
                        Some(id) => (id, false),
                        None => (
                            Meeting::create(&load_path, &title, &topic, now)
                                .map_err(|e| (format!("{e:#}"), None, Some(catalog.clone())))?
                                .id()
                                .to_owned(),
                            true,
                        ),
                    };

                    let update_result = Meeting::update(&load_path, &id, now, |meeting| {
                        meeting.set_subject(&title, &topic)?;
                        meeting.select_slot(&slot_name)?;
                        if let Some(leader) = leader {
                            meeting.set_leader(leader)?;
                        }
                        meeting.set_setup(setup)?;
                        meeting.start_checked(
                            Actor::Person,
                            &participants,
                            &route_settings,
                            &policy,
                            now,
                        )?;
                        Ok(())
                    });
                    if let Err(error) = update_result {
                        let mut kept_id = None;
                        if created_new {
                            let removed = Meeting::path(&load_path, &id)
                                .ok()
                                .is_some_and(|path| std::fs::remove_file(path).is_ok());
                            if !removed {
                                kept_id = Some(id);
                            }
                        }
                        return Err((format!("{error:#}"), kept_id, Some(catalog)));
                    }

                    let rooms = Rooms::load(&load_path)
                        .map_err(|e| (format!("{e:#}"), None, Some(catalog.clone())))?;
                    Ok((rooms, catalog))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                    ui.starting = false;
                }
                match result {
                    Ok((rooms, catalog)) => {
                        this.meetings.set_catalog(&room_path, catalog);
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && let Some(token) = tab.begin_refresh()
                        {
                            tab.apply_refresh(token, Ok(rooms));
                        }
                        this.sync_planning_leader(&room_path);
                    }
                    Err((error, kept_id, catalog)) => {
                        if let Some(catalog) = catalog {
                            this.meetings.set_catalog(&room_path, catalog);
                        }
                        if let Some(id) = kept_id
                            && let Some(draft) = this
                                .meetings
                                .tab_mut(&room_path)
                                .and_then(|tab| tab.draft_mut(&slot_for_ui))
                            && draft.meeting_id.is_none()
                        {
                            draft.meeting_id = Some(id);
                        }
                        if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                            ui.start_error = Some(error);
                        }
                    }
                }
                cx.notify();
            });
        });

        self.meetings.set_start_task(room, task);
        cx.notify();
    }
}

// ---------------------------------------------------------------------------------------------
// Small drawing helpers.
// ---------------------------------------------------------------------------------------------

/// Dims `content` and keeps the mouse off it while `inert`.
fn inert(content: Div, inert: bool) -> Div {
    if !inert {
        return content;
    }
    div()
        .relative()
        .child(content.opacity(0.5))
        .child(div().absolute().top_0().left_0().size_full().occlude())
}

fn section_label(theme: &Theme, text: &'static str) -> Div {
    div()
        .text_size(px(theme.sizes.text_small))
        .font_weight(FontWeight::MEDIUM)
        .text_color(hsla(theme.colors.muted))
        .child(text)
}

fn check_box(theme: &Theme, checked: bool) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(s.button * 0.6))
        .rounded(px(theme.radii.button * 0.5))
        .border_1()
        .border_color(hsla(if checked { c.accent_2 } else { c.line }))
        .bg(hsla(if checked { c.accent } else { c.raised }))
        .text_size(px(s.text_small))
        .text_color(hsla(c.text))
        .when(checked, |el| el.child("✓"))
}

fn selector_trigger(
    theme: &Theme,
    id: impl Into<ElementId>,
    label: &str,
    open: bool,
    has_error: bool,
    enabled: bool,
) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    let border = if open {
        c.accent
    } else if has_error {
        c.bad
    } else if enabled {
        c.line
    } else {
        c.line_soft
    };
    div()
        .id(id)
        .w_full()
        .h(px(s.button + s.small))
        .px(px(s.pad_small))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.tiny))
        .rounded(px(theme.radii.button))
        .border_1()
        .border_color(hsla(border))
        .text_size(px(s.text_label))
        .text_color(hsla(if enabled { c.text } else { c.faint }))
        .when(enabled, |el| {
            el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(label.to_owned()),
        )
        .when(enabled, |el| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(if open { "▴" } else { "▾" }),
            )
        })
}

fn disabled_menu_row(
    theme: &Theme,
    id: impl Into<ElementId>,
    label: &str,
    reason: &str,
) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(s.pad))
        .px(px(s.pad_small))
        .py(px(s.tiny))
        .text_size(px(s.text_label))
        .text_color(hsla(c.faint))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(label.to_owned())
        .child(
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(reason.to_owned()),
        )
}

// ---------------------------------------------------------------------------------------------
// Pure validation & reason helpers.
// ---------------------------------------------------------------------------------------------

/// Converts a [`ParticipantCatalog`] into the core [`Participant`] list expected by
/// [`Meeting::start_checked`].
fn catalog_to_participants(catalog: &ParticipantCatalog) -> Vec<Participant> {
    catalog
        .all()
        .iter()
        .filter_map(|entry| {
            let adapter = Agent::parse(&entry.program).ok()?;
            let unavailable =
                (!entry.is_selectable()).then(|| participant_unavailability_reason(entry));
            let efforts = entry
                .selectable_efforts()
                .filter_map(|option| option.effort)
                .collect();
            Some(Participant {
                account: entry.account.clone(),
                model: entry.model.clone(),
                adapter,
                unavailable,
                efforts,
            })
        })
        .collect()
}

/// Picks the first selectable participant, preferring an account not already seated.
fn pick_default_participant<'a>(
    catalog: &'a ParticipantCatalog,
    used_accounts: &[String],
) -> Option<&'a ParticipantOption> {
    catalog
        .selectable()
        .find(|entry| !used_accounts.iter().any(|acc| acc == &entry.account))
        .or_else(|| catalog.selectable().next())
}

/// First reason the Start button must remain disabled, or `None` when the setup is valid.
pub(super) fn start_block_reason(
    draft: &SetupDraft,
    catalog: &ParticipantCatalog,
) -> Option<String> {
    if let Some(blocker) = draft.start_blockers().into_iter().next() {
        return Some(match blocker {
            StartBlocker::MissingTopic => words::blocker_missing_topic().to_owned(),
            StartBlocker::MissingLeader => words::blocker_missing_leader().to_owned(),
            StartBlocker::NoGuests => words::blocker_no_guests().to_owned(),
            StartBlocker::TooManyGuests => words::blocker_too_many_guests(MAX_GUESTS),
            StartBlocker::BlankGuestRole(seat) => words::blocker_blank_role(seat),
            StartBlocker::InvalidLimits => words::blocker_invalid_limits().to_owned(),
        });
    }
    for guest in &draft.guests {
        if let Err(rejection) = catalog.validate_seat(&guest.runs_on) {
            return Some(words::blocker_guest_seat(
                guest.seat,
                &seat_rejection_reason(&rejection),
            ));
        }
    }
    None
}

fn availability_reason(availability: &Availability) -> String {
    match availability {
        Availability::Available => String::new(),
        Availability::Degraded { provider } => words::reason_degraded(provider),
        Availability::CooldownUntil { until, .. } => {
            let local = until.with_timezone(&Local).format("%H:%M").to_string();
            words::reason_cooldown(&local)
        }
        Availability::ProviderUnavailable { provider } => {
            words::reason_provider_unavailable(provider)
        }
        Availability::QuotaUnreadable { .. } => words::reason_quota_unreadable().to_owned(),
        Availability::MissingFromCatalog => words::reason_missing_from_catalog().to_owned(),
        Availability::Reserved { reason, .. } => reason.clone(),
    }
}

fn participant_unavailability_reason(entry: &ParticipantOption) -> String {
    if entry.permission == ModelPermission::Blocked {
        return words::reason_blocked().to_owned();
    }
    let reason = availability_reason(&entry.availability);
    if reason.is_empty() {
        words::reason_unavailable().to_owned()
    } else {
        reason
    }
}

fn account_unavailability_reason(catalog: &ParticipantCatalog, account: &str) -> String {
    let entries: Vec<&ParticipantOption> = catalog.for_account(account).collect();
    if let Some(reason) = entries.iter().find_map(|entry| match &entry.availability {
        Availability::Reserved { reason, .. } => Some(reason.clone()),
        _ => None,
    }) {
        return reason;
    }
    if !entries.is_empty()
        && entries
            .iter()
            .all(|entry| entry.permission == ModelPermission::Blocked)
    {
        return words::reason_blocked().to_owned();
    }
    entries
        .first()
        .map(|entry| participant_unavailability_reason(entry))
        .unwrap_or_else(|| words::reason_unavailable().to_owned())
}

fn effort_unavailability_reason(option: &EffortOption) -> String {
    if option.permission == ModelPermission::Blocked {
        words::reason_blocked().to_owned()
    } else {
        words::reason_unavailable().to_owned()
    }
}

fn seat_rejection_reason(rejection: &SeatRejection) -> String {
    match rejection {
        SeatRejection::UnknownAccount => words::reason_unknown_account().to_owned(),
        SeatRejection::UnknownModel => words::reason_unknown_model().to_owned(),
        SeatRejection::ModelBlocked => words::reason_blocked().to_owned(),
        SeatRejection::Unavailable(avail) => availability_reason(avail),
        SeatRejection::EffortNotSupported => words::reason_effort_not_supported().to_owned(),
        SeatRejection::UnknownEffort => words::reason_unknown_effort().to_owned(),
        SeatRejection::EffortBlocked => words::reason_effort_blocked().to_owned(),
        SeatRejection::EffortUnavailable => words::reason_effort_unavailable().to_owned(),
    }
}

mod words {
    use roomia_i18n::t;

    pub fn add_guest() -> &'static str {
        t("meeting.setup_add_guest", "Add guest")
    }
    pub fn blocker_blank_role(n: u8) -> String {
        t(
            "meeting.setup_blocker_blank_role",
            "Guest {n} needs a role.",
        )
        .replace("{n}", &n.to_string())
    }
    pub fn blocker_guest_seat(n: u8, reason: &str) -> String {
        t("meeting.setup_blocker_guest_seat", "Guest {n}: {reason}")
            .replace("{n}", &n.to_string())
            .replace("{reason}", reason)
    }
    pub fn blocker_invalid_limits() -> &'static str {
        t(
            "meeting.setup_blocker_invalid_limits",
            "Limits must be at least 1.",
        )
    }
    pub fn blocker_missing_leader() -> &'static str {
        t(
            "meeting.setup_blocker_missing_leader",
            "Configure a room leader to start.",
        )
    }
    pub fn blocker_missing_topic() -> &'static str {
        t(
            "meeting.setup_blocker_missing_topic",
            "Enter a topic to start.",
        )
    }
    pub fn blocker_no_guests() -> &'static str {
        t("meeting.setup_blocker_no_guests", "Add at least one guest.")
    }
    pub fn blocker_too_many_guests(max: usize) -> String {
        t(
            "meeting.setup_blocker_too_many_guests",
            "At most {max} guests allowed.",
        )
        .replace("{max}", &max.to_string())
    }
    pub fn default_effort() -> &'static str {
        t("meeting.setup_default_effort", "Default")
    }
    pub fn default_model() -> &'static str {
        t("meeting.setup_default_model", "Default")
    }
    pub fn effort_not_supported() -> &'static str {
        t(
            "meeting.setup_effort_not_supported",
            "This model does not take an effort setting.",
        )
    }
    pub fn guest_default_role(n: u8) -> String {
        t("meeting.setup_guest_default_role", "Guest {n}").replace("{n}", &n.to_string())
    }
    pub fn guests() -> &'static str {
        t("meeting.setup_guests", "Guests")
    }
    pub fn guests_count(count: usize, max: usize) -> String {
        t("meeting.setup_guests_count", "{count}/{max}")
            .replace("{count}", &count.to_string())
            .replace("{max}", &max.to_string())
    }
    pub fn guests_empty(max: usize) -> String {
        t(
            "meeting.setup_guests_empty",
            "Add 1 to {max} guests to start.",
        )
        .replace("{max}", &max.to_string())
    }
    pub fn guests_limit_reached(max: usize) -> String {
        t(
            "meeting.setup_guests_limit_reached",
            "Maximum of {max} guests reached.",
        )
        .replace("{max}", &max.to_string())
    }
    pub fn guests_none_available() -> &'static str {
        t(
            "meeting.setup_guests_none_available",
            "No available participants in the catalog.",
        )
    }
    pub fn include_me() -> &'static str {
        t("meeting.setup_include_me", "Include me")
    }
    pub fn leader() -> &'static str {
        t("meeting.setup_leader", "Leader")
    }
    pub fn leader_fixed() -> &'static str {
        t("meeting.setup_leader_fixed", "Fixed")
    }
    pub fn leader_none() -> &'static str {
        t("meeting.setup_leader_none", "No leader configured")
    }
    pub fn no_effort() -> &'static str {
        t("meeting.setup_no_effort", "—")
    }
    pub fn reason_blocked() -> &'static str {
        t("meeting.setup_reason_blocked", "Blocked in Settings")
    }
    pub fn reason_cooldown(time: &str) -> String {
        t("meeting.setup_reason_cooldown", "Cooldown until {time}").replace("{time}", time)
    }
    pub fn reason_degraded(provider: &str) -> String {
        t("meeting.setup_reason_degraded", "{provider} degraded").replace("{provider}", provider)
    }
    pub fn reason_effort_blocked() -> &'static str {
        t("meeting.setup_reason_effort_blocked", "Effort is blocked")
    }
    pub fn reason_effort_not_supported() -> &'static str {
        t(
            "meeting.setup_reason_effort_not_supported",
            "Model does not take effort",
        )
    }
    pub fn reason_effort_unavailable() -> &'static str {
        t(
            "meeting.setup_reason_effort_unavailable",
            "Effort is unavailable",
        )
    }
    pub fn reason_missing_from_catalog() -> &'static str {
        t(
            "meeting.setup_reason_missing_from_catalog",
            "Not in catalog",
        )
    }
    pub fn reason_provider_unavailable(provider: &str) -> String {
        t(
            "meeting.setup_reason_provider_unavailable",
            "{provider} unavailable",
        )
        .replace("{provider}", provider)
    }
    pub fn reason_quota_unreadable() -> &'static str {
        t("meeting.setup_reason_quota_unreadable", "Quota unreadable")
    }
    pub fn reason_unavailable() -> &'static str {
        t("meeting.setup_reason_unavailable", "Unavailable")
    }
    pub fn reason_unknown_account() -> &'static str {
        t(
            "meeting.setup_reason_unknown_account",
            "Account not in catalog",
        )
    }
    pub fn reason_unknown_effort() -> &'static str {
        t("meeting.setup_reason_unknown_effort", "Effort not offered")
    }
    pub fn reason_unknown_model() -> &'static str {
        t("meeting.setup_reason_unknown_model", "Model not in catalog")
    }
    pub fn remove_guest() -> &'static str {
        t("meeting.setup_remove_guest", "Remove guest")
    }
    pub fn start_meeting() -> &'static str {
        t("meeting.setup_start", "Start meeting")
    }
    pub fn starting() -> &'static str {
        t("meeting.setup_starting", "Starting…")
    }
    pub fn status_draft() -> &'static str {
        t("meeting.setup_status_draft", "Draft")
    }
    pub fn status_proposed() -> &'static str {
        t("meeting.setup_status_proposed", "Proposed")
    }
    pub fn topic() -> &'static str {
        t("meeting.setup_topic", "Topic")
    }
    pub fn topic_placeholder() -> &'static str {
        t(
            "meeting.setup_topic_placeholder",
            "What should the meeting decide?",
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{TimeZone, Utc};
    use roomia_core::{
        meeting::Seat,
        settings::{AccountPermissions, Settings},
    };

    use super::*;
    use crate::state::settings_models::{AccountCatalog, CatalogEntry, PinState};

    fn sample_catalog() -> ParticipantCatalog {
        let now = Utc.with_ymd_and_hms(2026, 12, 29, 20, 0, 0).unwrap();
        let catalogs = BTreeMap::from([
            (
                "claude".to_owned(),
                AccountCatalog {
                    program: "claude".to_owned(),
                    models: vec![
                        CatalogEntry {
                            id: "claude-sonnet-5-6".into(),
                            label: "Claude Sonnet 5.6".into(),
                        },
                        CatalogEntry {
                            id: "claude-opus-5-6".into(),
                            label: "Claude Opus 5.6".into(),
                        },
                    ],
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                    updated_at: Some(now),
                    attempted_at: Some(now),
                    error: None,
                    refreshed: true,
                },
            ),
            (
                "codex".to_owned(),
                AccountCatalog {
                    program: "codex".to_owned(),
                    models: vec![CatalogEntry {
                        id: "gpt-6.3-astra".into(),
                        label: "GPT-6.3 Astra".into(),
                    }],
                    efforts: vec!["medium".into(), "high".into()],
                    updated_at: Some(now),
                    attempted_at: Some(now),
                    error: None,
                    refreshed: true,
                },
            ),
        ]);
        let mut settings = Settings::default();
        settings.model_permissions.insert(
            "claude".to_owned(),
            AccountPermissions {
                models: BTreeMap::from([("claude-opus-5-6".into(), ModelPermission::Blocked)]),
                efforts: BTreeMap::new(),
            },
        );
        ParticipantCatalog::build(
            &catalogs,
            &settings,
            &PinState::default(),
            &BTreeMap::new(),
            now,
        )
    }

    #[test]
    fn start_block_reason_tracks_topic_leader_guests_and_catalog() {
        let catalog = sample_catalog();
        let mut draft = SetupDraft::new("Atlas", None);
        assert_eq!(
            start_block_reason(&draft, &catalog).as_deref(),
            Some(words::blocker_missing_topic())
        );

        draft.set_topic("Ship M06");
        assert_eq!(
            start_block_reason(&draft, &catalog).as_deref(),
            Some(words::blocker_missing_leader())
        );

        draft.set_leader(Some(Seat {
            account: "claude".into(),
            model: None,
            effort: None,
        }));
        assert_eq!(
            start_block_reason(&draft, &catalog).as_deref(),
            Some(words::blocker_no_guests())
        );

        // Blocked model is rejected by ParticipantCatalog::validate_seat.
        draft.add_guest(
            Seat {
                account: "claude".into(),
                model: Some("claude-opus-5-6".into()),
                effort: Some(Effort::Medium),
            },
            "Guest 1",
            "",
        );
        assert!(
            start_block_reason(&draft, &catalog)
                .is_some_and(|reason| reason.contains("Blocked in Settings"))
        );

        // Valid selectable seat clears all blockers.
        draft.set_guest_runs_on(
            1,
            Seat {
                account: "codex".into(),
                model: Some("gpt-6.3-astra".into()),
                effort: Some(Effort::Medium),
            },
        );
        assert_eq!(start_block_reason(&draft, &catalog), None);
    }

    #[test]
    fn pick_default_participant_prefers_unused_account() {
        let catalog = sample_catalog();
        let first = pick_default_participant(&catalog, &[]).unwrap();
        assert_eq!(first.account, "claude");
        let second = pick_default_participant(&catalog, &["claude".to_owned()]).unwrap();
        assert_eq!(second.account, "codex");
    }
}
