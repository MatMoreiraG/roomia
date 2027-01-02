//! Meeting setup page (plan row M06): compact configuration form for an empty meeting room slot.
//!
//! Layout:
//! - One card with the topic input over the fixed room leader
//! - Guest list with the model above the account and effort, then role and remove controls.
//! - Role button per guest, opening the editor in [`super::instructions`]
//! - "Include me" checkbox and Start button (disabled with its reason until valid)

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::Path,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::Instant,
};

use chrono::{Local, Utc};
use gpui::{
    AnyElement, AvailableSpace, Context, Div, ElementId, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, LineCap, LineJoin, ListSizingBehavior,
    MouseButton, ParentElement, PathBuilder, PathStyle, ScrollHandle, ScrollStrategy, SharedString,
    Stateful, StatefulInteractiveElement, StrokeOptions, Styled, UniformListScrollHandle, canvas,
    div, point, prelude::FluentBuilder, px, relative, size, uniform_list,
};
use roomia_core::{
    adapter::{self, Effort},
    call_policy::RoomPolicy,
    contract,
    instances::Agent,
    meeting::{
        Actor, Guest, MAX_GUESTS, Meeting, Seat, permissions, slots::RunningUpdate,
        validate::Participant,
    },
    roles,
    room::Room,
    route,
    settings::ModelPermission,
};

use super::{
    super::{
        Details, MOTION_FRAME, MotionFrame, RoomiaApp, hsla,
        widgets::{
            agent_icon, button, card_shadow, checkbox, disabled, note, pressable, wrapped_tip,
        },
    },
    instructions::InstructionsEditor,
    proposal::words::start_waits,
};
use crate::{
    state::{
        icon_style,
        line_input::{self, LineInput, Outcome},
        meeting::{Operation, SetupDraft, StartBlocker},
        meeting_catalog::{
            self, Availability, EffortOption, ParticipantCatalog, ParticipantOption, SeatRejection,
        },
        room::Leader,
        settings_view,
    },
    theme::{Color, Theme},
};

// Sizes of the mockup's `.setup` page.
const SETUP_MAX_WIDTH: f32 = 704.0;
const SPINNER_PERIOD_S: f32 = 1.25;
const SEAT_MENU_MAX_WIDTH: f32 = 420.0;
const MODEL_MENU_VISIBLE_ROWS: usize = 8;
const MODEL_MENU_ROW_HEIGHT: f32 = 30.0;
const TOPIC_MAX_CHARS: usize = 90;
const STARTING_GUESTS: usize = 2;

/// The page's vertical spacing, which the mockup tightens in short windows.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Spacing {
    page_y: f32,
    card_top: f32,
    topic_y: f32,
    leader_y: f32,
    tools_top: f32,
    tools_bottom: f32,
    guest_y: f32,
    footer_top: f32,
}

impl Spacing {
    fn for_window_height(height: f32) -> Self {
        let mut spacing = Self {
            page_y: 20.0,
            card_top: 12.0,
            topic_y: 12.0,
            leader_y: 9.0,
            tools_top: 17.0,
            tools_bottom: 10.0,
            guest_y: 9.0,
            footer_top: 16.0,
        };
        if height <= 800.0 {
            spacing.card_top = 7.0;
            spacing.topic_y = 7.0;
            spacing.leader_y = 7.0;
            spacing.tools_top = 10.0;
            spacing.tools_bottom = 7.0;
            spacing.guest_y = 5.0;
            spacing.footer_top = 10.0;
        }
        if height <= 780.0 {
            spacing.page_y = 10.0;
        }
        if height <= 670.0 {
            spacing.page_y = 6.0;
            spacing.topic_y = 4.0;
            spacing.leader_y = 4.0;
            spacing.tools_top = 6.0;
            spacing.tools_bottom = 6.0;
            spacing.guest_y = 3.0;
            spacing.footer_top = 6.0;
        }
        spacing
    }
}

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
    menu_cursor: Option<usize>,
    menu_scroll: ScrollHandle,
    model_query: String,
    model_scroll: UniformListScrollHandle,
    pub instructions: Option<InstructionsEditor>,
    /// What the room's files say about guest edits; `None` until first read.
    edit_room: Option<Result<EditRoom, String>>,
    /// The next render reads the room's files again.
    edit_room_wanted: Cell<bool>,
    /// The account whose conversations could not be turned on, and why.
    conversation_error: Option<(String, String)>,
    /// The window height the last frame was drawn in; only drawing knows it.
    window_height: Rc<Cell<f32>>,
}

/// The room's side of whether a guest may edit, read off the UI thread.
struct EditRoom {
    routing: route::Settings,
    policy: roles::Policy,
    /// Whether the room's jobs get their own checkout.
    worktrees: bool,
    /// Why the workspace cannot give a job its own checkout; `None` if it can.
    unavailable: Option<String>,
}

impl EditRoom {
    fn load(path: &Path) -> anyhow::Result<Self> {
        let room = Room::open(path)?;
        Ok(Self {
            routing: route::Settings::load(path)?,
            policy: roles::Policy::load(&room)?,
            worktrees: RoomPolicy::load(path)?.worktrees(),
            // A Git failure is a reason too: an error here would also stop Start for guests
            // that only speak.
            unavailable: adapter::isolated_checkout_unavailable(&room).map_or_else(
                |error| Some(format!("{error:#}")),
                |reason| reason.map(str::to_owned),
            ),
        })
    }

    /// Whether Start would refuse `account` until its conversations are allowed.
    fn needs_conversation(&self, account: &str) -> bool {
        !self.routing.conversation(account)
    }

    /// Why `guest` cannot edit files, whether or not it is set to; `None` if it can.
    fn block(&self, catalog: &ParticipantCatalog, guest: &Guest) -> Option<String> {
        if !self.worktrees {
            return Some(words::edit_no_checkout().to_owned());
        }
        if let Some(reason) = &self.unavailable {
            return Some(words::edit_checkout_unavailable(reason));
        }
        let seat = &guest.runs_on;
        let adapter = catalog
            .find(&seat.account, seat.model.as_deref())
            .or_else(|| catalog.for_account(&seat.account).next())
            .and_then(|entry| Agent::parse(&entry.program).ok());
        let Some(adapter) = adapter else {
            return Some(words::reason_unknown_account().to_owned());
        };
        // The same check as at Start, first read-only to tell the two refusals apart.
        let mut probe = guest.clone();
        probe.can_edit = false;
        if let Err(error) = probe.permissions(adapter, &self.routing, &self.policy) {
            return Some(error.to_string());
        }
        probe.can_edit = true;
        probe
            .permissions(adapter, &self.routing, &self.policy)
            .is_err()
            .then(|| words::edit_role(&seat.account))
    }
}

impl SetupUiState {
    pub(super) fn new(focus: FocusHandle) -> Self {
        Self {
            focus,
            topic_input: LineInput::default(),
            topic_slot: None,
            topic_focused: false,
            open_menu: None,
            menu_cursor: None,
            menu_scroll: ScrollHandle::new(),
            model_query: String::new(),
            model_scroll: UniformListScrollHandle::new(),
            instructions: None,
            edit_room: None,
            edit_room_wanted: Cell::new(true),
            conversation_error: None,
            window_height: Rc::new(Cell::new(f32::MAX)),
        }
    }

    pub(super) fn clear_transient(&mut self) {
        self.topic_focused = false;
        self.open_menu = None;
        self.instructions = None;
        self.reload_edit_room();
    }

    /// The room's settings may have changed; the old answer shows until the new one arrives.
    pub(super) fn reload_edit_room(&self) {
        self.edit_room_wanted.set(true);
    }

