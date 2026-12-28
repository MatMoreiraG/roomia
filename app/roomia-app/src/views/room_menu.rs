//! The room menu: a right click on a room in the sidebar opens Rename, Hide and Delete at the
//! pointer. Rename and Delete open a dialog; Hide saves `sidebar.hidden_rooms` at once. What each
//! does on disk is in `state::room_actions`, run on background threads.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use gpui::{
    AnyElement, Bounds, BoxShadow, Context, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    ParentElement, Pixels, Point, Render, SharedString, Styled, TitlebarOptions, WeakEntity,
    Window, WindowBounds, WindowKind, WindowOptions, div, point, prelude::*, px, size,
};

use super::{
    RoomiaApp,
    widgets::{Fonts, button, hsla},
};
use crate::{
    state::{
        line_input::{self, LineInput, Outcome},
        read,
        room_actions::{self, Choice, Group, Item, Preset, Step},
        settings as app_settings,
    },
    theme::Theme,
};

mod words {
    use roomia_i18n::t;

    pub fn menu_rename() -> &'static str {
        t("room_menu.menu_rename", "Rename")
    }
    pub fn menu_hide() -> &'static str {
        t("room_menu.menu_hide", "Hide")
    }
    pub fn menu_delete() -> &'static str {
        t("room_menu.menu_delete", "Delete")
    }
    pub fn rename_title() -> &'static str {
        t("room_menu.rename_title", "Rename room")
    }
    pub fn rename_hint() -> &'static str {
        t("room_menu.rename_hint", "New name for the project folder")
    }
    pub fn rename_button() -> &'static str {
        t("room_menu.rename_button", "Rename")
    }
    pub fn renaming() -> &'static str {
        t("room_menu.renaming", "Renaming...")
    }
    pub fn delete_title() -> &'static str {
        t("room_menu.delete_title", "Delete room")
    }
    pub fn delete_title_named(name: &str) -> String {
        t("room_menu.delete_title_named", "Delete room {name}").replace("{name}", name)
    }
    pub fn delete_name_hint() -> &'static str {
        t(
            "room_menu.delete_name_hint",
            "Type the room name to confirm",
        )
    }
    pub fn delete_running() -> &'static str {
        t("room_menu.delete_running", "Deleting...")
    }
    pub fn delete_done() -> &'static str {
        t("room_menu.delete_done", "Done.")
    }
    pub fn select_all() -> &'static str {
        t("room_menu.select_all", "Select all")
    }
    pub fn active_leader() -> &'static str {
        t(
            "room_menu.active_leader",
            "A leader is running in this room. End it first.",
        )
    }
    pub fn cancel() -> &'static str {
        t("room_menu.cancel", "Cancel")
    }
    pub fn close() -> &'static str {
        t("room_menu.close", "Close")
    }
    pub fn step_failed(item: &str, error: &str) -> String {
        t("room_menu.step_failed", "{item} failed. {error}")
            .replace("{item}", item)
            .replace("{error}", error)
    }
    pub fn could_not_open_delete(error: &str) -> String {
        t(
            "room_menu.could_not_open_delete",
            "Could not open the Delete dialog: {error}",
        )
        .replace("{error}", error)
    }
    pub fn no_config_folder() -> &'static str {
        t(
            "room_menu.no_config_folder",
            "No config folder to save settings in.",
        )
    }
    pub fn could_not_hide(error: &str) -> String {
        t(
            "room_menu.could_not_hide",
            "Could not hide the room: {error}",
        )
        .replace("{error}", error)
    }
    pub fn could_not_show(error: &str) -> String {
        t(
            "room_menu.could_not_show",
            "Could not show the room: {error}",
        )
        .replace("{error}", error)
    }
    pub fn room_and_folder(name: &str, path: &str) -> String {
        t("room_menu.room_and_folder", "{name}  {path}")
            .replace("{name}", name)
            .replace("{path}", path)
    }
}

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
    renamed: bool,
}

