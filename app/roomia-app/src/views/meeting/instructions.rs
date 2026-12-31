//! Guest instructions editor (plan row M07): a dialog over the setup page for one guest's role
//! name, instructions and edit permission. Nothing reaches the draft until Save.

use std::path::Path;

use gpui::{
    AnyElement, ClipboardItem, Context, Div, FocusHandle, FontWeight, HighlightStyle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, ScrollHandle,
    SharedString, Stateful, StatefulInteractiveElement, Styled, StyledText, div,
    prelude::FluentBuilder, px,
};
use roomia_core::meeting::Guest;

use super::{
    super::{
        RoomiaApp, hsla,
        widgets::{
            Icon, button, focus_ring, icon, modal_backdrop, modal_buttons, modal_card, modal_title,
            pressable, wrapped_tip,
        },
    },
    setup::{Glyph, glyph},
};
use crate::{
    state::{
        composer::{ComposerAction, ComposerState, KeyModifiers},
        line_input,
        meeting::SetupDraft,
    },
    theme::Theme,
};

const DIALOG_WIDTH: f32 = 460.0;
const ROLE_MAX_CHARS: usize = 30;
const BRIEF_MIN_HEIGHT: f32 = 140.0;
const BRIEF_MAX_HEIGHT: f32 = 240.0;
const SELECTION_ALPHA: f32 = 0.35;

/// The control of the dialog that takes the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Role,
    Brief,
    CanEdit,
}

/// Unsaved contents of the open instructions dialog.
pub(super) struct InstructionsEditor {
    slot: String,
    seat: u8,
    role: ComposerState,
    brief: ComposerState,
    can_edit: bool,
    field: Field,
    focus: FocusHandle,
    brief_scroll: ScrollHandle,
}

impl InstructionsEditor {
    fn new(slot: &str, guest: &Guest, focus: FocusHandle) -> Self {
        Self {
            slot: slot.to_owned(),
            seat: guest.seat,
            role: ComposerState::with_text(guest.role.as_str()),
            brief: ComposerState::with_text(guest.instructions.as_str()),
            can_edit: guest.can_edit,
            field: Field::Role,
            focus,
            brief_scroll: ScrollHandle::new(),
        }
    }

    /// The text field with the keyboard, if the switch does not have it.
    fn text_field(&mut self) -> Option<&mut ComposerState> {
        match self.field {
            Field::Role => Some(&mut self.role),
            Field::Brief => Some(&mut self.brief),
            Field::CanEdit => None,
        }
    }

    /// Inserts typed or pasted text. The role name is one line of limited length.
    fn insert(&mut self, text: &str) {
        match self.field {
            Field::Role => {
                let kept =
                    self.role.text().chars().count() - self.role.selected_text().chars().count();
                let fits: String = text
                    .chars()
                    .map(|ch| if ch.is_control() { ' ' } else { ch })
                    .take(ROLE_MAX_CHARS.saturating_sub(kept))
                    .collect();
                if !fits.is_empty() {
                    self.role.insert_text(&fits);
                }
            }
            Field::Brief => {
                self.brief.insert_text(text);
            }
            Field::CanEdit => {}
        }
    }

    /// Tab passes over the switch while it is disabled.
    fn next_field(&mut self, backwards: bool, switch_open: bool) {
        self.field = match (self.field, backwards) {
            (Field::Role, false) | (Field::CanEdit, true) => Field::Brief,
            (Field::Brief, false) if switch_open => Field::CanEdit,
            (Field::Role, true) if switch_open => Field::CanEdit,
            (Field::Role, true) => Field::Brief,
            (Field::Brief | Field::CanEdit, false) | (Field::Brief, true) => Field::Role,
        };
    }

    /// Keeps the caret in view while writing at the end of long instructions.
    fn follow_caret(&self) {
        if self.field == Field::Brief && self.brief.cursor() == self.brief.text().len() {
            self.brief_scroll.scroll_to_bottom();
        }
    }
}