    /// Returns whether the form moved to another slot.
    pub(super) fn sync_topic(&mut self, slot: &str, topic: &str) -> bool {
        let switched_slot = self.topic_slot.as_deref() != Some(slot);
        if switched_slot || (!self.topic_focused && self.topic_input.text() != topic) {
            self.topic_input = LineInput::new(topic);
            self.topic_slot = Some(slot.to_owned());
            if switched_slot {
                self.topic_focused = false;
                self.open_menu = None;
            }
        }
        switched_slot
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
        if ui.is_some_and(|state| state.edit_room_wanted.replace(false)) {
            self.setup_load_edit_room(room, cx);
        }

        let room_leader = match self.pane_details(room) {
            Some(Details::Ready(details)) => Some(&details.leader),
            _ => None,
        };
        let pending = self.proposal_pending(room, slot);
        let blocker = if pending {
            Some(start_waits().to_owned())
        } else {
            start_block_reason(draft, catalog)
                .or_else(|| guest_block_reason(draft, catalog, self.setup_room_files(room)))
        };
        let start = Operation::Start(room.to_owned());
        let starting = self.meetings.operations.is_pending(&start);
        let start_error = self.meetings.operations.error(&start);
        let open_menu = ui.and_then(|state| state.open_menu);

        // Header: "New meeting · slot".
        let header = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(17.0))
                    .text_color(hsla(c.ink))
                    .child(words::new_meeting()),
            )
            .child(small_text(theme, "·"))
            .child(
                small_text(theme, slot.to_owned())
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis(),
            );

        // One card: the topic input over the fixed leader.
        let topic_focused = ui
            .is_some_and(|state| state.topic_focused && state.topic_slot.as_deref() == Some(slot));
        let topic_card = div()
            .flex()
            .flex_col()
            .bg(hsla(c.raised))
            .border_1()
            .border_color(hsla(if topic_focused { c.accent_2 } else { c.line }))
            .rounded(px(theme.radii.card))
            .child(self.setup_topic_field(room, slot, draft, ui, cx))
            .child(self.setup_leader_row(room, draft, room_leader, catalog));

        // Guest list section.
        let guests_section = self.setup_guests_section(room, slot, draft, catalog, open_menu, cx);

        // Footer: "Include me" checkbox + Start button & reason.
        let footer = self.setup_footer(room, slot, draft, blocker.as_deref(), starting, cx);

        let mut content = div()
            .w(relative(0.96))
            .max_w(px(SETUP_MAX_WIDTH))
            .mx_auto()
            .px(px(6.0))
            .flex()
            .flex_col()
            .text_size(px(14.0))
            .line_height(relative(1.42))
            .font_weight(FontWeight(450.0))
            .child(header)
            .child(
                div()
                    .mt(px(self.setup_spacing(room).card_top))
                    .child(inert(topic_card, pending, 1.0)),
            )
            .child(guests_section)
            .child(footer);

        if let Some(error) = start_error {
            content = content.child(
                div()
                    .mt(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.to_owned()),
            );
        }

        let room_bg = room.to_owned();
        let room_tab = room.to_owned();
        let page = div()
            .id(SharedString::from(format!(
                "planning-setup-{}",
                room.display()
            )))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .py(px(self.setup_spacing(room).page_y))
            .focusable()
            .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                let mods = &event.keystroke.modifiers;
                if event.keystroke.key != "tab" || mods.control || mods.alt || mods.platform {
                    return;
                }
                if let Some(ui) = this.meetings.setup_ui_mut(&room_tab) {
                    ui.open_menu = None;
                    ui.topic_focused = false;
                    cx.notify();
                }
                if event.keystroke.modifiers.shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                cx.stop_propagation();
            }))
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
            .children(ui.map(|ui| watch_window_height(ui.window_height.clone())))
            .children(self.setup_instructions_dialog(room, slot, draft, cx))
            .into_any_element()
    }

    fn setup_spacing(&self, room: &Path) -> Spacing {
        let height = self
            .meetings
            .setup_ui(room)
            .map_or(f32::MAX, |ui| ui.window_height.get());
        Spacing::for_window_height(height)
    }

    fn setup_load_edit_room(&self, room: &Path, cx: &mut Context<Self>) {
        let room_path = room.to_owned();
        let load_path = room_path.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(
                    async move { EditRoom::load(&load_path).map_err(|error| format!("{error:#}")) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                    ui.edit_room = Some(loaded);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The room's files as last read; `None` until read, or when they cannot be read.
    fn setup_room_files(&self, room: &Path) -> Option<&EditRoom> {
        self.meetings
            .setup_ui(room)?
            .edit_room
            .as_ref()?
            .as_ref()
            .ok()
    }

    /// Why `guest` cannot be allowed to edit files now; `None` if it can. One rule for the
    /// dialog and the guest row, and [`EditRoom::block`] is also what Start applies.
    pub(super) fn setup_edit_block(&self, room: &Path, guest: &Guest) -> Option<String> {
        let loaded = self
            .meetings
            .setup_ui(room)
            .and_then(|ui| ui.edit_room.as_ref());
        match (loaded, self.meetings.catalog(room)) {
            (Some(Err(_)), _) => Some(words::edit_unreadable().to_owned()),
            (Some(Ok(edit_room)), Some(catalog)) => edit_room.block(catalog, guest),
            _ => Some(words::edit_checking().to_owned()),
        }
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

        let group = SharedString::from(format!("planning-setup-topic-{}", room.display()));
        let mut field = div()
            .id(group.clone())
            .group(group.clone())
            .w_full()
            .flex()
            .items_center()
            .pr(px(15.0))
            .cursor_text()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(15.0))
                    .py(px(self.setup_spacing(room).topic_y))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(18.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(if empty && !focused {
                        c.faint.mix(c.text, 0.78)
                    } else {
                        c.ink
                    }))
                    .child(shown),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "planning-setup-topic-note-{}",
                        room.display()
                    )))
                    .flex_none()
                    .tooltip(wrapped_tip(
                        words::topic().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                        theme.sizes.chair_tooltip_width,
                    ))
                    .child(hover_glyph(group, Glyph::Note, 17.0, c.faint, c.ink)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    let topic = this
                        .meetings
                        .tab(&room_click)
                        .and_then(|tab| tab.draft(&slot_click))
                        .map(|d| d.topic.clone())
                        .unwrap_or_default();
                    let ui = this
                        .meetings
                        .sync_topic(&room_click, &slot_click, &topic, cx);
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

        div().child(field)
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
            if let Some(pasted) = cx
                .read_clipboard(gpui::ClipboardKind::Standard)
                .and_then(|item| item.text())
            {
                let ui = self.meetings.sync_topic(room, slot, &current_topic, cx);
                let mut remaining =
                    TOPIC_MAX_CHARS.saturating_sub(ui.topic_input.text().chars().count());
                for ch in pasted.chars() {
                    let mapped = if matches!(ch, '\n' | '\r' | '\t') {
                        ' '
                    } else if ch.is_control() {
                        continue;
                    } else {
                        ch
                    };
                    if remaining == 0 {
                        break;
                    }
                    let mut buf = [0u8; 4];
                    let text = mapped.encode_utf8(&mut buf);
                    ui.topic_input.key(text, Some(text));
                    remaining -= 1;
                }
                let updated = ui.topic_input.text();
                self.meetings.dismiss_start_error(room);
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
        let ui = self.meetings.sync_topic(room, slot, &current_topic, cx);
        let at_limit = ui.topic_input.text().chars().count() >= TOPIC_MAX_CHARS;
        let inserts = key == "space"
            || (typed.is_some()
                && !matches!(
                    key,
                    "backspace"
                        | "delete"
                        | "left"
                        | "right"
                        | "home"
                        | "end"
                        | "enter"
                        | "escape"
                        | "tab"
                ));
        let outcome = if at_limit && inserts {
            Outcome::Edited
        } else {
            ui.topic_input.key(key, typed)
        };
        match outcome {
            Outcome::Edited => {
                let updated = ui.topic_input.text();
                self.meetings.dismiss_start_error(room);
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

    fn setup_leader_row(
        &self,
        room: &Path,
        draft: &SetupDraft,
        room_leader: Option<&Leader>,
        catalog: &ParticipantCatalog,
    ) -> Stateful<Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;

        let row = div()
            .id(SharedString::from(format!(
                "planning-setup-leader-{}",
                room.display()
            )))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .mx(px(15.0))
            .py(px(self.setup_spacing(room).leader_y))
            .border_t_1()
            .border_color(hsla(c.line))
            .text_size(px(13.0))
            .text_color(hsla(c.muted))
            .tooltip(wrapped_tip(
                format!("{} · {}", words::meeting_chair(), words::leader_fixed()).into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ));

        let Some(seat) = &draft.leader else {
            let problem = match room_leader {
                Some(Leader::Problem(problem)) => problem.clone(),
                _ => words::leader_none().to_owned(),
            };
            return row.child(div().min_w_0().text_color(hsla(c.bad)).child(problem));
        };

        let program = match room_leader {
            Some(Leader::Configured { account, program }) if account == &seat.account => {
                program.clone()
            }
            _ => program_of(catalog, &seat.account),
        };
        // The default seat names no model or effort: the running leader reports them.
        let live = self
            .leaders
            .get(room)
            .filter(|pane| pane.live() && pane.launch.account == seat.account)
            .and_then(|pane| pane.status.as_ref());
        let model = seat
            .model
            .as_ref()
            .map(|model| {
                catalog
                    .find(&seat.account, Some(model))
                    .map_or_else(|| model.clone(), |entry| entry.label.clone())
            })
            .or_else(|| live.and_then(|status| status.model.clone()));
        let effort = seat
            .effort
            .map(|effort| words::effort_name(effort).to_owned())
            .or_else(|| live.and_then(|status| status.effort.as_deref().map(title_case)));
        let mut details: Vec<String> = model.into_iter().collect();
        details.extend(effort.map(|effort| words::effort_value(&effort)));
        if details.is_empty() && program != seat.account {
            details.push(program.clone());
        }

        row.child(agent_icon(
            icon_style::icon(theme, &seat.account, &program),
            17.0,
            theme.tint(&program),
        ))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.ink))
                .child(seat.account.clone()),
        )
        .child(words::leader())
        .when(!details.is_empty(), |el| {
            el.child(
                div()
                    .flex_none()
                    .w(px(1.0))
                    .h(px(16.0))
                    .mx(px(5.0))
                    .bg(hsla(c.line)),
            )
            .child(details.join(" · "))
        })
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
        let has_selectable =
            pick_default_participant(catalog, &[], self.setup_room_files(room)).is_some();
        let can_add = has_selectable && !pending;

        let room_add = room.to_owned();
        let slot_add = slot.to_owned();
        let add_id = SharedString::from(format!("planning-setup-add-guest-{}", room.display()));
        // Hidden once the guest list is full.
        let add_btn = (!at_limit).then(|| {
            div()
                .id(add_id.clone())
                .group(add_id.clone())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(9.0))
                .py(px(6.0))
                .rounded(px(theme.radii.button))
                .text_size(px(13.0))
                .text_color(hsla(c.muted))
                .when(!can_add, |el| disabled(el, theme, false))
                .when(can_add, |el| {
                    pressable(el, theme, theme.radii.button)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.setup_add_guest(&room_add, &slot_add, cx);
                        }))
                })
                .when(!has_selectable, |el| {
                    el.tooltip(wrapped_tip(
                        words::guests_none_available().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                        s.chair_tooltip_width,
                    ))
                })
                .child(if can_add {
                    hover_glyph(add_id, Glyph::Plus, 15.0, c.muted, c.ink)
                } else {
                    div().child(glyph(Glyph::Plus, 15.0, c.muted))
                })
                .child(words::add_guest())
        });

        let count = small_text(
            theme,
            words::guests_count(draft.guests.len(), MAX_GUESTS).replace('/', " / "),
        )
        .id(SharedString::from(format!(
            "planning-setup-guest-count-{}",
            room.display()
        )))
        .when(at_limit, |el| {
            el.tooltip(wrapped_tip(
                words::guests_limit_reached(MAX_GUESTS).into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ))
        });

        let header = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .pt(px(self.setup_spacing(room).tools_top))
            .pb(px(self.setup_spacing(room).tools_bottom))
            .child(
                div()
                    .flex_none()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(words::guests()),
            )
            .child(count)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .children(self.proposal_status(room, slot, draft, cx)),
            )
            .children(add_btn)
            .child(self.proposal_button(room, slot, draft, cx));

        let mut list = div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(hsla(c.line));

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
            .child(header)
            .child(inert(list, pending, 0.55))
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
        let remove_id =
            SharedString::from(format!("planning-setup-remove-{seat}-{}", room.display()));
        let remove_btn = div()
            .id(remove_id.clone())
            .group(remove_id.clone())
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .p(px(6.0))
            .rounded(px(theme.radii.button))
            .map(|el| pressable(el, theme, theme.radii.button))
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
            .child(hover_glyph(remove_id, Glyph::Close, 16.0, c.faint, c.bad));

        let program = current_entry.map_or_else(
            || program_of(catalog, &guest.runs_on.account),
            |entry| entry.program.clone(),
        );

        let details = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(9.))
            .text_size(px(13.))
            .text_color(hsla(c.muted))
            .child(account_selector)
            .when(
                current_entry.is_some_and(ParticipantOption::takes_effort),
                |el| {
                    el.child(div().text_color(hsla(c.faint)).child("·"))
                        .child(effort_selector)
                },
            );
        let mut config = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .items_start()
            .child(model_selector)
            .child(details);

        let files = self.setup_room_files(room);
        let account = &guest.runs_on.account;
        if let Some(note) = Agent::parse(&program)
            .ok()
            .and_then(permissions::shell_note)
        {
            config = config.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(note),
            );
        }
        let rejected = validation
            .err()
            .map(|rejection| seat_rejection_reason(&rejection))
            .or_else(|| guest_refusal(files, account, &program));
        if let Some(reason) = rejected {
            config = config.child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(reason),
            );
        } else {
            if files.is_some_and(|files| files.needs_conversation(account)) {
                config = config.child(self.setup_conversation_prompt(room, seat, account, cx));
            }
            if guest.can_edit
                && self
                    .meetings
                    .setup_ui(room)
                    .is_some_and(|ui| ui.edit_room.is_some())
                && let Some(reason) = self.setup_edit_block(room, guest)
            {
                // A saved permission that no longer works is said here, and Start leaves it out.
                config = config.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(words::edit_off(&reason)),
                );
            }
        }

        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(12.0))
            .py(px(self.setup_spacing(room).guest_y))
            .pl(px(5.0))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(agent_icon(
                icon_style::icon(theme, &guest.runs_on.account, &program),
                23.0,
                theme.tint(&program),
            ))
            .child(config)
            .child(
                div()
                    .flex_none()
                    .min_w_0()
                    .w(relative(0.36))
                    .flex()
                    .child(self.setup_instructions_button(room, slot, guest, cx)),
            )
            .child(remove_btn)
    }

    /// Says before Start that `account` does not converse yet, with the button that allows it.
    fn setup_conversation_prompt(
        &self,
        room: &Path,
        seat: u8,
        account: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let error = self
            .meetings
            .setup_ui(room)
            .and_then(|ui| ui.conversation_error.as_ref())
            .filter(|(failed, _)| failed == account)
            .map(|(_, error)| error.clone());
        let room_allow = room.to_owned();
        let account_allow = account.to_owned();
        let allow = button(
            theme,
            SharedString::from(format!(
                "planning-setup-allow-conversation-{seat}-{}",
                room.display()
            )),
            words::allow_conversation(),
            false,
        )
        .text_size(px(s.text_small))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| {
            this.setup_allow_conversation(&room_allow, &account_allow, cx);
        }));

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .text_size(px(s.text_small))
            .child(
                div()
                    .min_w_0()
                    .text_color(hsla(c.warn))
                    .child(words::needs_conversation(account)),
            )
            .child(allow)
            .when_some(error, |el, error| {
                el.child(div().w_full().text_color(hsla(c.bad)).child(error))
            })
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
        let seat = guest.seat;
        let current_account = guest.runs_on.account.clone();
        let has_error = matches!(
            catalog.validate_seat(&guest.runs_on),
            Err(SeatRejection::UnknownAccount)
        );

        let trigger = seat_pick(
            theme,
            SharedString::from(format!("setup-account-{seat}-{}", room.display())),
            &current_account,
            open,
            has_error,
            true,
            PickLabel::Name,
        );

        let menu = open.then(|| {
            let accounts = catalog.accounts();
            let mut menu = SeatMenu::new(
                self.meetings
                    .setup_ui(room)
                    .expect("open setup menu has UI state"),
                SharedString::from(format!("setup-account-menu-{seat}-{}", room.display())),
            );

            let files = self.setup_room_files(room);
            for (index, account) in accounts.into_iter().enumerate() {
                let program = program_of(catalog, account);
                let refusal = guest_refusal(files, account, &program);
                let selectable = refusal.is_none()
                    && catalog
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
                    menu.choice(
                        menu_row(theme, row_id, account, selected).when_some(
                            Agent::parse(&program)
                                .ok()
                                .and_then(permissions::shell_note),
                            |row, note| {
                                row.flex_wrap().child(
                                    div()
                                        .w_full()
                                        .text_size(px(theme.sizes.text_small))
                                        .text_color(hsla(theme.colors.muted))
                                        .child(note),
                                )
                            },
                        ),
                        selected,
                        theme,
                        cx,
                        move |this, cx| {
                            this.setup_pick_account(
                                &room_pick,
                                &slot_pick,
                                seat,
                                &picked_account,
                                cx,
                            )
                        },
                    );
                } else {
                    let reason =
                        refusal.unwrap_or_else(|| account_unavailability_reason(catalog, account));
                    menu.row(disabled_menu_row(theme, row_id, account, &reason));
                }
            }
            menu.finish(theme)
        });

        self.setup_seat_picker(room, slot, (seat, SelectorKind::Account), trigger, menu, cx)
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
        let seat = guest.seat;
        let only_default = !catalog
            .for_account(&guest.runs_on.account)
            .any(|entry| entry.model.is_some());

        let shown_label: String = match current_entry {
            Some(entry) => match provider_of(entry) {
                Some(provider) => format!("{} · {provider}", model_menu_label(entry)),
                None => model_menu_label(entry).to_owned(),
            },
            None => guest
                .runs_on
                .model
                .clone()
                .unwrap_or_else(|| words::default_model().to_owned()),
        };

        let has_error = matches!(
            catalog.validate_seat(&guest.runs_on),
            Err(SeatRejection::UnknownModel
                | SeatRejection::ModelBlocked
                | SeatRejection::Unavailable(_))
        );

        let trigger = seat_pick(
            theme,
            SharedString::from(format!("setup-model-{seat}-{}", room.display())),
            &shown_label,
            open && !only_default,
            has_error,
            !only_default,
            PickLabel::Headline,
        );
        if only_default {
            return div().w_full().min_w_0().child(trigger);
        }

        let menu = open.then(|| {
            let ui = self
                .meetings
                .setup_ui(room)
                .expect("open setup menu has UI state");
            let query = ui.model_query.as_str();
            let rows = Rc::new(model_menu_rows(guest, catalog, query));
            let choices = Rc::new(
                rows.iter()
                    .enumerate()
                    .filter_map(|(index, row)| row.is_selectable().then_some(index))
                    .collect::<Vec<_>>(),
            );
            let selected = choices.iter().position(|&index| rows[index].is_selected());
            let initial = if query.is_empty() {
                selected
            } else {
                (!choices.is_empty()).then_some(0)
            };
            let scroll = ui.model_scroll.clone();
            if scroll.0.borrow().last_item_size.is_none()
                && let Some(index) = initial
            {
                scroll.scroll_to_item(choices[index], ScrollStrategy::Nearest);
            }
            let active = ui.menu_cursor.or_else(|| (!query.is_empty()).then_some(0));
            let active_row = active.and_then(|index| choices.get(index).copied());
            let has_matches = rows
                .iter()
                .any(|row| matches!(row, ModelMenuRow::Model { .. }));

            let room_pick = room.to_owned();
            let slot_pick = slot.to_owned();
            let pick = Rc::new(
                move |model: Option<&str>, this: &mut RoomiaApp, cx: &mut Context<Self>| {
                    this.setup_pick_model(&room_pick, &slot_pick, seat, model, cx);
                },
            );
            let list = uniform_list(
                SharedString::from(format!("setup-model-list-{seat}-{}", room.display())),
                rows.len(),
                {
                    let theme = theme.clone();
                    let rows = rows.clone();
                    let entity = cx.entity().downgrade();
                    let pick = pick.clone();
                    move |range, _, _| {
                        range
                            .map(|index| {
                                let row = &rows[index];
                                let id =
                                    ElementId::NamedInteger("setup-model-row".into(), index as u64);
                                let active = active_row == Some(index);
                                let el = row.render(&theme, id, active, index > 0);
                                let el = el.when(row.is_selectable(), |el| {
                                    let entity = entity.clone();
                                    let pick = pick.clone();
                                    let rows = rows.clone();
                                    el.on_click(move |_, _, cx| {
                                        let _ = entity.update(cx, |this, cx| {
                                            pick(rows[index].model_id(), this, cx);
                                        });
                                    })
                                });
                                el.h(px(MODEL_MENU_ROW_HEIGHT))
                            })
                            .collect::<Vec<_>>()
                    }
                },
            )
            // The card is as wide as its content, so the list must report a width.
            .with_sizing_behavior(ListSizingBehavior::Infer)
            .with_width_from_item(widest_model_row(&rows))
            .track_scroll(&scroll)
            .h(px(
                MODEL_MENU_ROW_HEIGHT * rows.len().min(MODEL_MENU_VISIBLE_ROWS) as f32
            ))
            .min_h_0();

            let c = &theme.colors;
            let filter = div()
                .flex_none()
                .px(px(9.0))
                .py(px(4.0))
                .truncate()
                .border_b_1()
                .border_color(hsla(c.line))
                .text_color(hsla(if query.is_empty() { c.faint } else { c.text }))
                .child(if query.is_empty() {
                    words::model_filter().to_owned()
                } else {
                    query.to_owned()
                });
            let card = seat_menu_card(
                theme,
                SharedString::from(format!("setup-model-menu-{seat}-{}", room.display())),
            )
            .overflow_hidden()
            .child(filter)
            .when(!has_matches, |el| {
                el.child(
                    small_text(theme, words::model_no_match())
                        .px(px(9.0))
                        .py(px(4.0)),
                )
            })
            .when(!rows.is_empty(), |el| el.child(list));

            let navigation = SeatNavigation {
                len: choices.len(),
                initial,
                pick: Box::new({
                    let choices = choices.clone();
                    move |index, this, cx| pick(rows[choices[index]].model_id(), this, cx)
                }),
                scroll: Box::new(move |index| {
                    scroll.scroll_to_item(choices[index], ScrollStrategy::Nearest);
                }),
            };
            (card, navigation)
        });

        // The column aligns its children to the start, so the model asks for the whole width.
        self.setup_seat_picker(room, slot, (seat, SelectorKind::Model), trigger, menu, cx)
            .w_full()
            .min_w_0()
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
        let seat = guest.seat;

        // A model without an effort setting shows nothing.
        if !current_entry.is_some_and(ParticipantOption::takes_effort) {
            return div();
        }

        let shown_label = words::effort_value(
            guest
                .runs_on
                .effort
                .map_or(words::default_effort(), words::effort_name),
        );
        let has_error = current_entry.is_some_and(|entry| {
            guest.runs_on.effort.is_some_and(|effort| {
                !entry
                    .efforts
                    .iter()
                    .any(|opt| opt.effort == Some(effort) && opt.is_selectable())
            })
        });

        let trigger = seat_pick(
            theme,
            SharedString::from(format!("setup-effort-{seat}-{}", room.display())),
            &shown_label,
            open,
            has_error,
            true,
            PickLabel::Plain,
        );

        let menu = open.then(|| {
            let efforts = current_entry.map_or(&[][..], |entry| entry.efforts.as_slice());
            let mut menu = SeatMenu::new(
                self.meetings
                    .setup_ui(room)
                    .expect("open setup menu has UI state"),
                SharedString::from(format!("setup-effort-menu-{seat}-{}", room.display())),
            );

            for (index, option) in efforts.iter().enumerate() {
                let selected = option.effort.is_some() && option.effort == guest.runs_on.effort;
                let label = effort_option_label(option);
                let row_id = ElementId::NamedInteger(
                    SharedString::from(format!("setup-eff-{seat}-{}", room.display())),
                    index as u64,
                );
                if option.is_selectable() {
                    let room_pick = room.to_owned();
                    let slot_pick = slot.to_owned();
                    let picked_effort = option.effort;
                    menu.choice(
                        menu_row(theme, row_id, &label, selected),
                        selected,
                        theme,
                        cx,
                        move |this, cx| {
                            this.setup_pick_effort(&room_pick, &slot_pick, seat, picked_effort, cx)
                        },
                    );
                } else {
                    let reason = effort_unavailability_reason(option);
                    menu.row(disabled_menu_row(theme, row_id, &label, &reason));
                }
            }
            menu.finish(theme)
        });

        self.setup_seat_picker(room, slot, (seat, SelectorKind::Effort), trigger, menu, cx)
            .flex_none()
    }

    fn setup_seat_picker(
        &self,
        room: &Path,
        slot: &str,
        (seat, kind): (u8, SelectorKind),
        trigger: Stateful<Div>,
        menu: Option<(Stateful<Div>, SeatNavigation)>,
        cx: &mut Context<Self>,
    ) -> Div {
        if self.proposal_pending(room, slot) {
            return div().child(trigger);
        }
        let room_click = room.to_owned();
        let room_key = room.to_owned();
        let (navigation, popup) = match menu {
            Some((popup, navigation)) => (Some(navigation), Some(RefCell::new(Some(popup)))),
            None => (None, None),
        };
        let trigger = trigger
            .focusable()
            .tab_stop(true)
            .focus_visible(|style| style.bg(hsla(self.theme.colors.hover)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, event, _, cx| {
                if matches!(event, gpui::ClickEvent::Mouse(_)) {
                    this.setup_toggle_menu(&room_click, seat, kind, cx);
                }
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                let mods = &event.keystroke.modifiers;
                if mods.control || mods.alt || mods.platform {
                    return;
                }
                let key = event.keystroke.key.as_str();
                let Some(navigation) = &navigation else {
                    if matches!(key, "enter" | "space" | "up" | "down") {
                        cx.stop_propagation();
                        if !event.is_held {
                            this.setup_toggle_menu(&room_key, seat, kind, cx);
                        }
                    }
                    return;
                };

                let Some(ui) = this.meetings.setup_ui_mut(&room_key) else {
                    return;
                };
                let len = navigation.len;
                let current = ui
                    .menu_cursor
                    .filter(|index| *index < len)
                    .or(navigation.initial);
                let next = match key {
                    "escape" => {
                        ui.open_menu = None;
                        cx.notify();
                        None
                    }
                    "enter" | "space" => {
                        if !event.is_held && len > 0 {
                            (navigation.pick)(current.unwrap_or(0), this, cx);
                        }
                        None
                    }
                    "up" if len > 0 => Some(current.map_or(len - 1, |i| (i + len - 1) % len)),
                    "down" if len > 0 => Some(current.map_or(0, |i| (i + 1) % len)),
                    "home" if len > 0 => Some(0),
                    "end" if len > 0 => Some(len - 1),
                    "up" | "down" | "home" | "end" => None,
                    _ if kind == SelectorKind::Model => {
                        let before = ui.model_query.len();
                        if key == "backspace" {
                            ui.model_query.pop();
                        } else if let Some(text) =
                            line_input::typed(event.keystroke.key_char.as_deref(), false, false)
                        {
                            ui.model_query
                                .extend(text.chars().filter(|ch| !ch.is_control()));
                        } else {
                            return;
                        }
                        if ui.model_query.len() != before {
                            ui.menu_cursor = None;
                            ui.model_scroll = UniformListScrollHandle::new();
                            cx.notify();
                        }
                        None
                    }
                    _ => return,
                };
                cx.stop_propagation();
                if let Some(next) = next
                    && let Some(ui) = this.meetings.setup_ui_mut(&room_key)
                {
                    ui.menu_cursor = Some(next);
                    (navigation.scroll)(next);
                    cx.notify();
                }
            }));

        div()
            .min_w_0()
            .max_w_full()
            .child(trigger)
            .when_some(popup, |el, popup| {
                el.on_children_prepainted(move |bounds, window, cx| {
                    let Some((trigger, popup)) = bounds.first().zip(popup.borrow_mut().take())
                    else {
                        return;
                    };
                    let viewport = window.viewport_size();
                    let margin = px(8.0);
                    let cap = (viewport.height * 0.5 - px(24.0)).clamp(px(1.0), px(340.0));
                    let width =
                        (viewport.width - margin * 2.0).clamp(px(1.0), px(SEAT_MENU_MAX_WIDTH));
                    let mut popup = popup
                        .min_w(width.min(px(180.0)))
                        .max_w(width)
                        .max_h(cap)
                        .into_any_element();
                    let measured = popup.layout_as_root(
                        size(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
                        window,
                        cx,
                    );
                    let gap = px(3.0);
                    let max_x = (viewport.width - measured.width - margin).max(margin);
                    let max_y = (viewport.height - measured.height - margin).max(margin);
                    let below = trigger.bottom() + gap;
                    let above = trigger.top() - gap - measured.height;
                    let left = trigger.left();
                    let right = trigger.right() - measured.width;
                    let x = if left <= max_x { left } else { right }.clamp(margin, max_x);
                    let y = if below <= max_y || above < margin {
                        below
                    } else {
                        above
                    }
                    .clamp(margin, max_y);
                    // Draw across the setup page's scroll clip while keeping the trigger's position.
                    window.defer_draw(popup, point(x, y), 1, None);
                })
            })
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
            .gap(px(8.0))
            .py(px(6.0))
            .cursor_pointer()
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
            .child(checkbox(
                theme,
                SharedString::from(format!("planning-setup-include-me-box-{}", room.display())),
                checked,
                true,
            ))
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
            .gap(px(8.0))
            .px(px(13.0))
            .py(px(8.0))
            .child(glyph(Glyph::Right, 14.0, c.button_text))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.setup_start_meeting(&room_start, &slot_start, cx);
            }))
            .into_any_element()
        } else {
            let id =
                SharedString::from(format!("planning-setup-start-disabled-{}", room.display()));
            let start = disabled(button(theme, id, start_label, true), theme, true)
                .gap(px(8.0))
                .px(px(13.0))
                .py(px(8.0))
                .child(glyph(Glyph::Right, 14.0, c.button_text));
            match blocker {
                Some(reason) => start
                    .tooltip(wrapped_tip(
                        reason.to_owned().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                        s.chair_tooltip_width,
                    ))
                    .into_any_element(),
                None => start.into_any_element(),
            }
        };

        div()
            .mt(px(self.setup_spacing(room).footer_top))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(include_me)
            .child(start_control)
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
            ui.menu_cursor = None;
            ui.menu_scroll = ScrollHandle::new();
            if kind == SelectorKind::Model {
                ui.model_query.clear();
                ui.model_scroll = UniformListScrollHandle::new();
            }
            Some((seat, kind))
        };
        cx.notify();
    }

    /// Gives the selected new draft its starting guests, once the catalog is known.
    pub(super) fn setup_seed_guests(&mut self, room: &Path) {
        let Some(catalog) = self.meetings.catalog(room) else {
            return;
        };
        let Some(mut draft) = self
            .meetings
            .tab(room)
            .and_then(|tab| tab.selected_draft())
            .cloned()
        else {
            return;
        };
        seed_guests(&mut draft, catalog, self.setup_room_files(room));
        if let Some(selected) = self
            .meetings
            .tab_mut(room)
            .and_then(|tab| tab.selected_draft_mut())
        {
            *selected = draft;
        }
    }

    fn setup_add_guest(&mut self, room: &Path, slot: &str, cx: &mut Context<Self>) {
        let Some(catalog) = self.meetings.catalog(room) else {
            return;
        };
        let Some(draft) = self.meetings.tab(room).and_then(|tab| tab.draft(slot)) else {
            return;
        };
        let Some(guest) = default_guest(draft, catalog, self.setup_room_files(room)) else {
            return;
        };
        if let Some(draft) = self.meetings.tab_mut(room).and_then(|t| t.draft_mut(slot)) {
            draft.add_guest(guest.runs_on, guest.role, guest.instructions);
        }
        // The state starts a read of the room's files, which the new row reports on.
        let ui = self.meetings.ensure_setup_ui(room, cx);
        ui.open_menu = None;
        ui.topic_focused = false;
        self.meetings.dismiss_start_error(room);
        cx.notify();
    }

    /// Writes `conversation = true` for `account` off the UI thread, then reads the room again.
    fn setup_allow_conversation(&mut self, room: &Path, account: &str, cx: &mut Context<Self>) {
        let room_path = room.to_owned();
        let account = account.to_owned();
        cx.spawn(async move |this, cx| {
            let (write_room, write_account) = (room_path.clone(), account.clone());
            let saved = cx
                .background_executor()
                .spawn(async move {
                    settings_view::allow_conversation(&write_room, &write_account)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(ui) = this.meetings.setup_ui_mut(&room_path) {
                    ui.conversation_error = saved.err().map(|error| (account, error));
                    ui.reload_edit_room();
                    this.meetings.dismiss_start_error(&room_path);
                    cx.notify();
                }
            });
        })
        .detach();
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
            self.meetings.dismiss_start_error(room);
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
            let previous = draft.guest(seat).map(|guest| guest.runs_on.clone());
            let other = draft
                .guests
                .iter()
                .find(|guest| guest.seat != seat && guest.runs_on.account.as_str() == account)
                .map(|guest| guest.seat);
            draft.set_guest_runs_on(seat, runs_on);
            if let (Some(previous), Some(other)) = (previous, other) {
                draft.set_guest_runs_on(other, previous);
            }
        }
        if let Some(ui) = self.meetings.setup_ui_mut(room) {
            ui.open_menu = None;
            ui.reload_edit_room();
            self.meetings.dismiss_start_error(room);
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
            self.meetings.dismiss_start_error(room);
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
            self.meetings.dismiss_start_error(room);
        }
        cx.notify();
    }

    fn setup_start_meeting(&mut self, room: &Path, slot: &str, cx: &mut Context<Self>) {
        let empty_catalog = ParticipantCatalog::default();
        let Some(tab) = self.meetings.tab(room) else {
            return;
        };
        let Some(draft) = tab.draft(slot).cloned() else {
            return;
        };
        let catalog = self.meetings.catalog(room).unwrap_or(&empty_catalog);
        if !tab
            .slots()
            .iter()
            .any(|entry| entry.name == slot && entry.active.is_none())
            || start_block_reason(&draft, catalog).is_some()
        {
            return;
        }
        let operation = Operation::Start(room.to_owned());
        if !self.meetings.operations.begin(&operation) {
            return;
        }
        if let Some(tab) = self.meetings.tab_mut(room) {
            tab.invalidate_refresh();
        }
        let ui = self.meetings.ensure_setup_ui(room, cx);
        ui.open_menu = None;
        ui.topic_focused = false;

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
            let result: Result<(String, RunningUpdate, ParticipantCatalog), StartErr> = cx
                .background_executor()
                .spawn(async move {
                    let now = Utc::now();
                    let edit_room =
                        EditRoom::load(&load_path).map_err(|e| (format!("{e:#}"), None, None))?;
                    let catalog = meeting_catalog::load(Some(&load_path), &settings, now);
                    let participants = catalog_to_participants(&catalog);
                    // Never send "can edit" for a guest that cannot.
                    let mut setup = setup;
                    for guest in &mut setup.guests {
                        if guest.can_edit && edit_room.block(&catalog, guest).is_some() {
                            guest.can_edit = false;
                        }
                    }

                    let id = match meeting_id {
                        Some(id) => id,
                        None => Meeting::create(&load_path, &title, &topic, now)
                            .map_err(|e| (format!("{e:#}"), None, Some(catalog.clone())))?
                            .id()
                            .to_owned(),
                    };

                    let update = Meeting::update_running(&load_path, &id, now, |meeting| {
                        meeting.set_subject(&title, &topic)?;
                        meeting.select_slot(&slot_name)?;
                        if let Some(leader) = leader {
                            meeting.set_leader(leader)?;
                        }
                        meeting.set_setup(setup)?;
                        meeting.start_checked(
                            Actor::Person,
                            &participants,
                            &edit_room.routing,
                            &edit_room.policy,
                            now,
                        )?;
                        Ok(())
                    });
                    match update {
                        Ok(update) => Ok((id, update, catalog)),
                        Err(error) => Err((format!("{error:#}"), Some(id), Some(catalog))),
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let operation = Operation::Start(room_path.clone());
                match result {
                    Ok((id, update, catalog)) => {
                        this.meetings.finish(&operation, Ok(()));
                        this.meetings.set_catalog(&room_path, catalog);
                        if let Some(tab) = this.meetings.tab_mut(&room_path)
                            && let Some(token) = tab.begin_refresh()
                        {
                            if let Some(draft) = tab.draft_mut(&slot_for_ui) {
                                draft.meeting_id = Some(id.clone());
                            }
                            let rooms = update.into_rooms(tab.rooms());
                            tab.apply_refresh(token, Ok(rooms));
                        }
                        this.sync_planning_leader(&room_path);
                        this.launch_conductor(&room_path, &id, cx);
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
                        this.meetings.finish(&operation, Err(error));
                    }
                }
                cx.notify();
            });
        });

        self.meetings.operation_tasks.insert(operation, task);
        cx.notify();
    }
}

