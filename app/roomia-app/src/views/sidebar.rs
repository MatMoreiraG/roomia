//! The retractable sidebar: rooms, account quotas and a shortcut to the vault.

#[path = "logo.rs"]
mod logo;

use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

use super::{
    RoomiaApp,
    center::RoomPaneDrag,
    new_room_dialog::Dialog,
    widgets::{Icon, button, card, card_head, hsla, icon, tip},
};
use crate::{
    state::{
        dropdown::TopCard,
        line_input::{self, LineInput, Outcome},
        memory::VaultPreview,
        new_room,
        room_usage::{usage_by_room, usage_line},
    },
    theme::Side,
};
use chrono::{TimeDelta, Utc};
use gpui::{
    Animation, AnimationExt, AnyElement, BoxShadow, Context, ElementId, FontWeight, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, PathPromptOptions, SharedString, Styled, Task,
    Window, deferred, div, ease_in_out, prelude::*, px, uniform_list,
};

/// What the folder picker found.
enum Picked {
    /// An existing room to open.
    Room(PathBuf),
    /// A folder for a new room: the dialog asks for its profile.
    Profile(Dialog),
}

/// What the folder picker is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// New room: create the room (or reuse the one there) and register it.
    New,
    /// Open room: register an existing room, create nothing.
    Open,
}

#[derive(Default)]
pub(super) struct SidebarState {
    usage: HashMap<PathBuf, SharedString>,
    /// The folder picker is open or its room is being made, and for which Rooms menu row.
    picking: Option<Pick>,
    /// Why the last New room or Open room failed, shown under the header.
    pub(super) creation_error: Option<SharedString>,
    /// The New room dialog, open after the folder is picked until a profile is chosen.
    pub(super) new_room: Option<super::new_room_dialog::Dialog>,
    /// The rooms filter, always shown at the top of the room list.
    filter: LineInput,
    /// The room menu (right click on a room) while it is open.
    pub(super) room_menu: Option<super::room_menu::RoomMenu>,
    /// The room menu's Rename dialog while it is open.
    pub(super) rename_dialog: Option<super::room_menu::RenameDialog>,
}

impl SidebarState {
    /// The filter text; empty shows every room.
    fn query(&self) -> String {
        self.filter.text()
    }
}