/// The Delete dialog.
pub(super) struct DeleteDialog {
    main: WeakEntity<RoomiaApp>,
    theme: Arc<Theme>,
    fonts: Fonts,
    focus: FocusHandle,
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
pub(super) fn check_box(theme: &Theme, state: Option<bool>) -> gpui::Div {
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
        .max_w_full()
        .p(px(s.pad + s.small))
        .flex()
        .flex_col()
        .gap(px(s.pad_small))
        .rounded(px(theme.radii.card))
        .border(px(s.card_border_width))
        .border_color(hsla(c.line))
        .bg(hsla(c.card_base))
        .when(super::motion::shadow(), |el| {
            el.shadow(vec![
                BoxShadow::new(Pixels::ZERO, px(theme.card.shadow_offset), hsla(c.shadow))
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
        if self.sidebar_state.rename_dialog.is_some() {
            return;
        }
        self.dropdown.close();
        let sizes = &self.theme.sizes;
        let viewport = window.viewport_size();
        let height = sizes.row_height * 3.0 + 2.0 * (sizes.tiny + sizes.card_border_width);
        let last_x = (f32::from(viewport.width) - sizes.room_menu_width).max(0.0);
        let last_y = (f32::from(viewport.height) - height).max(0.0);
        let at = point(
            px(f32::from(at.x).clamp(0.0, last_x)),
            px(f32::from(at.y).clamp(0.0, last_y)),
        );
        self.sidebar_state.room_menu = Some(RoomMenu { room, at });
        self.room_menu_focus.focus(window, cx);
        cx.notify();
    }

    fn close_room_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_state.room_menu.take().is_some() {
            if self.sidebar_state.rename_dialog.is_none() {
                self.focus_pending = true;
            }
            cx.notify();
        }
    }

    fn close_room_dialog(&mut self, cx: &mut Context<Self>) {
        if self
            .sidebar_state
            .rename_dialog
            .as_ref()
            .is_some_and(|dialog| !dialog.busy)
        {
            self.sidebar_state.rename_dialog = None;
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
        let name = self
            .shell
            .entries()
            .iter()
            .find(|entry| entry.room == menu.room)
            .and_then(|entry| entry.project.clone())
            .unwrap_or_else(|| self.room_name(&menu.room));
        self.sidebar_state.rename_dialog = Some(RenameDialog {
            room: menu.room,
            input: LineInput::new(&name),
            error: None,
            busy: false,
            renamed: false,
        });
        self.room_menu_focus.focus(window, cx);
        cx.notify();
    }

    fn start_delete(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.sidebar_state.room_menu.take() else {
            return;
        };
        self.focus_pending = true;
        cx.notify();
        if let Some(handle) = self.delete_window
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }
        let name = self.room_name(&menu.room);
        let live = self.registry_live_jobs(&menu.room);
        let theme = self.theme.clone();
        let fonts = self.fonts.clone();
        let main = cx.entity().downgrade();
        let bounds = Bounds::centered(
            None,
            size(
                px(theme.sizes.dialog_width + theme.sizes.pad * 2.0),
                px(theme.sizes.dialog_height),
            ),
            cx,
        );
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(words::delete_title().into()),
                    ..Default::default()
                }),
                kind: WindowKind::Floating,
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| {
                    let focus = cx.focus_handle();
                    focus.focus(window, cx);
                    let dialog = DeleteDialog {
                        main,
                        theme,
                        fonts,
                        focus,
                        room: menu.room,
                        name,
                        choice: Choice::default(),
                        typed: LineInput::default(),
                        error: None,
                        busy: false,
                        steps: None,
                    };
                    dialog.read_busy(live, cx);
                    dialog
                });
                let weak = view.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    weak.read_with(cx, |dialog, _| !dialog.busy).unwrap_or(true)
                });
                view
            },
        );
        match opened {
            Ok(window) => self.delete_window = Some(window),
            Err(error) => {
                self.sidebar_state.creation_error =
                    Some(words::could_not_open_delete(&format!("{error:#}")).into());
            }
        }
    }

    /// Hide: the room leaves the list now; Settings > Rooms shows it again.
    fn hide_room(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.sidebar_state.room_menu.take() else {
            return;
        };
        self.focus_pending = true;
        cx.notify();
        let Some(path) = self.settings_path.clone() else {
            self.sidebar_state.creation_error = Some(words::no_config_folder().into());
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
                            Some(words::could_not_hide(&error.to_string()).into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The hidden rooms for Settings > Rooms: each key with the room's name and folder when the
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
                    .find(|entry| {
                        self.shell.hide_key(&entry.room) == *key
                            || entry.room == std::path::Path::new(key)
                    })
                    .map(|entry| match &entry.project {
                        Some(name) => {
                            words::room_and_folder(name, &entry.room.display().to_string())
                        }
                        None => entry.room.display().to_string(),
                    })
                    .unwrap_or_else(|| key.clone());
                (key.clone(), label)
            })
            .collect()
    }

    /// `(folder, name)` of every room in the list, for Settings' "Room at start" chooser.
    pub(super) fn known_room_folders(&self) -> Vec<(String, String)> {
        self.shell
            .entries()
            .iter()
            .map(|entry| {
                let folder = entry.room.display().to_string();
                let name = match &entry.project {
                    Some(name) => words::room_and_folder(name, &folder),
                    None => folder.clone(),
                };
                (folder, name)
            })
            .collect()
    }

    /// Show a hidden room again after saving the change to settings.json.
    pub(super) fn show_hidden_room(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(path) = self.settings_path.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move { app_settings::set_room_hidden(&path, &key, false) })
                .await;
            let _ = this.update(cx, |app, cx| {
                match saved {
                    Ok(list) => app.shell.set_hidden(list),
                    Err(error) => {
                        app.sidebar_state.creation_error =
                            Some(words::could_not_show(&error.to_string()).into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_rename(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.sidebar_state.rename_dialog else {
            return;
        };
        if dialog.busy || dialog.renamed {
            return;
        }
        // On Windows `rename` refuses anyway, so never ask to end a leader for it.
        if !cfg!(windows)
            && self
                .leaders
                .get(&dialog.room)
                .is_some_and(|leader| leader.live())
        {
            dialog.error = Some(words::active_leader().into());
            cx.notify();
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
                let Some(dialog) = &mut app.sidebar_state.rename_dialog else {
                    return;
                };
                dialog.busy = false;
                match renamed {
                    Ok(renamed) => {
                        if let Some(warning) = renamed.warning {
                            dialog.room = renamed.room.clone();
                            dialog.renamed = true;
                            dialog.error = Some(warning.into());
                        } else {
                            app.sidebar_state.rename_dialog = None;
                            app.focus_pending = true;
                        }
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

    fn room_menu_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let key = &event.keystroke.key;
        if self.sidebar_state.room_menu.is_some() {
            if key == "escape" {
                self.close_room_menu(cx);
            }
            return;
        }
        if let Some(dialog) = &mut self.sidebar_state.rename_dialog
            && !dialog.busy
        {
            if dialog.renamed {
                if key == "escape" || key == "enter" {
                    self.close_room_dialog(cx);
                }
                return;
            }
            match dialog.input.key(key, typed(event)) {
                Outcome::Edited => dialog.error = None,
                Outcome::Submit => self.run_rename(cx),
                Outcome::Cancel => self.close_room_dialog(cx),
            }
            cx.notify();
        }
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
            .w(px(s.room_menu_width))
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
                    BoxShadow::new(Pixels::ZERO, px(theme.card.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(theme.card.shadow_blur)),
                ])
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(
                row("room-menu-rename", words::menu_rename())
                    .on_click(cx.listener(|this, _, window, cx| this.start_rename(window, cx))),
            )
            .child(
                row("room-menu-hide", words::menu_hide())
                    .on_click(cx.listener(|this, _, _, cx| this.hide_room(cx))),
            )
            .child(
                row("room-menu-delete", words::menu_delete())
                    .text_color(hsla(c.bad))
                    .on_click(cx.listener(|this, _, _, cx| this.start_delete(cx))),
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
                    .child(words::rename_title()),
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
            .when(!dialog.renamed, |el| {
                el.child(words::rename_hint())
                    .child(room_input(theme, &self.fonts, &dialog.input))
            })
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
                        button(
                            theme,
                            "room-rename-cancel",
                            if dialog.renamed {
                                words::close()
                            } else {
                                words::cancel()
                            },
                            dialog.renamed,
                        )
                        .when(dialog.busy, |el| el.cursor_default())
                        .on_click(cx.listener(|this, _, _, cx| this.close_room_dialog(cx))),
                    )
                    .when(!dialog.renamed, |el| {
                        el.child(
                            button(
                                theme,
                                "room-rename-run",
                                if dialog.busy {
                                    words::renaming()
                                } else {
                                    words::rename_button()
                                },
                                true,
                            )
                            .when(dialog.busy, |el| el.cursor_default())
                            .on_click(cx.listener(|this, _, _, cx| this.run_rename(cx))),
                        )
                    }),
            )
    }

    /// The Rename dialog, drawn over the window.
    pub(super) fn room_dialog_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.sidebar_state.rename_dialog.as_ref()?;
        let theme = &self.theme;
        let card = self.rename_card(dialog, cx);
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
                .child(
                    div()
                        .id("room-dialog-scroll")
                        .max_h_full()
                        .overflow_y_scroll()
                        .child(card),
                )
                .into_any_element(),
        )
    }
}

/// A one-line text field, the caret where the cursor is.
fn room_input(theme: &Theme, fonts: &Fonts, input: &LineInput) -> gpui::Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let (before, after) = input.split();
    div()
        .h(px(s.button + s.small))
        .px(px(s.pad_small))
        .flex()
        .items_center()
        .rounded(px(theme.radii.button))
        .border(px(s.card_border_width))
        .border_color(hsla(c.accent))
        .overflow_hidden()
        .whitespace_nowrap()
        .font(fonts.mono.clone())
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
}

impl DeleteDialog {
    fn read_busy(&self, live: usize, cx: &mut Context<Self>) {
        let room = self.room.clone();
        cx.spawn(async move |this, cx| {
            let error = cx
                .background_executor()
                .spawn(async move {
                    match roomia_core::room::Room::open(&room) {
                        Ok(room) => room_actions::busy(&room, live),
                        Err(error) => Some(format!("{error:#}")),
                    }
                })
                .await;
            let _ = this.update(cx, |dialog, cx| {
                if !dialog.busy && dialog.steps.is_none() && dialog.error.is_none() {
                    dialog.error = error.map(Into::into);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy {
            window.remove_window();
            cx.stop_propagation();
        }
    }

    fn can_run(&self) -> bool {
        !self.busy && self.steps.is_none() && self.choice.can_run(&self.typed.text(), &self.name)
    }

    fn run_delete(&mut self, cx: &mut Context<Self>) {
        if !self.can_run() {
            return;
        }
        let Ok((leader, live)) = self.main.read_with(cx, |app, _| {
            (
                app.leader_state(&self.room),
                app.registry_live_jobs(&self.room),
            )
        }) else {
            return;
        };
        if leader == Some(true) {
            self.error = Some(words::active_leader().into());
            cx.notify();
            return;
        }
        let room = self.room.clone();
        let choice = self.choice.clone();
        self.busy = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ran = cx
                .background_executor()
                .spawn(async move { room_actions::delete(&room, &choice, live) })
                .await;
            let _ = this.update(cx, |dialog, cx| {
                dialog.busy = false;
                match ran {
                    Ok(steps) => dialog.steps = Some(steps),
                    Err(error) => dialog.error = Some(error.into()),
                }
                let _ = dialog.main.update(cx, |app, cx| app.reread_rooms(cx));
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_preset(&mut self, preset: Preset, cx: &mut Context<Self>) {
        self.choice = Choice::preset(preset);
        cx.notify();
    }

    fn toggle_item(&mut self, item: Item, cx: &mut Context<Self>) {
        self.choice.toggle(item);
        cx.notify();
    }

    fn toggle_group(&mut self, group: Group, cx: &mut Context<Self>) {
        self.choice.toggle_group(group);
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.busy {
            return;
        }
        let key = &event.keystroke.key;
        match key.as_str() {
            "escape" => self.close(window, cx),
            "enter" if self.steps.is_some() => self.close(window, cx),
            "enter" => self.run_delete(cx),
            _ if self.steps.is_none() && self.choice.needs_name() => {
                self.typed.key(key, typed(event));
                cx.notify();
            }
            _ => {}
        }
    }

    fn card(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let locked = self.busy || self.steps.is_some();
        let presets = div()
            .flex()
            .flex_wrap()
            .gap(px(s.pad_small))
            .children(Preset::ALL.map(|preset| {
                let picked = self.choice == Choice::preset(preset);
                div()
                    .id(preset.id())
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .rounded(px(theme.radii.button))
                    .border(px(s.card_border_width))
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
                .child(check_box(theme, self.choice.group_state(group)))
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
                        .child(words::select_all()),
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
                    .child(check_box(theme, Some(self.choice.ticked(item))))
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
        let steps = self.steps.as_ref().map(|steps| {
            div()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .text_size(px(s.text_small))
                .children(steps.iter().map(|step| {
                    let (line, color) = match &step.outcome {
                        Ok(done) => (done.clone(), c.text),
                        Err(error) => (words::step_failed(step.item.label(), error), c.bad),
                    };
                    div().text_color(hsla(color)).child(line)
                }))
                .when(steps.iter().all(|step| step.outcome.is_ok()), |el| {
                    el.child(div().text_color(hsla(c.good)).child(words::delete_done()))
                })
        });
        let needs_name = self.choice.needs_name() && self.steps.is_none();
        let can_run = self.can_run();
        let run_label: SharedString = if self.busy {
            words::delete_running().into()
        } else {
            self.choice.button().into()
        };
        dialog_card(theme)
            .child(
                div()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.text))
                    .child(words::delete_title_named(&self.name)),
            )
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(self.room.display().to_string()),
            )
            .child(presets)
            .children(groups)
            .when(needs_name, |el| {
                el.child(words::delete_name_hint()).child(room_input(
                    theme,
                    &self.fonts,
                    &self.typed,
                ))
            })
            .children(steps)
            .when_some(self.error.clone(), |el, error| {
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
                    .when(self.steps.is_some(), |el| {
                        el.child(
                            button(theme, "room-delete-close", words::close(), true).on_click(
                                cx.listener(|this, _, window, cx| this.close(window, cx)),
                            ),
                        )
                    })
                    .when(self.steps.is_none(), |el| {
                        el.child(
                            button(theme, "room-delete-cancel", words::cancel(), false)
                                .when(self.busy, |el| el.cursor_default())
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.close(window, cx)),
                                ),
                        )
                        .child(
                            button(theme, "room-delete-run", run_label, can_run)
                                .when(!can_run, |el| {
                                    el.cursor_default().opacity(theme.opacity.stopped)
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.run_delete(cx))),
                        )
                    }),
            )
    }
}

impl Render for DeleteDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("delete-room-window")
            .size_full()
            .overflow_y_scroll()
            .p(px(self.theme.sizes.pad))
            .bg(hsla(self.theme.colors.base))
            .font(self.fonts.ui.clone())
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .child(self.card(cx))
    }
}