// ---------------------------------------------------------------------------------------------
// Small drawing helpers.
// ---------------------------------------------------------------------------------------------

/// Keeps the mouse off `content`, at `opacity`, while `inert`.
fn inert(content: Div, inert: bool, opacity: f32) -> Div {
    if !inert {
        return content;
    }
    div()
        .relative()
        .child(content.opacity(opacity))
        .child(div().absolute().top_0().left_0().size_full().occlude())
}

/// Draws nothing; notes the window height and redraws when it calls for other spacing.
fn watch_window_height(seen: Rc<Cell<f32>>) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            let height = f32::from(window.viewport_size().height);
            let before = Spacing::for_window_height(seen.replace(height));
            if before != Spacing::for_window_height(height) {
                window.request_animation_frame();
            }
        },
    )
    .absolute()
    .size_0()
}

/// The mockup's `small`: 12px muted.
fn small_text(theme: &Theme, text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.0))
        .text_color(hsla(theme.colors.muted))
        .child(text.into())
}

/// The mockup's line icons that the shared set does not have, on its 24x24 grid.
#[derive(Clone, Copy)]
pub(super) enum Glyph {
    Check,
    Close,
    Down,
    Note,
    Plus,
    Right,
    Spark,
}

pub(super) fn glyph(kind: Glyph, size: f32, color: Color) -> impl IntoElement {
    let color = hsla(color);
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let o =
                |x: f32, y: f32| bounds.origin + point(px(x * size / 24.0), px(y * size / 24.0));
            let width = 1.7 * size / 24.0;
            let mut path = line_path(width);
            let lines: &[&[(f32, f32)]] = match kind {
                Glyph::Check => &[&[(4., 12.), (9., 17.), (20., 6.)]],
                Glyph::Close => &[&[(6., 6.), (18., 18.)], &[(6., 18.), (18., 6.)]],
                Glyph::Down => &[&[(6., 9.), (12., 15.), (18., 9.)]],
                Glyph::Note => &[
                    &[(4., 18.), (4., 5.), (13., 5.)],
                    &[(4., 18.), (4., 20.), (8., 18.), (17., 18.), (17., 12.)],
                    &[
                        (10., 13.),
                        (11., 9.),
                        (18., 2.),
                        (21., 5.),
                        (14., 12.),
                        (10., 13.),
                    ],
                ],
                Glyph::Plus => &[&[(12., 5.), (12., 19.)], &[(5., 12.), (19., 12.)]],
                Glyph::Right => &[&[(9., 6.), (15., 12.), (9., 18.)]],
                Glyph::Spark => &[&[(18., 2.), (18., 8.)], &[(15., 5.), (21., 5.)]],
            };
            for line in lines {
                path.move_to(o(line[0].0, line[0].1));
                for &(x, y) in &line[1..] {
                    path.line_to(o(x, y));
                }
            }
            if matches!(kind, Glyph::Spark) {
                path.move_to(o(10., 4.));
                path.curve_to(o(18., 13.), o(10., 13.));
                path.curve_to(o(10., 21.), o(10., 13.));
                path.curve_to(o(2., 13.), o(10., 13.));
                path.curve_to(o(10., 4.), o(10., 13.));
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(size))
    .flex_none()
}