impl RoomiaApp {
    /// The guest row control: the role name over "Instructions", opening the editor.
    pub(super) fn setup_instructions_button(
        &self,
        room: &Path,
        slot: &str,
        guest: &Guest,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let seat = guest.seat;
        let room_open = room.to_owned();
        let slot_open = slot.to_owned();
        div()
            .id(SharedString::from(format!(
                "planning-setup-instructions-{seat}-{}",
                room.display()
            )))
            .max_w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(4.0))
            .px(px(9.0))
            .py(px(3.0))
            .rounded(px(6.5))
            .map(|el| pressable(el, theme, 6.5))
            .tooltip(wrapped_tip(
                format!("{} · {}", words::instructions(), guest.role).into(),
                theme.clone(),
                self.fonts.ui.clone(),
                s.chair_tooltip_width,
            ))
            .child(
                div()
                    .max_w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(15.0))
                    .font_weight(FontWeight(550.0))
                    .text_color(hsla(c.ink))
                    .child(guest.role.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(13.0))
                    .text_color(hsla(c.highlight))
                    .child(words::instructions())
                    .child(glyph(Glyph::Right, 13.0, c.highlight)),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                let Some(draft) = this
                    .meetings
                    .tab_mut(&room_open)
                    .and_then(|tab| tab.draft_mut(&slot_open))
                else {
                    return;
                };
                if !draft.open_instructions(seat) {
                    return;
                }
                let Some(guest) = draft.guest(seat).cloned() else {
                    return;
                };
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                let ui = this.meetings.ensure_setup_ui(&room_open, cx);
                ui.open_menu = None;
                ui.topic_focused = false;
                ui.reload_edit_room();
                ui.instructions = Some(InstructionsEditor::new(&slot_open, &guest, focus));
                cx.notify();
            }))
    }

    /// The dialog over the setup page, when a guest of this slot has it open.
    pub(super) fn setup_instructions_dialog(
        &self,
        room: &Path,
        slot: &str,
        draft: &SetupDraft,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let editor = self.meetings.setup_ui(room)?.instructions.as_ref()?;
        if editor.slot != slot || draft.editing_instructions != Some(editor.seat) {
            return None;
        }
        let guest = draft.guest(editor.seat)?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;

        let room_close = room.to_owned();
        let close = div()
            .id("planning-instructions-close")
            .flex_none()
            .size(px(s.button + s.small))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme.radii.button))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .child(icon(Icon::Close, s.icon_small, c.muted))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.close_instructions(&room_close, false, cx);
            }));
        let title = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(words::title(&guest.runs_on.account));
        let header = modal_title(theme, title)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .child(close);

        let role_box = input_box(
            theme,
            "planning-instructions-role",
            &editor.role,
            editor.field == Field::Role,
        )
        .h(px(s.button + s.small + s.tiny))
        .items_center()
        .overflow_hidden()
        .whitespace_nowrap()
        .on_mouse_down(MouseButton::Left, self.pick_field(room, Field::Role, cx));
        let brief_box = input_box(
            theme,
            "planning-instructions-brief",
            &editor.brief,
            editor.field == Field::Brief,
        )
        .flex_col()
        .py(px(s.small))
        .min_h(px(BRIEF_MIN_HEIGHT))
        .max_h(px(BRIEF_MAX_HEIGHT))
        .overflow_y_scroll()
        .track_scroll(&editor.brief_scroll)
        .on_mouse_down(MouseButton::Left, self.pick_field(room, Field::Brief, cx));

        // While it cannot work the box is empty and dead, with the reason beside it. The saved
        // choice stays in the editor, for when editing becomes possible again.
        let blocked = self.setup_edit_block(room, guest);
        let open = blocked.is_none();
        let room_switch = room.to_owned();
        let can_edit_row = div()
            .id("planning-instructions-can-edit")
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .when(open, |el| {
                el.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(editor) = this.instructions_editor(&room_switch) {
                            editor.can_edit = !editor.can_edit;
                            editor.field = Field::CanEdit;
                            cx.notify();
                        }
                    }))
            })
            .child(
                check_box(
                    theme,
                    open && editor.can_edit,
                    open && editor.field == Field::CanEdit,
                )
                .when(!open, |el| el.opacity(0.5)),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(hsla(if open { c.text } else { c.faint }))
                    .child(words::can_edit()),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(blocked.unwrap_or_else(|| words::read_only_hint().to_owned())),
            );

        let room_save = room.to_owned();
        let buttons = modal_buttons(theme).child(
            button(theme, "planning-instructions-save", words::save(), true).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.close_instructions(&room_save, true, cx);
                },
            )),
        );

        let room_key = room.to_owned();
        let focus_click = editor.focus.clone();
        let card = modal_card(theme, DIALOG_WIDTH)
            .max_w_full()
            .max_h_full()
            .id("planning-instructions")
            .overflow_y_scroll()
            .track_focus(&editor.focus)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                focus_click.focus(window, cx);
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                this.instructions_key(&room_key, event, cx);
            }))
            .child(header)
            .child(labelled(theme, words::role_name(), role_box))
            .child(labelled(theme, words::brief_label(), brief_box))
            .child(can_edit_row)
            .child(buttons);

        Some(
            modal_backdrop(theme, "planning-instructions-backdrop")
                .occlude()
                .p(px(s.pad))
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .child(card)
                .into_any_element(),
        )
    }

    fn pick_field(
        &self,
        room: &Path,
        field: Field,
        cx: &mut Context<Self>,
    ) -> impl Fn(&gpui::MouseDownEvent, &mut gpui::Window, &mut gpui::App) + 'static {
        let room = room.to_owned();
        cx.listener(move |this, _, _, cx| {
            if let Some(editor) = this.instructions_editor(&room) {
                editor.field = field;
                cx.notify();
            }
        })
    }

    /// Whether the guest of the open dialog may be given the edit permission now.
    fn instructions_switch_open(&self, room: &Path) -> bool {
        let Some(editor) = self
            .meetings
            .setup_ui(room)
            .and_then(|ui| ui.instructions.as_ref())
        else {
            return false;
        };
        self.meetings
            .tab(room)
            .and_then(|tab| tab.draft(&editor.slot))
            .and_then(|draft| draft.guest(editor.seat))
            .is_some_and(|guest| self.setup_edit_block(room, guest).is_none())
    }

    fn instructions_editor(&mut self, room: &Path) -> Option<&mut InstructionsEditor> {
        self.meetings.setup_ui_mut(room)?.instructions.as_mut()
    }

    /// Closes the dialog, first writing it to the draft when `save` is set. A blank role name
    /// keeps the previous one.
    fn close_instructions(&mut self, room: &Path, save: bool, cx: &mut Context<Self>) {
        let Some(ui) = self.meetings.setup_ui_mut(room) else {
            return;
        };
        let Some(editor) = ui.instructions.take() else {
            return;
        };
        if save {
            self.meetings.dismiss_start_error(room);
        }
        if let Some(draft) = self
            .meetings
            .tab_mut(room)
            .and_then(|tab| tab.draft_mut(&editor.slot))
        {
            if save && let Some(guest) = draft.guest(editor.seat) {
                let role = match editor.role.text().trim() {
                    "" => guest.role.clone(),
                    typed => typed.to_owned(),
                };
                draft.set_guest_instructions(
                    editor.seat,
                    role,
                    editor.brief.text().trim(),
                    editor.can_edit,
                );
            }
            draft.close_instructions();
        }
        cx.notify();
    }

    /// Escape cancels, Ctrl+Enter saves, Tab moves between the controls.
    fn instructions_key(&mut self, room: &Path, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let mods = KeyModifiers {
            shift: stroke.modifiers.shift,
            control: stroke.modifiers.control,
            alt: stroke.modifiers.alt,
            platform: stroke.modifiers.platform,
        };
        let key = stroke.key.as_str();
        if key == "escape" {
            cx.stop_propagation();
            self.close_instructions(room, false, cx);
            return;
        }
        if key == "enter" && mods.primary() {
            cx.stop_propagation();
            self.close_instructions(room, true, cx);
            return;
        }
        let switch_open = self.instructions_switch_open(room);
        let Some(editor) = self.instructions_editor(room) else {
            return;
        };
        match key {
            "tab" => editor.next_field(mods.shift, switch_open),
            // `ComposerState` sends on Enter, so it never sees the key here.
            "enter" => match editor.field {
                Field::Role => editor.field = Field::Brief,
                Field::Brief => {
                    editor.brief.insert_newline();
                }
                Field::CanEdit => editor.can_edit ^= switch_open,
            },
            "space" if editor.field == Field::CanEdit => editor.can_edit ^= switch_open,
            _ => {
                let action = editor
                    .text_field()
                    .map_or(ComposerAction::Ignored, |text| text.handle_key(key, mods));
                match action {
                    ComposerAction::Changed => {}
                    ComposerAction::Copy(text) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    ComposerAction::Cut(text) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    ComposerAction::PasteRequested => {
                        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                            editor.insert(&text);
                        }
                    }
                    ComposerAction::Ignored | ComposerAction::Send(_) => {
                        // Other shortcuts pass through to the app.
                        let Some(typed) = line_input::typed(
                            stroke.key_char.as_deref(),
                            mods.control,
                            mods.platform,
                        ) else {
                            return;
                        };
                        editor.insert(typed);
                    }
                }
            }
        }
        if let Some(editor) = self.instructions_editor(room) {
            editor.follow_caret();
        }
        cx.stop_propagation();
        cx.notify();
    }
}

