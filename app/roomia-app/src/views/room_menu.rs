//! The room menu: a right click on a room in the sidebar opens Rename, Hide and Delete at the
//! pointer. Rename and Delete open a dialog; Hide saves `sidebar.hidden_rooms` at once. What each
//! does on disk is in `state::room_actions`, run on background threads.

use std::{collections::HashMap, path::PathBuf};

use gpui::{
    AnyElement, BoxShadow, Context, FontWeight, KeyDownEvent, MouseButton, ParentElement, Pixels,
    Point, SharedString, Styled, Window, div, prelude::*, px,
};

use super::{
    RoomiaApp,
    widgets::{button, hsla},
};
use crate::{
    state::{
        line_input::{self, LineInput, Outcome},
        read,
        room_actions::{self, Choice, Group, Item, Preset, Step, text},
        settings as app_settings,
    },
    theme::Theme,
};

/// The open flyout: which room, and where the pointer was.
pub(super) struct RoomMenu {
    room: PathBuf,
    at: Point<Pixels>,
}

/// The Rename dialog.
pub(super) struct RenameDialog {
    room: PathBuf,
    input: LineInput,
    error: Option<SharedString>,
    busy: bool,
}

/// The Delete dialog.
pub(super) struct DeleteDialog {
    room: PathBuf,
    /// The name to type to confirm.
    name: String,
    choice: Choice,
    typed: LineInput,
    /// Why nothing can be deleted now (a leader or job of the room runs), or the refusal.
    error: Option<SharedString>,
    busy: bool,
    /// The steps' results once Delete ran.
    steps: Option<Vec<Step>>,
}

pub(super) enum RoomDialog {
    Rename(RenameDialog),
    Delete(DeleteDialog),
}

impl RoomDialog {
    fn busy(&self) -> bool {
        match self {
            RoomDialog::Rename(dialog) => dialog.busy,
            RoomDialog::Delete(dialog) => dialog.busy,
        }
    }
}

/// A key's typed text, as the other line inputs read it.
fn typed(event: &KeyDownEvent) -> Option<&str> {
    let keystroke = &event.keystroke;
    line_input::typed(
        keystroke.key_char.as_deref(),
        keystroke.modifiers.control,
        keystroke.modifiers.platform,
    )
}

/// A checkbox: ticked, clear, or (`None`) partly ticked for a group's select-all box.
fn check_box(theme: &Theme, state: Option<bool>) -> gpui::Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .size(px(s.icon))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(theme.radii.row))
        .border(px(s.card_border_width))
        .border_color(hsla(if state == Some(false) {
            c.line
        } else {
            c.accent
        }))
        .when(state == Some(true), |el| el.bg(hsla(c.accent)))
        .when(state.is_none(), |el| {
            el.child(div().size(px(s.tint_dot)).bg(hsla(c.accent)))
        })
}

/// The dialog card shared by Rename and Delete.
fn dialog_card(theme: &Theme) -> gpui::Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    div()
        .w(px(s.dialog_width))
        .max_h_full()
        .p(px(s.pad + s.small))
        .flex()
        .flex_col()
        .gap(px(s.pad_small))
        .rounded(px(theme.radii.card))
        .border_1()
        .border_color(hsla(c.line))
        .bg(hsla(c.card_base))
        .when(super::motion::shadow(), |el| {
            el.shadow(vec![
                BoxShadow::new(px(0.), px(theme.card.shadow_offset), hsla(c.shadow))
                    .blur_radius(px(theme.card.shadow_blur)),
            ])
        })
        .text_size(px(s.text_label))
        .text_color(hsla(c.muted))
        // A click on the card is not a click outside it.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

impl RoomiaApp {
    /// A right click on a room row: the flyout at the pointer. The room is not selected.
    pub(super) fn open_room_menu(
        &mut self,
        room: PathBuf,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sidebar_state.room_dialog.is_some() {
            return;
        }
        self.dropdown.close();
        self.sidebar_state.room_menu = Some(RoomMenu { room, at });
        self.room_menu_focus.focus(window, cx);
        cx.notify();
    }