fn line_path(width: f32) -> PathBuilder {
    PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        miter_limit: 4.,
    }))
}

/// A [`glyph`] in `base` that turns `over` while the pointer is on the group.
pub(super) fn hover_glyph(
    group: SharedString,
    kind: Glyph,
    size: f32,
    base: Color,
    over: Color,
) -> Div {
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .child(
            div()
                .group_hover(group.clone(), |style| style.invisible())
                .child(glyph(kind, size, base)),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .invisible()
                .group_hover(group, |style| style.visible())
                .child(glyph(kind, size, over)),
        )
}

/// The 14px ring whose top and right turn once per period.
pub(super) fn spinner(theme: &Theme, frame: Rc<MotionFrame>) -> impl IntoElement {
    let track = hsla(theme.colors.line);
    let arc = hsla(theme.colors.blue);
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            static START: OnceLock<Instant> = OnceLock::new();
            let turn = if super::super::motion::moving() {
                // It waits for another program, so it must not redraw at the display's rate.
                if window.is_visible() && bounds.intersects(&window.content_mask().bounds) {
                    frame.painted(Instant::now() + MOTION_FRAME);
                }
                let elapsed = START.get_or_init(Instant::now).elapsed().as_secs_f32();
                (elapsed / SPINNER_PERIOD_S).fract()
            } else {
                0.0
            };
            // `from` and `sweep` are in turns, clockwise from three o'clock.
            let mut ring = |from: f32, sweep: f32, color: gpui::Hsla| {
                let mut path = line_path(2.0);
                for step in 0..=24 {
                    let angle = (from + sweep * step as f32 / 24.0) * std::f32::consts::TAU;
                    let at = bounds.origin
                        + point(px(7.0 + 6.0 * angle.cos()), px(7.0 + 6.0 * angle.sin()));
                    if step == 0 {
                        path.move_to(at);
                    } else {
                        path.line_to(at);
                    }
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            };
            ring(0.0, 1.0, track);
            ring(turn - 0.375, 0.5, arc);
        },
    )
    .size(px(14.0))
    .flex_none()
}