fn labelled(theme: &Theme, label: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(theme.sizes.tiny))
        .child(label)
        .child(control)
}

fn check_box(theme: &Theme, checked: bool, focused: bool) -> Div {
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
        .bg(hsla(if checked { c.accent_2 } else { c.raised }))
        .text_size(px(s.text_small))
        .text_color(hsla(c.text))
        .when(focused, |el| el.shadow(vec![focus_ring(theme)]))
        .when(checked, |el| el.child("✓"))
}

/// A text box showing the selection and, when focused, the caret.
fn input_box(
    theme: &Theme,
    id: &'static str,
    text: &ComposerState,
    focused: bool,
) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    let mut shown = text.text().to_owned();
    let mut selection = text.selected_range();
    if focused {
        const CARET: &str = "▏";
        let cursor = text.cursor();
        shown.insert_str(cursor, CARET);
        // The selection keeps covering the same characters around the inserted caret.
        if cursor <= selection.start {
            selection = selection.start + CARET.len()..selection.end + CARET.len();
        }
    }
    let highlights = (focused && !selection.is_empty()).then(|| {
        let style = HighlightStyle {
            background_color: Some(hsla(c.accent.alpha(SELECTION_ALPHA))),
            ..HighlightStyle::default()
        };
        (selection, style)
    });
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_none()
        .px(px(s.pad_small))
        .rounded(px(theme.radii.button))
        .border(px(if focused { 2.0 } else { 1.0 }))
        .border_color(hsla(if focused { c.accent_2 } else { c.line }))
        .bg(hsla(c.raised))
        .cursor_text()
        .text_size(px(s.text))
        .text_color(hsla(c.text))
        .child(
            div()
                .w_full()
                .child(StyledText::new(shown).with_highlights(highlights)),
        )
}

mod words {
    use roomia_i18n::t;

    pub fn brief_label() -> &'static str {
        t(
            "meeting.instructions_brief_label",
            "Instructions for this role",
        )
    }
    pub fn can_edit() -> &'static str {
        t("meeting.instructions_can_edit", "Can edit files")
    }
    pub fn instructions() -> &'static str {
        t("meeting.instructions_open", "Instructions")
    }
    pub fn read_only_hint() -> &'static str {
        t("meeting.instructions_read_only_hint", "off: read only")
    }
    pub fn role_name() -> &'static str {
        t("meeting.instructions_role_name", "Role name")
    }
    pub fn save() -> &'static str {
        t("meeting.instructions_save", "Save")
    }
    pub fn title(name: &str) -> String {
        t("meeting.instructions_title", "{name} · Instructions").replace("{name}", name)
    }
}