    fn close_room_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_state.room_menu.take().is_some() {
            if self.sidebar_state.room_dialog.is_none() {
                self.focus_pending = true;
            }
            cx.notify();
        }
    }

    fn close_room_dialog(&mut self, cx: &mut Context<Self>) {
        if self
            .sidebar_state
            .room_dialog
            .as_ref()
            .is_some_and(|dialog| !dialog.busy())
        {
            self.sidebar_state.room_dialog = None;
            self.focus_pending = true;
            cx.notify();
        }
    }

    /// The live job count the last registry read has for `room`.
    fn registry_live_jobs(&self, room: &std::path::Path) -> usize {
        self.shell
            .entries()
            .iter()
            .find(|entry| entry.room == room)
            .map_or(0, |entry| entry.live_jobs)
    }

    /// Reads the registry now, so the list shows a rename or a removal without waiting for the
    /// next poll.
    fn reread_rooms(&self, cx: &mut Context<Self>) {
        let show_temporary = self.settings.sidebar.show_temporary;
        cx.spawn(async move |this, cx| {
            let (entries, took) = cx
                .background_executor()
                .spawn(async move { read::rooms(show_temporary) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.index_took = Some(took);
                if app.shell.set_entries(entries) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.sidebar_state.room_menu.take() else {
            return;
        };
        let name = self.room_name(&menu.room);
        self.sidebar_state.room_dialog = Some(RoomDialog::Rename(RenameDialog {
            room: menu.room,
            input: LineInput::new(&name),
            error: None,
            busy: false,
        }));
        self.room_menu_focus.focus(window, cx);
        cx.notify();
    }

    fn start_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.sidebar_state.room_menu.take() else {
            return;
        };
        let name = self.room_name(&menu.room);
        let room = menu.room.clone();
        self.sidebar_state.room_dialog = Some(RoomDialog::Delete(DeleteDialog {
            room: menu.room,
            name,
            choice: Choice::default(),
            typed: LineInput::default(),
            error: None,
            busy: false,
            steps: None,
        }));
        self.room_menu_focus.focus(window, cx);
        cx.notify();
        // Say at once when a leader or job of the room runs; Delete checks again when it runs.
        let live = self.registry_live_jobs(&room);
        cx.spawn(async move |this, cx| {
            let busy = cx
                .background_executor()
                .spawn({
                    let room = room.clone();
                    async move {
                        roomia_core::room::Room::open(&room)
                            .ok()
                            .and_then(|opened| room_actions::busy(&opened, live))
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if let Some(RoomDialog::Delete(dialog)) = &mut app.sidebar_state.room_dialog
                    && dialog.room == room
                    && !dialog.busy
                {
                    dialog.error = busy.map(Into::into);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Hide: the room leaves the list now; Settings > General shows it again.
    fn hide_room(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.sidebar_state.room_menu.take() else {
            return;
        };
        self.focus_pending = true;
        cx.notify();
        let Some(path) = self.settings_path.clone() else {
            self.sidebar_state.creation_error = Some("No config folder to save settings in.".into());
            return;
        };
        let room = menu.room;
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn({
                    let room = room.clone();
                    async move {
                        let id = roomia_core::registry::RoomPaths::read()
                            .current(&room)
                            .map(|location| location.id.to_string());
                        let key = id
                            .clone()
                            .unwrap_or_else(|| room.to_string_lossy().into_owned());
                        app_settings::set_room_hidden(&path, &key, true).map(|list| (id, list))
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                match saved {
                    Ok((id, list)) => {
                        if let Some(id) = id {
                            app.shell.add_room_id(room, id);
                        }
                        app.shell.set_hidden(list);
                    }
                    Err(error) => {
                        app.sidebar_state.creation_error =
                            Some(format!("Could not hide the room: {error}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The hidden rooms for Settings > General: each key with the room's name and folder when the
    /// registry lists it, else the key itself.
    pub(super) fn hidden_room_labels(&self) -> Vec<(String, String)> {
        self.shell
            .hidden()
            .iter()
            .map(|key| {
                let label = self
                    .shell
                    .entries()
                    .iter()
                    .find(|entry| self.shell.hide_key(&entry.room) == *key)
                    .map(|entry| {
                        format!("{}  {}", self.room_name(&entry.room), entry.room.display())
                    })
                    .unwrap_or_else(|| key.clone());
                (key.clone(), label)
            })
            .collect()
    }

    /// Show a hidden room again (Settings > General). The list shows it at once; a failed save
    /// puts back the list the settings hold.
    pub(super) fn show_hidden_room(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(path) = self.settings_path.clone() else {
            return;
        };
        let mut hidden = self.shell.hidden().to_vec();
        hidden.retain(|item| *item != key);
        self.shell.set_hidden(hidden);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move { app_settings::set_room_hidden(&path, &key, false) })
                .await;
            let _ = this.update(cx, |app, cx| {
                match saved {
                    Ok(list) => app.shell.set_hidden(list),
                    Err(error) => {
                        app.shell
                            .set_hidden(app.settings.sidebar.hidden_rooms.clone());
                        app.sidebar_state.creation_error =
                            Some(format!("Could not show the room: {error}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_rename(&mut self, cx: &mut Context<Self>) {
        let Some(RoomDialog::Rename(dialog)) = &mut self.sidebar_state.room_dialog else {
            return;
        };
        if dialog.busy {
            return;
        }
        // `rename` checks the name against the project folder's own and says what is wrong.
        let name = dialog.input.text();
        dialog.busy = true;
        dialog.error = None;
        let old = dialog.room.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let renamed = cx
                .background_executor()
                .spawn({
                    let old = old.clone();
                    async move { room_actions::rename(&old, &name) }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                let Some(RoomDialog::Rename(dialog)) = &mut app.sidebar_state.room_dialog else {
                    return;
                };
                dialog.busy = false;
                match renamed {
                    Ok(renamed) => {
                        if let Some(warning) = renamed.warning {
                            app.sidebar_state.creation_error = Some(warning.into());
                        }
                        app.sidebar_state.room_dialog = None;
                        app.focus_pending = true;
                        // Panes, the selection and the remembered room follow the room.
                        let moved = HashMap::from([(old, Some(renamed.room))]);
                        app.sync_pane_rooms(&moved, cx);
                        app.reread_rooms(cx);
                    }
                    Err(error) => dialog.error = Some(error.into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_delete(&mut self, cx: &mut Context<Self>) {
        let live = match &self.sidebar_state.room_dialog {
            Some(RoomDialog::Delete(dialog)) => self.registry_live_jobs(&dialog.room),
            _ => return,
        };
        let Some(RoomDialog::Delete(dialog)) = &mut self.sidebar_state.room_dialog else {
            return;
        };
        if dialog.busy
            || dialog.steps.is_some()
            || !dialog.choice.can_run(&dialog.typed.text(), &dialog.name)
        {
            return;
        }
        dialog.busy = true;
        dialog.error = None;
        let room = dialog.room.clone();
        let choice = dialog.choice.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ran = cx
                .background_executor()
                .spawn({
                    let room = room.clone();
                    async move { room_actions::delete(&room, &choice, live) }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                let Some(RoomDialog::Delete(dialog)) = &mut app.sidebar_state.room_dialog else {
                    return;
                };
                dialog.busy = false;
                match ran {
                    Ok(steps) => dialog.steps = Some(steps),
                    Err(error) => dialog.error = Some(error.into()),
                }
                app.reread_rooms(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_preset(&mut self, preset: Preset, cx: &mut Context<Self>) {
        if let Some(RoomDialog::Delete(dialog)) = &mut self.sidebar_state.room_dialog
            && !dialog.busy
            && dialog.steps.is_none()
        {
            dialog.choice = Choice::preset(preset);
            cx.notify();
        }
    }

    fn toggle_item(&mut self, item: Item, cx: &mut Context<Self>) {
        if let Some(RoomDialog::Delete(dialog)) = &mut self.sidebar_state.room_dialog
            && !dialog.busy
            && dialog.steps.is_none()
        {
            dialog.choice.toggle(item);
            cx.notify();
        }
    }

    fn toggle_group(&mut self, group: Group, cx: &mut Context<Self>) {
        if let Some(RoomDialog::Delete(dialog)) = &mut self.sidebar_state.room_dialog
            && !dialog.busy
            && dialog.steps.is_none()
        {
            dialog.choice.toggle_group(group);
            cx.notify();
        }
    }

    fn room_menu_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.sidebar_state.room_menu.is_some() {
            if event.keystroke.key == "escape" {
                self.close_room_menu(cx);
            }
            return;
        }
        let key = event.keystroke.key.clone();
        let typed = typed(event);
        match &mut self.sidebar_state.room_dialog {
            Some(RoomDialog::Rename(dialog)) if !dialog.busy => {
                match dialog.input.key(&key, typed) {
                    Outcome::Edited => dialog.error = None,
                    Outcome::Submit => self.run_rename(cx),
                    Outcome::Cancel => self.close_room_dialog(cx),
                }
            }
            Some(RoomDialog::Delete(dialog)) if !dialog.busy => {
                if dialog.steps.is_some() {
                    if key == "escape" || key == "enter" {
                        self.close_room_dialog(cx);
                    }
                } else if dialog.choice.needs_name() {
                    match dialog.typed.key(&key, typed) {
                        Outcome::Edited => {}
                        Outcome::Submit => self.run_delete(cx),
                        Outcome::Cancel => self.close_room_dialog(cx),
                    }
                } else {
                    match key.as_str() {
                        "escape" => self.close_room_dialog(cx),
                        "enter" => self.run_delete(cx),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        cx.notify();
    }

    /// The flyout, over an invisible layer that closes it on a click outside or Escape.
    pub(super) fn room_menu_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.sidebar_state.room_menu.as_ref()?;
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let row = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .h(px(s.row_height))
                .flex()
                .items_center()
                .px(px(s.pad))
                .whitespace_nowrap()
                .text_size(px(s.text_label))
                .cursor_pointer()
                .hover(|style| style.bg(hsla(c.hover)))
                .child(label)
        };
        let flyout = div()
            .id("room-menu")
            .absolute()
            .left(menu.at.x)
            .top(menu.at.y)
            .flex()
            .flex_col()
            .py(px(s.tiny))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .text_color(hsla(c.text))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(theme.card.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(theme.card.shadow_blur)),
                ])
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                row("room-menu-rename", text::MENU_RENAME).on_click(cx.listener(
                    |this, _, window, cx| this.start_rename(window, cx),
                )),
            )
            .child(
                row("room-menu-hide", text::MENU_HIDE)
                    .on_click(cx.listener(|this, _, _, cx| this.hide_room(cx))),
            )
            .child(
                row("room-menu-delete", text::MENU_DELETE)
                    .text_color(hsla(c.bad))
                    .on_click(cx.listener(|this, _, window, cx| this.start_delete(window, cx))),
            );
        Some(
            div()
                .id("room-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.room_menu_focus)
                .on_key_down(
                    cx.listener(|this, event: &KeyDownEvent, _, cx| this.room_menu_key(event, cx)),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_room_menu(cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| this.close_room_menu(cx)),
                )
                .occlude()
                .child(flyout)
                .into_any_element(),
        )
    }

    /// A one-line text field, the caret where the cursor is.
    fn room_input(&self, input: &LineInput, placeholder: &'static str) -> gpui::Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (before, after) = input.split();
        let empty = before.is_empty() && after.is_empty();
        div()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(c.accent))
            .overflow_hidden()
            .whitespace_nowrap()
            .font(self.fonts.mono.clone())
            .text_size(px(s.text_small))
            .text_color(hsla(c.text))
            .child(before)
            .child(
                div()
                    .w(px(s.card_border_width))
                    .h(px(s.text_small))
                    .bg(hsla(c.accent_2)),
            )
            .child(after)
            .when(empty, |el| {
                el.child(div().text_color(hsla(c.faint)).child(placeholder))
            })
    }

    fn rename_card(&self, dialog: &RenameDialog, cx: &mut Context<Self>) -> gpui::Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        dialog_card(theme)
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(text::RENAME_TITLE),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(dialog.room.display().to_string()),
            )
            .child(text::RENAME_HINT)
            .child(self.room_input(&dialog.input, ""))
            .when_some(dialog.error.clone(), |el, error| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error),
                )
            })
            .child(
                div()
                    .pt(px(s.small))
                    .flex()
                    .justify_end()
                    .gap(px(s.pad_small))
                    .child(
                        button(theme, "room-rename-cancel", text::CANCEL, false)
                            .when(dialog.busy, |el| el.cursor_default())
                            .on_click(cx.listener(|this, _, _, cx| this.close_room_dialog(cx))),
                    )
                    .child(
                        button(
                            theme,
                            "room-rename-run",
                            if dialog.busy {
                                text::RENAMING
                            } else {
                                text::RENAME_BUTTON
                            },
                            true,
                        )
                        .when(dialog.busy, |el| el.cursor_default())
                        .on_click(cx.listener(|this, _, _, cx| this.run_rename(cx))),
                    ),
            )
    }

    fn delete_card(&self, dialog: &DeleteDialog, cx: &mut Context<Self>) -> gpui::Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let locked = dialog.busy || dialog.steps.is_some();
        let presets = div()
            .flex()
            .flex_wrap()
            .gap(px(s.pad_small))
            .children(Preset::ALL.map(|preset| {
                let picked = dialog.choice == Choice::preset(preset);
                div()
                    .id(preset.id())
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .rounded(px(theme.radii.button))
                    .border_1()
                    .border_color(hsla(if picked { c.accent } else { c.line_soft }))
                    .when(picked, |el| el.bg(hsla(c.raised)).text_color(hsla(c.text)))
                    .when(!locked, |el| {
                        el.cursor_pointer()
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.pick_preset(preset, cx)),
                            )
                    })
                    .child(preset.label())
            }));
        let groups = Group::ALL.map(|group| {
            let head = div()
                .id(group.id())
                .flex()
                .items_center()
                .gap(px(s.pad_small))
                .when(!locked, |el| {
                    el.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(group, cx)))
                })
                .child(check_box(theme, dialog.choice.group_state(group)))
                .child(
                    div()
                        .flex_1()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla(c.text))
                        .child(group.title()),
                )
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(text::SELECT_ALL),
                );
            let items = group.items().map(|item| {
                div()
                    .id(item.id())
                    .flex()
                    .items_start()
                    .gap(px(s.pad_small))
                    .pl(px(s.pad))
                    .when(!locked, |el| {
                        el.cursor_pointer()
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_item(item, cx)))
                    })
                    .child(check_box(theme, Some(dialog.choice.ticked(item))))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(s.text_small))
                            .child(item.text()),
                    )
            });
            div()
                .flex()
                .flex_col()
                .gap(px(s.small))
                .child(head)
                .children(items)
        });
        let steps = dialog.steps.as_ref().map(|steps| {
            div()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .text_size(px(s.text_small))
                .children(steps.iter().map(|step| {
                    let (line, color) = match &step.outcome {
                        Ok(done) => (done.clone(), c.text),
                        Err(error) => (error.clone(), c.bad),
                    };
                    div().text_color(hsla(color)).child(line)
                }))
                .when(steps.iter().all(|step| step.outcome.is_ok()), |el| {
                    el.child(div().text_color(hsla(c.good)).child(text::DELETE_DONE))
                })
        });
        let needs_name = dialog.choice.needs_name() && dialog.steps.is_none();
        let can_run = dialog.error.is_none()
            && !locked
            && dialog.choice.can_run(&dialog.typed.text(), &dialog.name);
        let run_label: SharedString = if dialog.busy {
            text::DELETE_RUNNING.into()
        } else {
            dialog.choice.button().into()
        };
        dialog_card(theme)
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(format!("{} {}", text::DELETE_TITLE, dialog.name)),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(dialog.room.display().to_string()),
            )
            .child(div().text_size(px(s.text_small)).child(text::DELETE_SAFE))
            .child(presets)
            .children(groups)
            .when(needs_name, |el| {
                el.child(text::DELETE_NAME_HINT)
                    .child(self.room_input(&dialog.typed, ""))
            })
            .children(steps)
            .when_some(dialog.error.clone(), |el, error| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error),
                )
            })
            .child(
                div()
                    .pt(px(s.small))
                    .flex()
                    .justify_end()
                    .gap(px(s.pad_small))
                    .when(dialog.steps.is_some(), |el| {
                        el.child(
                            button(theme, "room-delete-close", text::CLOSE, true).on_click(
                                cx.listener(|this, _, _, cx| this.close_room_dialog(cx)),
                            ),
                        )
                    })
                    .when(dialog.steps.is_none(), |el| {
                        el.child(
                            button(theme, "room-delete-cancel", text::CANCEL, false)
                                .when(dialog.busy, |el| el.cursor_default())
                                .on_click(cx.listener(|this, _, _, cx| this.close_room_dialog(cx))),
                        )
                        .child(
                            button(theme, "room-delete-run", run_label, can_run)
                                .when(!can_run, |el| el.cursor_default().opacity(theme.opacity.stopped))
                                .on_click(cx.listener(|this, _, _, cx| this.run_delete(cx))),
                        )
                    }),
            )
    }

    /// The Rename or Delete dialog, drawn over the window.
    pub(super) fn room_dialog_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.sidebar_state.room_dialog.as_ref()?;
        let theme = &self.theme;
        let card = match dialog {
            RoomDialog::Rename(dialog) => self.rename_card(dialog, cx),
            RoomDialog::Delete(dialog) => self.delete_card(dialog, cx),
        };
        Some(
            div()
                .id("room-dialog")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p(px(theme.sizes.pad))
                .bg(hsla(theme.colors.shadow))
                .track_focus(&self.room_menu_focus)
                .on_key_down(
                    cx.listener(|this, event: &KeyDownEvent, _, cx| this.room_menu_key(event, cx)),
                )
                // A click outside the card means Cancel.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_room_dialog(cx)),
                )
                .occlude()
                .child(div().id("room-dialog-scroll").max_h_full().overflow_y_scroll().child(card))
                .into_any_element(),
        )
    }
}