/// How a [`seat_pick`] shows its label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickLabel {
    /// The agent's name, whole.
    Name,
    /// The model, larger.
    Headline,
    Plain,
}

/// A borderless picker of a guest line.
fn seat_pick(
    theme: &Theme,
    id: SharedString,
    label: &str,
    open: bool,
    has_error: bool,
    enabled: bool,
    style: PickLabel,
) -> Stateful<Div> {
    let c = &theme.colors;
    let text = div().whitespace_nowrap().child(label.to_owned());
    // Only the model, which has the whole column, may shrink: in a box as wide as its content,
    // an ellipsis cuts a label that has room.
    let text = if style == PickLabel::Headline {
        text.min_w_0().overflow_hidden().text_ellipsis()
    } else {
        text.flex_none()
    };
    div()
        .id(id.clone())
        .group(id.clone())
        .flex()
        .items_center()
        .gap(px(5.0))
        .px(px(5.0))
        .py(px(2.0))
        .mx(px(-5.0))
        // No width cap: the stretched box takes back what the negative margins remove.
        .when(style == PickLabel::Headline, |el| el.min_w_0())
        .rounded(px(theme.radii.button))
        .when(style == PickLabel::Headline, |el| {
            el.text_size(px(16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.ink))
        })
        .when(has_error, |el| el.text_color(hsla(c.bad)))
        .when(open, |el| el.bg(hsla(c.hover)))
        .when(enabled, |el| {
            el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
        })
        .child(text)
        .when(enabled, |el| {
            el.child(hover_glyph(id, Glyph::Down, 13.0, c.faint, c.text))
        })
}