impl RoomiaApp {
    pub(super) fn watch_room_usage(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Ok((open, rooms, every)) = this.read_with(cx, |app, _| {
                    let rooms = app
                        .shell
                        .entries()
                        .iter()
                        .filter(|entry| entry.exists && app.sidebar_open)
                        .map(|entry| entry.room.clone())
                        .collect::<Vec<_>>();
                    let interval = if rooms.is_empty() {
                        app.settings.poll.registry_ms
                    } else {
                        30_000
                    };
                    (app.sidebar_open, rooms, app.poll_every(interval))
                }) else {
                    break;
                };
                if open {
                    let usage = cx
                        .background_executor()
                        .spawn(async move {
                            rooms
                                .into_iter()
                                .filter_map(|room| {
                                    room_usage_label(&room).map(|usage| (room, usage))
                                })
                                .collect()
                        })
                        .await;
                    if this
                        .update(cx, |app, cx| {
                            if app.sidebar_state.usage != usage {
                                app.sidebar_state.usage = usage;
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                cx.background_executor().timer(every).await;
            }
        })
    }

    fn pick_room_folder(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_state.picking.is_some() {
            return;
        }
        self.sidebar_state.picking = Some(pick);
        self.sidebar_state.creation_error = None;
        cx.notify();
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(text::select_folder().into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let made = match picked.await {
                Ok(Ok(paths)) => match paths.and_then(|paths| paths.into_iter().next()) {
                    Some(folder) => Some(
                        cx.background_executor()
                            .spawn(async move {
                                match pick {
                                    // The profile is chosen next, in the dialog.
                                    Pick::New => Dialog::load(folder)
                                        .map(Picked::Profile)
                                        .map_err(|error| format!("{error:#}")),
                                    Pick::Open => new_room::open_room(&folder)
                                        .map(Picked::Room)
                                        .map_err(|error| error.to_string()),
                                }
                            })
                            .await,
                    ),
                    None => None,
                },
                Ok(Err(error)) => Some(Err(error.to_string())),
                Err(error) => Some(Err(text::picker_closed(&error.to_string()))),
            };
            // An opened room is registered, which the regular registry poll picks up.
            let _ = this.update_in(cx, |app, window, cx| {
                app.sidebar_state.picking = None;
                app.sidebar_state.creation_error = None;
                match made {
                    Some(Ok(Picked::Room(room))) => app.select(room, cx),
                    // A new room is made, and opened, once the dialog has its profile.
                    Some(Ok(Picked::Profile(dialog))) => {
                        app.open_new_room_dialog(dialog, window, cx)
                    }
                    Some(Err(error)) => app.sidebar_state.creation_error = Some(error.into()),
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The New room and Open room buttons of the empty center. While the sidebar is closed,
    /// why the last one failed is shown under them.
    pub(super) fn room_start_buttons(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let picking = self.sidebar_state.picking;
        let label = |pick: Pick, idle: &'static str| {
            if picking == Some(pick) {
                text::opening()
            } else {
                idle
            }
        };
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(s.pad_small))
            .pt(px(s.pad_small))
            .child(
                div()
                    .flex()
                    .gap(px(s.pad_small))
                    .child(
                        button(
                            theme,
                            "empty-new-room",
                            label(Pick::New, text::new_room()),
                            true,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_room_folder(Pick::New, window, cx)
                        })),
                    )
                    .child(
                        button(
                            theme,
                            "empty-open-room",
                            label(Pick::Open, text::open_room()),
                            false,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_room_folder(Pick::Open, window, cx)
                        })),
                    ),
            )
            .when_some(
                self.sidebar_state
                    .creation_error
                    .clone()
                    .filter(|_| !self.sidebar_open),
                |el, error| el.child(div().text_color(hsla(theme.colors.bad)).child(error)),
            )
            .into_any_element()
    }