type SeatPick = Rc<dyn Fn(&mut RoomiaApp, &mut Context<RoomiaApp>)>;

struct SeatChoice {
    row: usize,
    selected: bool,
    pick: SeatPick,
}

struct SeatMenu {
    id: SharedString,
    rows: Vec<AnyElement>,
    choices: Vec<SeatChoice>,
    cursor: Option<usize>,
    scroll: ScrollHandle,
}

impl SeatMenu {
    fn new(ui: &SetupUiState, id: SharedString) -> Self {
        Self {
            id,
            rows: Vec::new(),
            choices: Vec::new(),
            cursor: ui.menu_cursor,
            scroll: ui.menu_scroll.clone(),
        }
    }

    fn row(&mut self, row: impl IntoElement) {
        self.rows.push(row.into_any_element());
    }

    fn choice(
        &mut self,
        row: Stateful<Div>,
        selected: bool,
        theme: &Theme,
        cx: &mut Context<RoomiaApp>,
        pick: impl Fn(&mut RoomiaApp, &mut Context<RoomiaApp>) + 'static,
    ) {
        let pick: SeatPick = Rc::new(pick);
        let click = pick.clone();
        let active = self.cursor == Some(self.choices.len());
        self.choices.push(SeatChoice {
            row: self.rows.len(),
            selected,
            pick,
        });
        self.row(
            row.when(active, |el| el.bg(hsla(theme.colors.hover)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| click(this, cx))),
        );
    }

    fn finish(self, theme: &Theme) -> (Stateful<Div>, SeatNavigation) {
        let initial = self.choices.iter().position(|choice| choice.selected);
        if self.scroll.bounds().size.height == px(0.0)
            && let Some(index) = initial
        {
            self.scroll.scroll_to_item(self.choices[index].row);
        }
        let card = seat_menu_card(theme, self.id)
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(self.rows);
        let choices = Rc::new(self.choices);
        let navigation = SeatNavigation {
            len: choices.len(),
            initial,
            pick: Box::new({
                let choices = choices.clone();
                move |index, this, cx| (choices[index].pick)(this, cx)
            }),
            scroll: Box::new(move |index| self.scroll.scroll_to_item(choices[index].row)),
        };
        (card, navigation)
    }
}

type PickSeatChoice = Box<dyn Fn(usize, &mut RoomiaApp, &mut Context<RoomiaApp>)>;

struct SeatNavigation {
    len: usize,
    initial: Option<usize>,
    pick: PickSeatChoice,
    scroll: Box<dyn Fn(usize)>,
}

fn seat_menu_card(theme: &Theme, id: SharedString) -> Stateful<Div> {
    let c = &theme.colors;
    div()
        .id(id)
        .flex()
        .flex_col()
        .p(px(5.0))
        .text_size(px(13.0))
        .text_color(hsla(c.text))
        .rounded(px(theme.radii.card))
        .border_1()
        .border_color(hsla(c.strong))
        .bg(hsla(c.raised))
        .map(|el| card_shadow(el, theme))
        .whitespace_nowrap()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// A selectable row of a [`seat_menu`].
fn menu_row(theme: &Theme, id: ElementId, label: &str, selected: bool) -> Stateful<Div> {
    let c = &theme.colors;
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(9.0))
        .py(px(6.0))
        .rounded(px(theme.radii.button))
        .cursor_pointer()
        .text_size(px(13.0))
        .text_color(hsla(if selected { c.highlight } else { c.text }))
        .when(selected, |el| el.bg(hsla(c.wash)))
        .hover(|style| style.bg(hsla(c.hover)))
        .child(div().flex_1().min_w_0().truncate().child(label.to_owned()))
        .when(selected, |el| {
            el.child(glyph(Glyph::Check, 15.0, c.highlight))
        })
}

fn provider_of(entry: &ParticipantOption) -> Option<&str> {
    let provider = entry.opencode_provider.as_ref()?;
    Some(
        provider
            .name
            .as_deref()
            .unwrap_or_else(|| words::provider_zen()),
    )
}

enum ModelMenuRow {
    Provider(String),
    Model {
        id: Option<String>,
        label: String,
        selected: bool,
        permission: ModelPermission,
        availability: Availability,
    },
}

impl ModelMenuRow {
    fn is_selectable(&self) -> bool {
        matches!(self, Self::Model { permission, availability, .. }
            if *permission != ModelPermission::Blocked && availability.is_available())
    }

    fn is_selected(&self) -> bool {
        matches!(self, Self::Model { selected: true, .. })
    }

    fn model_id(&self) -> Option<&str> {
        match self {
            Self::Model { id, .. } => id.as_deref(),
            Self::Provider(_) => None,
        }
    }

    /// Roughly how many characters the row takes, to pick the one that sizes the menu.
    fn text_len(&self) -> usize {
        match self {
            Self::Provider(title) => title.chars().count(),
            Self::Model {
                label,
                selected,
                permission,
                availability,
                ..
            } => {
                let extra = if !self.is_selectable() {
                    model_unavailability_reason(*permission, availability)
                        .chars()
                        .count()
                        + 2
                } else {
                    let degraded = availability_reason(availability).chars().count();
                    // The check mark of the selected row.
                    degraded + if *selected { 3 } else { 0 }
                };
                label.chars().count() + extra
            }
        }
    }

    /// `divided` draws the line between a provider group and the rows above it.
    fn render(&self, theme: &Theme, id: ElementId, active: bool, divided: bool) -> Stateful<Div> {
        let c = &theme.colors;
        match self {
            Self::Provider(title) => small_text(theme, title.clone())
                .id(id)
                .flex()
                .items_center()
                .px(px(9.0))
                .when(divided, |el| el.border_t_1().border_color(hsla(c.line))),
            Self::Model {
                label,
                selected,
                permission,
                availability,
                ..
            } => {
                if !self.is_selectable() {
                    let reason = model_unavailability_reason(*permission, availability);
                    return disabled_menu_row(theme, id, label, &reason);
                }
                menu_row(theme, id, label, *selected)
                    .when(active, |el| el.bg(hsla(c.hover)))
                    .when(
                        matches!(availability, Availability::Degraded { .. }),
                        |el| {
                            el.child(
                                div()
                                    .text_size(px(theme.sizes.text_small))
                                    .text_color(hsla(c.warn))
                                    .child(availability_reason(availability)),
                            )
                        },
                    )
            }
        }
    }
}

fn widest_model_row(rows: &[ModelMenuRow]) -> Option<usize> {
    rows.iter()
        .enumerate()
        .max_by_key(|(_, row)| row.text_len())
        .map(|(index, _)| index)
}

fn model_menu_label(entry: &ParticipantOption) -> &str {
    if entry.model.is_some() {
        &entry.label
    } else {
        words::default_model()
    }
}

/// Keep the catalog's provider order and status labels while filtering by provider, label or id.
fn model_menu_rows(guest: &Guest, catalog: &ParticipantCatalog, query: &str) -> Vec<ModelMenuRow> {
    let mut group_indices = HashMap::new();
    let mut groups: Vec<(Option<&str>, Vec<&ParticipantOption>)> = Vec::new();
    for entry in catalog.for_account(&guest.runs_on.account) {
        let provider = provider_of(entry);
        let index = *group_indices.entry(provider).or_insert_with(|| {
            groups.push((provider, Vec::new()));
            groups.len() - 1
        });
        groups[index].1.push(entry);
    }

    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
    for (provider, entries) in groups {
        let status = provider.and_then(|provider| {
            entries.iter().find_map(|entry| match entry.availability {
                Availability::CooldownUntil { .. } => Some(words::provider_resting(provider)),
                Availability::ProviderUnavailable { .. } => {
                    Some(words::provider_unavailable(provider))
                }
                _ => None,
            })
        });
        let matches_provider = provider.is_some_and(|name| name.to_lowercase().contains(&query));
        let matches = |entry: &&ParticipantOption| {
            query.is_empty()
                || matches_provider
                || model_menu_label(entry).to_lowercase().contains(&query)
                || entry
                    .model
                    .as_deref()
                    .is_some_and(|id| id.to_lowercase().contains(&query))
        };
        let mut matching = entries.into_iter().filter(matches).peekable();
        if let Some(provider) = provider
            && (status.is_some() || matching.peek().is_some())
        {
            rows.push(ModelMenuRow::Provider(
                status.unwrap_or_else(|| provider.to_owned()),
            ));
        }
        rows.extend(matching.map(|entry| ModelMenuRow::Model {
            id: entry.model.clone(),
            label: model_menu_label(entry).to_owned(),
            selected: entry.model == guest.runs_on.model,
            permission: entry.permission,
            availability: entry.availability.clone(),
        }));
    }
    rows
}

/// The CLI behind `account`, or the account name when the catalog does not know it.
fn program_of(catalog: &ParticipantCatalog, account: &str) -> String {
    catalog
        .for_account(account)
        .next()
        .map_or_else(|| account.to_owned(), |entry| entry.program.clone())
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
        .px(px(9.0))
        .py(px(6.0))
        .text_size(px(13.0))
        .text_color(hsla(c.text))
        .opacity(0.5)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(div().min_w_0().truncate().child(label.to_owned()))
        .child(
            div()
                .max_w(relative(0.6))
                .truncate()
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

/// Why `account` cannot be a guest, even one that edits nothing; `None` if it can. Before the
/// room's files are read, only what the CLI itself rules out is known.
fn guest_refusal(room: Option<&EditRoom>, account: &str, program: &str) -> Option<String> {
    let adapter = Agent::parse(program).ok()?;
    if !permissions::needs_shell_to_read(adapter) && !contract::of(adapter).shell_off {
        return Some(words::guest_no_shell(program));
    }
    let room = room?;
    let probe = Guest {
        seat: 1,
        runs_on: Seat {
            account: account.to_owned(),
            model: None,
            effort: None,
        },
        role: String::new(),
        instructions: String::new(),
        can_edit: false,
    };
    probe
        .permissions(adapter, &room.routing, &room.policy)
        .err()
        .map(|error| error.to_string())
}

/// Picks the first selectable participant that can be a guest, preferring an account not already
/// seated.
fn pick_default_participant<'a>(
    catalog: &'a ParticipantCatalog,
    used_accounts: &[String],
    room: Option<&EditRoom>,
) -> Option<&'a ParticipantOption> {
    let can_guest =
        |entry: &&ParticipantOption| guest_refusal(room, &entry.account, &entry.program).is_none();
    catalog
        .selectable()
        .filter(can_guest)
        .find(|entry| !used_accounts.iter().any(|acc| acc == &entry.account))
        .or_else(|| catalog.selectable().find(can_guest))
}

/// The guest "Add guest" seats in `draft`, with what Start needs already filled in; `None` if no
/// participant can be one.
fn default_guest(
    draft: &SetupDraft,
    catalog: &ParticipantCatalog,
    room: Option<&EditRoom>,
) -> Option<Guest> {
    let used: Vec<String> = draft
        .guests
        .iter()
        .map(|guest| guest.runs_on.account.clone())
        .collect();
    let participant = pick_default_participant(catalog, &used, room)?;
    let seat =
        (1..=MAX_GUESTS as u8).find(|&n| draft.guests.iter().all(|guest| guest.seat != n))?;
    let (role, instructions) = words::guest_default_brief(seat);
    Some(Guest {
        seat,
        runs_on: participant.to_seat(participant.default_effort),
        role: role.to_owned(),
        instructions: instructions.to_owned(),
        can_edit: false,
    })
}

/// Adds the starting guests to a draft that was never saved and has had none. They are not the
/// person's edit, so `dirty` stays as it was.
fn seed_guests(draft: &mut SetupDraft, catalog: &ParticipantCatalog, room: Option<&EditRoom>) {
    if draft.seeded || draft.meeting_id.is_some() || !draft.guests.is_empty() {
        return;
    }
    let dirty = draft.dirty;
    for _ in 0..STARTING_GUESTS {
        let Some(guest) = default_guest(draft, catalog, room) else {
            break;
        };
        draft.add_guest(guest.runs_on, guest.role, guest.instructions);
    }
    draft.seeded = !draft.guests.is_empty();
    draft.dirty = dirty;
}

/// The first guest that Start would refuse for what the room's files say, and why.
fn guest_block_reason(
    draft: &SetupDraft,
    catalog: &ParticipantCatalog,
    room: Option<&EditRoom>,
) -> Option<String> {
    draft.guests.iter().find_map(|guest| {
        let account = &guest.runs_on.account;
        let reason = guest_refusal(room, account, &program_of(catalog, account)).or_else(|| {
            room.is_some_and(|room| room.needs_conversation(account))
                .then(|| words::needs_conversation(account))
        })?;
        Some(words::blocker_guest_seat(guest.seat, &reason))
    })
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
    model_unavailability_reason(entry.permission, &entry.availability)
}