    /// A key in the focused rooms filter. Escape clears it and gives the focus back.
    fn filter_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let input = &mut self.sidebar_state.filter;
        let keystroke = &event.keystroke;
        let typed = line_input::typed(
            keystroke.key_char.as_deref(),
            keystroke.modifiers.control,
            keystroke.modifiers.platform,
        );
        match input.key(&keystroke.key, typed) {
            Outcome::Edited | Outcome::Submit => {}
            Outcome::Cancel => {
                self.sidebar_state.filter = LineInput::default();
                self.focus_pending = true;
            }
        }
        // The list is shorter or longer now; start it from the top.
        self.list_scroll = Default::default();
        cx.stop_propagation();
        cx.notify();
    }

    /// One icon button of the sidebar header: a name in its tooltip, the raised look while its
    /// window or work is open. Like the other icon buttons it takes no keyboard focus.
    fn head_button(
        &self,
        id: &'static str,
        glyph: Icon,
        label: impl Into<SharedString>,
        active: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        div()
            .id(id)
            .size(px(theme.sizes.button))
            .rounded(px(theme.radii.button))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(active, |el| el.bg(hsla(c.raised)))
            .when(!active, |el| el.hover(|style| style.bg(hsla(c.hover))))
            .tooltip(tip(label.into(), theme.clone(), self.fonts.ui.clone()))
            .child(icon(
                glyph,
                theme.sizes.icon,
                if active { c.text } else { c.faint },
            ))
    }

    /// The header's Settings button; lit while the Settings window is open.
    fn settings_button(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        // A closed window's handle fails to update; the gear then opens a fresh one.
        let open = match self.settings_window {
            Some(window) => window.update(cx, |_, _, _| ()).is_ok(),
            None => false,
        };
        self.head_button("open-settings", Icon::Gear, text::settings(), open)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_settings(cx)))
    }

    /// The Rooms menu under its header button: New room and Open room, each runs the folder
    /// picker as its button did. The app's menu backdrop closes it on Escape or a click outside.
    fn rooms_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let picking = self.sidebar_state.picking.is_some();
        let row = |id: &'static str, label: &'static str, pick: Pick| {
            div()
                .id(id)
                .h(px(s.row_height))
                .flex()
                .items_center()
                .px(px(s.pad))
                .whitespace_nowrap()
                .text_size(px(s.text_label))
                .when(picking, |el| el.cursor_default())
                .when(!picking, |el| {
                    el.cursor_pointer()
                        .hover(|style| style.bg(hsla(c.hover)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_dropdown(cx);
                            this.pick_room_folder(pick, window, cx);
                        }))
                })
                .child(label)
        };
        let style = &theme.card;
        div()
            .id("rooms-menu")
            .absolute()
            .top(gpui::relative(1.))
            .right_0()
            .mt(px(s.tiny))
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
                    BoxShadow::new(px(0.), px(style.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(style.shadow_blur)),
                ])
            })
            .occlude()
            .child(row("rooms-menu-new", text::new_room(), Pick::New))
            .child(row("rooms-menu-open", text::open_room(), Pick::Open))
            .into_any_element()
    }

    pub(super) fn sidebar(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let width = s.sidebar_width;

        let picking = self.sidebar_state.picking.is_some();
        let rooms_open = self.dropdown.open() == Some(TopCard::Rooms);
        let rooms_button = self.head_button(
            "rooms-menu-button",
            Icon::Plus,
            if picking {
                text::opening()
            } else {
                text::add_room()
            },
            picking || rooms_open,
        );
        // One folder at a time: while the picker works the button shows it and opens nothing.
        let rooms_button = if picking {
            rooms_button.cursor_default()
        } else {
            rooms_button.on_click(cx.listener(|this, _, window, cx| {
                this.toggle_dropdown(TopCard::Rooms, true, window, cx)
            }))
        };
        let rooms_button = div()
            .relative()
            .flex_none()
            .child(rooms_button)
            .when(rooms_open && !picking, |el| {
                el.child(deferred(self.rooms_menu(cx)).with_priority(1))
            });
        let head = div()
            .h(px(s.top_bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .pl(px(s.pad + s.tiny))
            .pr(px(s.pad_small))
            .child(logo::logo(s.sidebar_logo, theme.icon_colors()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(s.sidebar_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("roomia"),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .child(rooms_button)
                    .child(
                        self.head_button("open-accounts", Icon::Lock, text::accounts(), false)
                            .on_click(cx.listener(|this, _, _, cx| this.open_login(cx))),
                    )
                    .child(self.settings_button(cx))
                    .child(
                        self.head_button(
                            "open-plugins",
                            Icon::Plug,
                            text::plugins(),
                            self.plugins_window
                                .is_some_and(|window| window.update(cx, |_, _, _| ()).is_ok()),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.open_plugins(cx))),
                    )
                    .child(
                        self.head_button(
                            "close-sidebar",
                            Icon::Side,
                            text::collapse_sidebar(),
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                    ),
            );

        let filter_row = {
            let (before, after) = self.sidebar_state.filter.split();
            let empty = before.is_empty() && after.is_empty();
            let focused = self.sidebar_filter_focus.is_focused(window);
            div()
                .id("rooms-filter")
                .track_focus(&self.sidebar_filter_focus)
                .flex_none()
                .h(px(s.button + s.small))
                .mx(px(s.pad + s.small))
                .mb(px(s.small))
                .px(px(s.pad_small))
                .flex()
                .items_center()
                .gap(px(s.tiny))
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(if focused { c.accent } else { c.line }))
                .cursor_text()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(s.text_small))
                .text_color(hsla(c.text))
                .child(before)
                .when(focused, |el| {
                    el.child(div().w(px(1.)).h(px(s.text_small)).bg(hsla(c.accent_2)))
                })
                .child(after)
                .when(empty, |el| {
                    el.child(
                        div()
                            .text_color(hsla(c.faint))
                            .child(text::filter_placeholder()),
                    )
                })
                .child(div().flex_1())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.sidebar_filter_focus.focus(window, cx);
                        cx.notify();
                    }),
                )
                .on_key_down(
                    cx.listener(|this, event: &KeyDownEvent, _, cx| this.filter_key(event, cx)),
                )
        };

        let list = &self.shell.list;
        let missing = list.missing;
        let show_missing = self.shell.show_missing;
        let missing_action = |label| {
            div()
                .id("toggle-missing")
                .cursor_pointer()
                .text_color(hsla(c.accent_2))
                .hover(|style| style.text_color(hsla(c.text)))
                .child(label)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.shell.toggle_missing();
                    cx.notify();
                }))
        };
        let summary: SharedString = if self.shell.index_loaded() {
            list.summary().into()
        } else {
            text::reading().into()
        };
        let label = div()
            .flex()
            .flex_none()
            .justify_between()
            .px(px(s.pad + s.small))
            .pt(px(s.pad_small + s.tiny))
            .pb(px(s.small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .child(text::rooms())
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(summary)
                    .when(missing > 0 && show_missing, |el| {
                        el.child(missing_action(text::hide()))
                    }),
            );

        let footer = (missing > 0 && !show_missing).then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_x(px(s.small))
                .px(px(s.pad + s.small))
                .py(px(s.pad_small))
                .border_t_1()
                .border_color(hsla(c.line))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                // One line at any width: the text gives way (ellipsis), "Show" keeps its size.
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(text::missing_hidden(missing)),
                )
                .child(missing_action(text::show()).flex_none().whitespace_nowrap())
        });

        let count = list.rows.len();
        let query = self.sidebar_state.query();
        let visible = list.matching(&query);
        // Reserve two room rows so a short window shrinks Quota first.
        let usage_height = if self.sidebar_state.usage.is_empty() {
            0.
        } else {
            s.quota_line_height
        };
        let min_rows_height = px(2.0 * (s.row_height + usage_height + s.tiny));
        let rows: AnyElement = if let Some(error) = self.shell.index_error() {
            div()
                .flex_1()
                .min_h(min_rows_height)
                .overflow_hidden()
                .px(px(s.pad + s.small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.bad))
                .child(error.to_owned())
                .into_any_element()
        } else if self.shell.index_loaded() && count == 0 {
            div()
                .flex_1()
                .min_h(min_rows_height)
                .overflow_hidden()
                .px(px(s.pad + s.small))
                .text_size(px(s.text_label))
                .text_color(hsla(c.faint))
                .child(text::no_rooms())
                .into_any_element()
        } else if visible.is_empty() {
            div()
                .flex_1()
                .min_h(min_rows_height)
                .overflow_hidden()
                .px(px(s.pad + s.small))
                .text_size(px(s.text_label))
                .text_color(hsla(c.faint))
                .child(text::no_matches())
                .into_any_element()
        } else {
            let shown = visible.len();
            uniform_list(
                "rooms",
                shown,
                cx.processor(move |this, range: Range<usize>, _window: &mut Window, cx| {
                    this.room_rows(range, &visible, usage_height, cx)
                }),
            )
            .track_scroll(&self.list_scroll)
            .flex_1()
            .min_h(min_rows_height)
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .into_any_element()
        };

        let mode = self.memory.preview;
        let arrow = div()
            .id("sidebar-memory-mode")
            .flex_none()
            .size(px(s.button))
            .rounded(px(theme.radii.button))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_color(hsla(c.faint))
            .hover(|style| style.bg(hsla(c.hover)).text_color(hsla(c.text)))
            .child("›")
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // The arrow switches the mode; it must not also open the Memory tab.
            .on_click(cx.listener(|this, _, _, cx| {
                this.memory.cycle_preview();
                cx.stop_propagation();
                cx.notify();
            }));
        // With no room open there is no vault to read.
        let preview = match mode {
            _ if self.shell.selected().is_none() => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text::vault_no_room())
                .into_any_element(),
            VaultPreview::Graph => self.vault_preview_graph(),
            VaultPreview::LastNote => self.vault_preview_last_note(cx),
        };
        let memory = card(
            &theme,
            c.neutral,
            card_head(&theme, text::room_vault(), mode.label()).child(arrow),
            div()
                .size_full()
                .rounded(px(theme.radii.button))
                .overflow_hidden()
                .child(preview),
        )
        .id("sidebar-memory")
        .flex_none()
        .h(px(s.memory_card_height))
        .m(px(s.pad_small))
        // Same distance from the window's bottom edge as the chairs strip in the center,
        // so the two cards end on one line.
        .mb(px(s.bottom_edge()))
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            this.tab = super::Tab::Memory;
            this.read_memory(cx);
            cx.notify();
        }));

        let quota = theme.layout.quota_card.then(|| {
            self.quota_card(cx)
                .flex_initial()
                .h(px(s.quota_card_height))
                .min_h(px(s.quota_card_min_height.min(s.quota_card_height)))
                .max_h(gpui::relative(s.quota_max_height_fraction))
                .mx(px(s.pad_small))
                .mt(px(s.pad_small))
        });
        let inner = div()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .child(head)
            .child(filter_row)
            .child(label)
            .when_some(self.sidebar_state.creation_error.clone(), |el, error| {
                // The whole error, wrapped and scrollable, until it is dismissed.
                el.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .gap(px(s.pad_small))
                        .px(px(s.pad + s.small))
                        .pb(px(s.small))
                        .text_size(px(s.text_small))
                        .child(
                            div()
                                .id("new-room-error")
                                .flex_1()
                                .min_w_0()
                                .max_h(px(s.sidebar_width))
                                .overflow_y_scroll()
                                .text_color(hsla(c.bad))
                                .child(error),
                        )
                        .child(
                            div()
                                .id("dismiss-new-room-error")
                                .flex_none()
                                .cursor_pointer()
                                .text_color(hsla(c.faint))
                                .hover(|style| style.text_color(hsla(c.text)))
                                .tooltip(tip(
                                    SharedString::from(text::dismiss_error()),
                                    theme.clone(),
                                    self.fonts.ui.clone(),
                                ))
                                .child("×")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sidebar_state.creation_error = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(rows)
            .children(footer)
            .children(quota)
            .child(memory);

        let open = self.sidebar_open;
        let right = theme.layout.sidebar_side == Side::Right;
        let border = move |el: gpui::Div| {
            if right {
                el.border_l_1()
            } else {
                el.border_r_1()
            }
        };
        let shell = div()
            .h_full()
            .flex_none()
            .overflow_hidden()
            .bg(hsla(theme.backdrop(c.sidebar)))
            .border_color(hsla(c.line))
            .child(inner);
        let young = self
            .sidebar_toggled_at
            .map(|at| at.elapsed().as_millis() as u64);
        if !slide_plays(young, theme.motion.sidebar_ms, super::motion::moving()) {
            return shell
                .w(px(if open { width } else { 0. }))
                .when(open, border)
                .into_any_element();
        }
        shell
            .with_animation(
                ElementId::NamedInteger("sidebar".into(), self.sidebar_moves),
                Animation::new(Duration::from_millis(theme.motion.sidebar_ms))
                    .with_easing(ease_in_out),
                move |el, t| {
                    let shown = if open { t } else { 1. - t };
                    el.w(px(width * shown)).when(shown > 0., border)
                },
            )
            .into_any_element()
    }

    fn room_rows(
        &mut self,
        range: Range<usize>,
        visible: &[usize],
        usage_height: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let selected = self.shell.selected().map(ToOwned::to_owned);
        let selection = self.shell.selection;
        let animate_selection = self.selection_plays();
        range
            .filter_map(|at| visible.get(at).copied())
            .filter_map(|ix| self.shell.list.rows.get(ix).cloned().map(|row| (ix, row)))
            .map(|(ix, row)| {
                let is_selected = selected.as_deref() == Some(row.path.as_path());
                // A leader running in this window counts as running too.
                let lead = self.leader_state(&row.path);
                let running = row.running || lead == Some(true);
                let text = if running { c.text } else { c.faint };
                let usage = self
                    .sidebar_state
                    .usage
                    .get(&row.path)
                    .filter(|_| row.exists);
                let title: SharedString = match usage {
                    Some(usage) => format!("{}\n{usage}", row.path.display()),
                    None => row.path.display().to_string(),
                }
                .into();
                let path = row.path.clone();
                let dot = div()
                    .size(px(s.status_dot))
                    .rounded_full()
                    .flex_none()
                    .when(running, |el| {
                        el.bg(hsla(c.good)).shadow(vec![
                            gpui::BoxShadow::new(
                                px(0.),
                                px(0.),
                                hsla(c.good.alpha(theme.opacity.dot_glow)),
                            )
                            .blur_radius(px(s.status_dot)),
                        ])
                    })
                    .when(!running, |el| el.border_1().border_color(hsla(c.faint)));
                let name = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(s.icon_gap))
                    .overflow_hidden()
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .when(running, |el| el.font_weight(FontWeight::SEMIBOLD))
                            .when(!running, |el| el.opacity(theme.opacity.stopped))
                            .child(row.name.clone()),
                    )
                    .when_some(row.hint.clone(), |el, hint| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(hint),
                        )
                    });
                let count = row.note(lead);
                let mark_height = s.row_height * 0.43;
                let element = div()
                    .id(ElementId::NamedInteger("room".into(), ix as u64))
                    .relative()
                    .h(px(s.row_height + usage_height))
                    .flex()
                    .flex_col()
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .text_color(hsla(text))
                    .when(!row.exists, |el| el.opacity(theme.opacity.missing))
                    .when(!is_selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .tooltip(tip(title, theme.clone(), self.fonts.mono.clone()))
                    .child(
                        div()
                            .h(px(s.row_height))
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .pl(px(s.pad))
                            .pr(px(s.pad_small))
                            .child(dot)
                            .child(name)
                            .when_some(count, |el, count| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .font(self.fonts.mono.clone())
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.faint))
                                        .child(count),
                                )
                            }),
                    )
                    .when_some(usage, |el, usage| {
                        el.child(
                            div()
                                .id("room-usage")
                                .h(px(usage_height))
                                .ml(px(s.pad + s.status_dot + s.pad_small))
                                .mr(px(s.pad_small))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(usage.clone()),
                        )
                    })
                    .when(row.exists, |el| {
                        el.on_drag(
                            RoomPaneDrag {
                                room: row.path.clone(),
                                label: row.name.clone(),
                            },
                            |drag, _, _, cx| cx.new(|_| drag.clone()),
                        )
                    })
                    // A right click opens the room menu at the pointer; it does not select.
                    .on_mouse_down(MouseButton::Right, {
                        let path = path.clone();
                        cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_room_menu(path.clone(), event.position, window, cx);
                        })
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.select(path.clone(), cx)));
                if !is_selected {
                    return element.into_any_element();
                }
                // The selected row: raised background and the accent marker grow in.
                let raised = c.raised;
                let accent = c.accent_2;
                let top = (s.row_height - mark_height) / 2.;
                if !animate_selection {
                    return element
                        .bg(hsla(raised))
                        .child(
                            div()
                                .absolute()
                                .left(px(s.marker))
                                .top(px(top))
                                .w(px(s.marker))
                                .h(px(mark_height))
                                .rounded(px(s.tiny))
                                .bg(hsla(accent)),
                        )
                        .into_any_element();
                }
                element
                    .child(
                        div()
                            .absolute()
                            .left(px(s.marker))
                            .top(px(top))
                            .w(px(s.marker))
                            .h(px(mark_height))
                            .rounded(px(s.tiny))
                            .bg(hsla(accent))
                            .with_animation(
                                ElementId::NamedInteger("mark".into(), selection),
                                Animation::new(Duration::from_millis(theme.motion.select_ms))
                                    .with_easing(ease_in_out),
                                move |el, t| {
                                    el.h(px(mark_height * t))
                                        .top(px(top + mark_height * (1. - t) / 2.))
                                },
                            ),
                    )
                    .with_animation(
                        ElementId::NamedInteger("selected".into(), selection),
                        Animation::new(Duration::from_millis(theme.motion.select_ms))
                            .with_easing(ease_in_out),
                        move |el, t| el.bg(hsla(raised.alpha(raised.a * t))),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

fn room_usage_label(room: &Path) -> Option<SharedString> {
    let day_start = Utc::now() - TimeDelta::hours(24);
    let usage = usage_by_room(&[room.to_owned()], day_start);
    let usage = usage.first()?;
    (usage.total_tokens > 0).then(|| usage_line(usage).into())
}

/// Whether a one-shot transition plays this frame: motion is on, the duration is positive, and
/// the trigger happened `young_ms` ago, within the transition's own length. When motion turns
/// back on long after the last change, the transition must not replay, so it stays off.
pub(super) fn slide_plays(young_ms: Option<u64>, slide_ms: u64, moving: bool) -> bool {
    moving && slide_ms > 0 && young_ms.is_some_and(|ms| ms <= slide_ms)
}

mod text {
    use roomia_i18n::t;

    pub fn select_folder() -> &'static str {
        t("sidebar.select_folder", "Select folder")
    }

    pub fn picker_closed(error: &str) -> String {
        t(
            "sidebar.picker_closed",
            "Folder picker closed unexpectedly ({error})",
        )
        .replace("{error}", error)
    }

    pub fn dismiss_error() -> &'static str {
        t("sidebar.dismiss_error", "Dismiss")
    }

    pub fn settings() -> &'static str {
        t("sidebar.settings", "Settings")
    }

    pub fn new_room() -> &'static str {
        t("sidebar.new_room", "New room")
    }

    pub fn open_room() -> &'static str {
        t("sidebar.open_room", "Open room")
    }

    pub fn opening() -> &'static str {
        t("sidebar.opening", "Opening…")
    }

    pub fn rooms() -> &'static str {
        t("sidebar.rooms", "Rooms")
    }

    pub fn add_room() -> &'static str {
        t("sidebar.add_room", "New or open room")
    }

    pub fn vault_no_room() -> &'static str {
        t("sidebar.vault_no_room", "Open a room to see its notes.")
    }

    pub fn accounts() -> &'static str {
        t("sidebar.accounts", "Accounts")
    }

    pub fn plugins() -> &'static str {
        t("sidebar.plugins", "Plugins")
    }

    pub fn collapse_sidebar() -> &'static str {
        t("sidebar.collapse_sidebar", "Collapse sidebar")
    }

    pub fn filter_placeholder() -> &'static str {
        t("sidebar.filter_placeholder", "Filter by name or path")
    }

    pub fn reading() -> &'static str {
        t("sidebar.reading", "reading...")
    }

    pub fn hide() -> &'static str {
        t("sidebar.hide", "Hide")
    }

    pub fn missing_hidden(missing: usize) -> String {
        t(
            "sidebar.missing_hidden",
            "{missing} rooms with missing folders hidden.",
        )
        .replace("{missing}", &missing.to_string())
    }

    pub fn show() -> &'static str {
        t("sidebar.show", "Show")
    }

    pub fn no_rooms() -> &'static str {
        t("sidebar.no_rooms", "No rooms yet.")
    }

    pub fn no_matches() -> &'static str {
        t("sidebar.no_matches", "No rooms match the filter.")
    }

    pub fn room_vault() -> &'static str {
        t("sidebar.room_vault", "Room vault")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slide_plays_only_just_after_a_real_toggle() {
        assert!(slide_plays(Some(0), 180, true));
        assert!(slide_plays(Some(180), 180, true));
        assert!(!slide_plays(None, 180, true));
        assert!(!slide_plays(Some(5_000), 180, true));
        assert!(!slide_plays(Some(0), 180, false));
        assert!(!slide_plays(Some(0), 0, true));
    }
}