fn model_unavailability_reason(permission: ModelPermission, availability: &Availability) -> String {
    if permission == ModelPermission::Blocked {
        return words::reason_blocked().to_owned();
    }
    let reason = availability_reason(availability);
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

fn effort_option_label(option: &EffortOption) -> String {
    match option.effort {
        Some(effort) => words::effort_name(effort).to_owned(),
        None => title_case(&option.id),
    }
}

fn title_case(text: &str) -> String {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(text.len());
    out.extend(first.to_uppercase());
    out.push_str(chars.as_str());
    out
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
    use roomia_core::adapter::Effort;
    use roomia_i18n::t;

    pub fn add_guest() -> &'static str {
        t("meeting.setup_add_guest", "Add guest")
    }
    pub fn allow_conversation() -> &'static str {
        t("meeting.setup_allow_conversation", "Allow conversations")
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
    pub fn edit_checking() -> &'static str {
        t(
            "meeting.setup_edit_checking",
            "Checking whether this guest can edit…",
        )
    }
    pub fn edit_no_checkout() -> &'static str {
        t(
            "meeting.setup_edit_no_checkout",
            "This room does not give jobs their own checkout.",
        )
    }
    pub fn edit_checkout_unavailable(reason: &str) -> String {
        t(
            "meeting.setup_edit_checkout_unavailable",
            "No isolated checkout: {reason}.",
        )
        .replace("{reason}", reason)
    }
    pub fn edit_off(reason: &str) -> String {
        t("meeting.setup_edit_off", "Editing is off: {reason}").replace("{reason}", reason)
    }
    pub fn edit_role(account: &str) -> String {
        t(
            "meeting.setup_edit_role",
            "The role of {account} cannot edit files.",
        )
        .replace("{account}", account)
    }
    pub fn edit_unreadable() -> &'static str {
        t(
            "meeting.setup_edit_unreadable",
            "The room settings could not be read.",
        )
    }
    pub fn effort_name(effort: Effort) -> &'static str {
        match effort {
            Effort::Low => t("meeting.setup_effort_low", "Low"),
            Effort::Medium => t("meeting.setup_effort_medium", "Medium"),
            Effort::High => t("meeting.setup_effort_high", "High"),
            Effort::Xhigh => t("meeting.setup_effort_xhigh", "Xhigh"),
            Effort::Max => t("meeting.setup_effort_max", "Max"),
            Effort::Ultra => t("meeting.setup_effort_ultra", "Ultra"),
        }
    }
    pub fn effort_value(effort: &str) -> String {
        t("meeting.setup_effort_value", "{effort} effort").replace("{effort}", effort)
    }
    /// The role name and instructions a new guest gets in `seat`.
    pub fn guest_default_brief(seat: u8) -> (&'static str, &'static str) {
        match seat {
            1 => (
                t("meeting.setup_role_architect", "Architect"),
                t(
                    "meeting.setup_role_architect_brief",
                    "Find the smallest useful release. Separate what can ship first from what can wait.",
                ),
            ),
            2 => (
                t("meeting.setup_role_researcher", "Researcher"),
                t(
                    "meeting.setup_role_researcher_brief",
                    "Check the evidence behind each claim. Ask the leader for command output and flag anything we cannot verify.",
                ),
            ),
            _ => (
                t("meeting.setup_role_critic", "Critic"),
                t(
                    "meeting.setup_role_critic_brief",
                    "Challenge the release criteria. Find a failure mode and propose a check that would catch it.",
                ),
            ),
        }
    }
    pub fn guest_no_shell(agent: &str) -> String {
        t(
            "meeting.setup_guest_no_shell",
            "{agent} cannot turn its shell off, so it cannot be a guest.",
        )
        .replace("{agent}", agent)
    }
    pub fn needs_conversation(account: &str) -> String {
        t(
            "meeting.setup_needs_conversation",
            "{account} does not allow conversations.",
        )
        .replace("{account}", account)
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
    pub fn meeting_chair() -> &'static str {
        t("meeting.chat_chair", "Meeting chair")
    }
    pub fn model_filter() -> &'static str {
        t("meeting.setup_model_filter", "Type to filter models")
    }
    pub fn model_no_match() -> &'static str {
        t("meeting.setup_model_no_match", "No matching model")
    }
    pub fn new_meeting() -> &'static str {
        t("meeting.new_meeting", "New meeting")
    }
    pub fn leader_none() -> &'static str {
        t("meeting.setup_leader_none", "No leader configured")
    }
    pub fn provider_resting(provider: &str) -> String {
        t("meeting.setup_provider_resting", "{provider} · resting").replace("{provider}", provider)
    }

    pub fn provider_unavailable(provider: &str) -> String {
        t(
            "meeting.setup_provider_unavailable",
            "{provider} · unavailable",
        )
        .replace("{provider}", provider)
    }

    pub fn provider_zen() -> &'static str {
        t("meeting.setup_provider_zen", "Zen")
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
    use roomia_core::settings::{AccountPermissions, Settings};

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
        let first = pick_default_participant(&catalog, &[], None).unwrap();
        assert_eq!(first.account, "claude");
        let second = pick_default_participant(&catalog, &["claude".to_owned()], None).unwrap();
        assert_eq!(second.account, "codex");
    }

    /// A catalog of one model for each program, on the account of the same name.
    fn catalog_of(programs: &[&str]) -> ParticipantCatalog {
        let now = Utc.with_ymd_and_hms(2026, 12, 29, 20, 0, 0).unwrap();
        let catalogs = programs
            .iter()
            .map(|&program| {
                let catalog = AccountCatalog {
                    program: program.to_owned(),
                    models: vec![CatalogEntry {
                        id: format!("{program}-model-high"),
                        label: format!("{program} model"),
                    }],
                    efforts: Vec::new(),
                    updated_at: Some(now),
                    attempted_at: Some(now),
                    error: None,
                    refreshed: true,
                };
                (program.to_owned(), catalog)
            })
            .collect::<BTreeMap<_, _>>();
        ParticipantCatalog::build(
            &catalogs,
            &Settings::default(),
            &PinState::default(),
            &BTreeMap::new(),
            now,
        )
    }

    /// A room with `routing` as its routing.toml.
    fn room_with(routing: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sessions.json"), "{}").unwrap();
        std::fs::write(dir.path().join("routing.toml"), routing).unwrap();
        dir
    }

    #[test]
    fn a_guest_that_does_not_edit_is_offered_only_agents_that_can_guest() {
        let dir = room_with("[agy]\nrole = 'junior'\n[cursor]\n");
        let files = EditRoom::load(dir.path()).unwrap();
        let catalog = catalog_of(&["agy", "cursor"]);

        assert_eq!(guest_refusal(Some(&files), "agy", "agy"), None);
        // Known from the CLI alone, before the room is read.
        assert_eq!(
            guest_refusal(None, "cursor", "cursor"),
            Some(words::guest_no_shell("cursor"))
        );
        for used in [Vec::new(), vec!["agy".to_owned()]] {
            let picked = pick_default_participant(&catalog, &used, Some(&files)).unwrap();
            assert_eq!(picked.account, "agy");
        }
        assert!(pick_default_participant(&catalog_of(&["cursor"]), &[], None).is_none());
    }

    #[test]
    fn a_guest_without_conversations_is_reported_before_start_and_can_be_allowed() {
        let dir = room_with("[codex]\n");
        let catalog = catalog_of(&["codex"]);
        let mut draft = SetupDraft::new("Atlas", None);
        let guest = default_guest(&draft, &catalog, None).unwrap();
        draft.add_guest(guest.runs_on, guest.role, guest.instructions);

        let files = EditRoom::load(dir.path()).unwrap();
        assert!(files.needs_conversation("codex"));
        assert_eq!(
            guest_block_reason(&draft, &catalog, Some(&files)),
            Some(words::blocker_guest_seat(
                1,
                &words::needs_conversation("codex")
            ))
        );

        settings_view::allow_conversation(dir.path(), "codex").unwrap();
        let files = EditRoom::load(dir.path()).unwrap();
        assert!(!files.needs_conversation("codex"));
        assert_eq!(guest_block_reason(&draft, &catalog, Some(&files)), None);
    }

    #[test]
    fn a_new_guest_has_instructions_and_does_not_block_start() {
        let catalog = sample_catalog();
        let mut draft = SetupDraft::new("Atlas", None);
        draft.set_topic("Ship M06");
        draft.set_leader(Some(Seat {
            account: "claude".into(),
            model: None,
            effort: None,
        }));
        let guest = default_guest(&draft, &catalog, None).unwrap();
        assert_eq!(
            (guest.role.as_str(), guest.instructions.as_str()),
            words::guest_default_brief(1)
        );
        assert!(!guest.can_edit);
        draft.add_guest(guest.runs_on, guest.role, guest.instructions);
        assert_eq!(start_block_reason(&draft, &catalog), None);
    }

    #[test]
    fn a_new_draft_starts_with_two_guests_once() {
        let catalog = sample_catalog();
        let mut draft = SetupDraft::new("Atlas", None);
        seed_guests(&mut draft, &catalog, None);
        let roles: Vec<&str> = draft.guests.iter().map(|g| g.role.as_str()).collect();
        assert_eq!(
            roles,
            [
                words::guest_default_brief(1).0,
                words::guest_default_brief(2).0
            ]
        );
        assert!(!draft.dirty);

        draft.remove_guest(1);
        draft.remove_guest(2);
        seed_guests(&mut draft, &catalog, None);
        assert!(draft.guests.is_empty());
    }

    #[test]
    fn model_filter_keeps_unavailable_provider_visible_and_unselectable() {
        use meeting_catalog::OpenCodeProviderInfo;

        let mut catalog = sample_catalog();
        for entry in catalog
            .participants
            .iter_mut()
            .filter(|entry| entry.account == "claude")
        {
            let provider = if entry.label.contains("Sonnet") {
                "ready"
            } else {
                "resting"
            };
            entry.opencode_provider = Some(OpenCodeProviderInfo {
                name: Some(provider.into()),
                class: None,
                last_try_failed: false,
                zero_cost: false,
            });
            if provider == "resting" {
                entry.permission = ModelPermission::Direct;
                entry.availability = Availability::ProviderUnavailable {
                    provider: provider.into(),
                };
            }
        }
        let mut draft = SetupDraft::new("Atlas", None);
        draft.add_guest(
            Seat {
                account: "claude".into(),
                model: Some("claude-sonnet-5-6".into()),
                effort: None,
            },
            "Guest",
            "",
        );
        let guest = draft.guest(1).unwrap();

        let rows = model_menu_rows(guest, &catalog, "  SoNnEt ");
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|row| {
            matches!(row, ModelMenuRow::Provider(title) if title == &words::provider_unavailable("resting"))
                && !row.is_selectable()
        }));
        let matches: Vec<_> = rows.iter().filter_map(ModelMenuRow::model_id).collect();
        assert_eq!(matches, ["claude-sonnet-5-6"]);

        let rows = model_menu_rows(guest, &catalog, "RESTING");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].model_id(), Some("claude-opus-5-6"));
        assert!(rows.iter().all(|row| !row.is_selectable()));
    }

    #[test]
    fn effort_labels_use_title_case_and_effort_suffix() {
        assert_eq!(words::effort_name(Effort::Low), "Low");
        assert_eq!(words::effort_name(Effort::Medium), "Medium");
        assert_eq!(words::effort_name(Effort::High), "High");
        assert_eq!(words::effort_name(Effort::Xhigh), "Xhigh");
        assert_eq!(words::effort_name(Effort::Max), "Max");
        assert_eq!(words::effort_name(Effort::Ultra), "Ultra");
        assert_eq!(
            words::effort_value(words::effort_name(Effort::High)),
            "High effort"
        );
        assert_eq!(
            words::effort_value(words::default_effort()),
            "Default effort"
        );
        assert_eq!(
            effort_option_label(&EffortOption {
                id: "high".into(),
                effort: Some(Effort::High),
                permission: ModelPermission::Direct,
                unavailable: false,
            }),
            "High"
        );
        assert_eq!(
            effort_option_label(&EffortOption {
                id: "turbo".into(),
                effort: None,
                permission: ModelPermission::Direct,
                unavailable: true,
            }),
            "Turbo"
        );
    }
}
