//! The retractable sidebar: rooms, account quotas and a shortcut to the vault.

use std::{
    cell::RefCell,
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use super::{
    MOTION_FRAME, RoomiaApp,
    center::RoomPaneDrag,
    globe, logo,
    new_room_dialog::Dialog,
    widgets::{Icon, button, disabled, focus_ring, hsla, icon, menu_surface, pressable, tip},
};
use crate::{
    state::{
        dropdown::TopCard,
        line_input::{self, LineInput, Outcome},
        memory::VaultPreview,
        new_room,
        room_usage::{usage_by_room, usage_line},
    },
    theme::{Color, Side},
};
use chrono::{TimeDelta, Utc};
use gpui::{
    Animation, AnimationExt, AnyElement, Context, ElementId, FontWeight, IntoElement, KeyDownEvent,
    LineCap, LineJoin, MouseButton, MouseMoveEvent, ParentElement, PathBuilder, PathPromptOptions,
    PathStyle, SharedString, StrokeOptions, Styled, Task, Window, canvas, deferred, div,
    ease_in_out, fill, point, prelude::*, px, relative, size, uniform_list,
};

/// The mockup's measures for the sidebar.
const GAP: f32 = 14.0;
const SIDE_HEAD: f32 = 39.0;
const ROOM_ROW: f32 = 30.0;
const BRAND_BUTTON: f32 = 26.0;
/// One rise or fall of the selected room's bars.
const WAVE_PERIOD: Duration = Duration::from_millis(1250);
/// The height below which the mockup gives Quota a little more and the vault a little less.
const SHORT_WINDOW: f32 = 780.0;
/// The height from which the mockup gives Quota a little less and the vault a little more.
const TALL_WINDOW: f32 = 950.0;

fn sidebar_shares(viewport_height: f32) -> (f32, f32) {
    if viewport_height <= SHORT_WINDOW {
        (0.36, 0.20)
    } else if viewport_height >= TALL_WINDOW {
        (0.34, 0.24)
    } else {
        (0.35, 0.22)
    }
}

/// The mockup's line icons that `widgets` has none of, on its 24 by 24 grid.
#[derive(Clone, Copy)]
pub(super) enum Glyph {
    Search,
    Check,
    Clock,
    Cross,
    Right,
    Refresh,
    Gauge,
    Globe,
    Arrow,
    Folder,
}

pub(super) fn glyph(glyph: Glyph, side: f32, stroke: f32, color: Color) -> impl IntoElement {
    let color = hsla(color);
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let k = side / 24.0;
            let at = |x: f32, y: f32| bounds.origin + point(px(x * k), px(y * k));
            let width = stroke * k;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            let poly = |p: &mut PathBuilder, points: &[(f32, f32)]| {
                p.move_to(at(points[0].0, points[0].1));
                for &(x, y) in &points[1..] {
                    p.line_to(at(x, y));
                }
            };
            let arc = |p: &mut PathBuilder, r: f32, large: bool, sweep: bool, x: f32, y: f32| {
                p.arc_to(point(px(r * k), px(r * k)), px(0.), large, sweep, at(x, y));
            };
            let circle = |p: &mut PathBuilder, x: f32, y: f32, r: f32| {
                p.move_to(at(x + r, y));
                arc(p, r, false, true, x - r, y);
                arc(p, r, false, true, x + r, y);
            };
            match glyph {
                Glyph::Search => {
                    circle(&mut p, 10., 10., 7.);
                    poly(&mut p, &[(15., 15.), (21., 21.)]);
                }
                Glyph::Check => poly(&mut p, &[(4., 12.), (9., 17.), (20., 6.)]),
                Glyph::Clock => {
                    circle(&mut p, 12., 12., 9.);
                    poly(&mut p, &[(12., 6.), (12., 12.), (16., 14.)]);
                }
                Glyph::Cross => {
                    poly(&mut p, &[(6., 6.), (18., 18.)]);
                    poly(&mut p, &[(6., 18.), (18., 6.)]);
                }
                Glyph::Right => poly(&mut p, &[(9., 6.), (15., 12.), (9., 18.)]),
                Glyph::Refresh => {
                    poly(&mut p, &[(21., 4.), (21., 10.), (15., 10.)]);
                    p.move_to(at(20., 9.));
                    arc(&mut p, 8.5, true, false, 20., 16.);
                }
                Glyph::Gauge => {
                    p.move_to(at(4., 19.));
                    arc(&mut p, 10., true, true, 20., 19.);
                    poly(&mut p, &[(12., 15.), (17., 9.)]);
                    circle(&mut p, 12., 15., 1.);
                }
                Glyph::Globe => {
                    circle(&mut p, 12., 12., 10.);
                    poly(&mut p, &[(2., 12.), (22., 12.)]);
                    p.move_to(at(12., 2.));
                    p.curve_to(at(12., 22.), at(3., 12.));
                    p.curve_to(at(12., 2.), at(21., 12.));
                }
                Glyph::Arrow => {
                    poly(&mut p, &[(5., 19.), (19., 5.)]);
                    poly(&mut p, &[(6., 5.), (19., 5.), (19., 18.)]);
                }
                Glyph::Folder => poly(
                    &mut p,
                    &[
                        (3., 5.),
                        (10., 5.),
                        (12., 7.),
                        (21., 7.),
                        (21., 19.),
                        (3., 19.),
                        (3., 5.),
                    ],
                ),
            }
            if let Ok(path) = p.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(side))
    .flex_none()
}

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
    /// The land of the vault globe under the pointer.
    globe_hot: Option<usize>,
    /// Where the vault globe's land dots were last painted.
    globe_preview: Rc<RefCell<globe::Preview>>,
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
                let Ok((open, rooms, interval)) = this.read_with(cx, |app, _| {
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
                    (app.sidebar_open, rooms, interval)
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
                // Taken after the read: the window may have come back during it.
                let Ok((every, presence)) = this.read_with(cx, |app, _| app.poll_wait(interval))
                else {
                    break;
                };
                presence.pause(every, cx.background_executor()).await;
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
            starting_directory: None,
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
            .size(px(BRAND_BUTTON))
            .rounded(px(theme.radii.button))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(active, |el| el.bg(hsla(c.raised)))
            .when(!active, |el| pressable(el, theme, theme.radii.button))
            .tooltip(tip(label.into(), theme.clone(), self.fonts.ui.clone()))
            .child(icon(glyph, 16.0, if active { c.text } else { c.muted }))
    }

    /// The header's Settings button; lit while the Settings overlay is open.
    fn settings_button(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let open = self.settings_open();
        self.head_button("open-settings", Icon::Gear, text::settings(), open)
            .on_click(cx.listener(|this, _, window, cx| this.toggle_settings(window, cx)))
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
                .when(picking, |el| disabled(el, theme, false))
                .when(!picking, |el| {
                    pressable(el, theme, 0.0).on_click(cx.listener(move |this, _, window, cx| {
                        this.close_dropdown(cx);
                        this.pick_room_folder(pick, window, cx);
                    }))
                })
                .child(label)
        };
        menu_surface(theme)
            .id("rooms-menu")
            .absolute()
            .top(gpui::relative(1.))
            .right_0()
            .mt(px(s.tiny))
            .text_color(hsla(c.text))
            .occlude()
            .child(row("rooms-menu-new", text::new_room(), Pick::New))
            .child(row("rooms-menu-open", text::open_room(), Pick::Open))
            .into_any_element()
    }

    pub(super) fn sidebar(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let width = s.sidebar_width_at(f32::from(window.viewport_size().width));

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
        let head =
            div()
                .h(px(s.top_bar_height))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(1.))
                .pl(px(GAP))
                .pr(px(10.))
                .child(logo::logo(s.sidebar_logo, theme.icon_colors()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .ml(px(8.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(s.sidebar_title))
                        .text_color(hsla(c.ink))
                        .font_weight(FontWeight::SEMIBOLD)
                        // GPUI has no letter spacing: each letter is pulled 0.55px onto the last.
                        .children("roomia".chars().map(|letter| {
                            div().flex_none().mr(px(-0.55)).child(letter.to_string())
                        })),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(1.))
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
                .h(px(32.))
                .mx(px(GAP))
                .mt(px(GAP))
                .mb(px(4.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(theme.radii.input))
                .border_1()
                .border_color(hsla(c.line))
                .when(focused, |el| el.shadow(vec![focus_ring(&theme)]))
                .bg(hsla(c.quiet))
                .child(
                    div()
                        .mr(px(7.))
                        .child(glyph(Glyph::Search, 15., 1.7, c.muted)),
                )
                .cursor_text()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(13.))
                .text_color(hsla(c.text))
                .child(before)
                .when(focused, |el| {
                    el.child(div().w(px(1.)).h(px(13.)).bg(hsla(c.accent_2)))
                })
                .child(after)
                .when(empty, |el| {
                    el.child(
                        div()
                            .text_color(hsla(c.faint.mix(c.text, 0.78)))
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
                .rounded(px(theme.radii.button))
                .text_color(hsla(c.accent_2))
                .map(|el| pressable(el, &theme, theme.radii.button))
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
            .items_center()
            .gap(px(8.))
            .min_h(px(SIDE_HEAD))
            .px(px(GAP))
            .text_size(px(13.))
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(text::rooms()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .text_size(px(12.))
                    .text_color(hsla(c.muted))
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
                .gap_x(px(s.pad_small))
                .px(px(GAP))
                .py(px(5.))
                .text_size(px(11.5))
                .text_color(hsla(c.faint))
                .child(glyph(Glyph::Folder, 13., 1.7, c.faint))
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
        let min_rows_height = px(2.0 * ROOM_ROW);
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
                    this.room_rows(range, &visible, cx)
                }),
            )
            .track_scroll(&self.list_scroll)
            .flex_1()
            .min_h(min_rows_height)
            // The list reaches 5px into the section's padding.
            .px(px(GAP - 5.))
            .into_any_element()
        };

        let mode = self.memory.preview;
        let arrow = div()
            .id("sidebar-memory-mode")
            .flex_none()
            .size(px(24.))
            .rounded(px(theme.radii.button))
            .flex()
            .items_center()
            .justify_center()
            .text_color(hsla(c.faint))
            .map(|el| pressable(el, &theme, theme.radii.button))
            .child("›")
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // The arrow switches the mode; it must not also open the Memory tab.
            .on_click(cx.listener(|this, _, _, cx| {
                this.memory.cycle_preview();
                this.sidebar_state.globe_hot = None;
                this.sidebar_state.globe_preview.borrow_mut().hits.clear();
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
            VaultPreview::Graph => self.vault_preview_graph(
                self.sidebar_state.globe_hot,
                self.sidebar_state.globe_preview.clone(),
            ),
            VaultPreview::LastNote => div()
                .size_full()
                .px(px(GAP))
                .child(self.vault_preview_last_note(cx))
                .into_any_element(),
        };
        let viewport_height = f32::from(window.viewport_size().height);
        let (quota_share, vault_share) = sidebar_shares(viewport_height);
        let open_graph = div()
            .id("sidebar-open-graph")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .p(px(4.))
            .rounded(px(theme.radii.button))
            .text_size(px(12.))
            .font_weight(FontWeight::NORMAL)
            .text_color(hsla(c.muted))
            .map(|el| pressable(el, &theme, theme.radii.button))
            .child(mode.label())
            .child(glyph(Glyph::Arrow, 13., 1.7, c.muted))
            .on_click(cx.listener(|this, _, _, cx| this.open_vault(None, cx)));
        let memory = div()
            .id("sidebar-memory")
            .h(relative(vault_share))
            .min_h_0()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .min_h(px(SIDE_HEAD))
                    .px(px(GAP))
                    .text_size(px(13.))
                    .child(glyph(Glyph::Globe, 16., 1.7, c.muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.ink))
                            .child(text::room_vault()),
                    )
                    .child(open_graph)
                    .child(arrow),
            )
            .child(
                div()
                    .id("sidebar-world")
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .cursor_pointer()
                    .child(preview)
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        let hot = globe::land_at(
                            &this.sidebar_state.globe_preview.borrow().hits,
                            f32::from(event.position.x),
                            f32::from(event.position.y),
                        );
                        this.hover_globe(hot, cx);
                    }))
                    .on_hover(cx.listener(|this, inside: &bool, _, cx| {
                        if !inside {
                            this.hover_globe(None, cx);
                        }
                    }))
                    .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                        let position = event.position();
                        let land = globe::land_at(
                            &this.sidebar_state.globe_preview.borrow().hits,
                            f32::from(position.x),
                            f32::from(position.y),
                        );
                        this.open_vault(land, cx)
                    })),
            );

        // Above Quota, on a row of its own: the header has no room for another button.
        let usage_link = div()
            .id("open-usage")
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_h(px(SIDE_HEAD))
            .px(px(GAP))
            .border_t_1()
            .border_color(hsla(c.line))
            .text_size(px(13.))
            .map(|el| pressable(el, &theme, 0.0))
            .child(icon(Icon::Token, 16.0, c.muted))
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(text::usage()),
            )
            .child(glyph(Glyph::Right, 12., 1.7, c.muted))
            .on_click(cx.listener(|this, _, window, cx| this.open_usage(window, cx)));
        let quota = theme.layout.quota_card.then(|| {
            self.quota_section(viewport_height, cx)
                .h(relative(quota_share))
                .min_h_0()
                .border_t_1()
                .border_color(hsla(c.line))
        });
        let inner = div()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .child(head)
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .pb(px(8.))
                    .border_t_1()
                    .border_color(hsla(c.line))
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
                                        .max_h(px(width))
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
                    .children(footer),
            )
            .child(usage_link)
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

    fn hover_globe(&mut self, hot: Option<usize>, cx: &mut Context<Self>) {
        if self.sidebar_state.globe_hot != hot {
            self.sidebar_state.globe_hot = hot;
            cx.notify();
        }
    }

    /// Opens the Memory tab, in the graph's region `land` when a land was clicked.
    fn open_vault(&mut self, land: Option<usize>, cx: &mut Context<Self>) {
        self.tab = super::Tab::Memory;
        self.read_memory(cx);
        if self.memory.preview == VaultPreview::Graph {
            self.open_preview_graph(land);
        }
        cx.notify();
    }

    /// The 24px of bars on the selected room while it runs. Each bar grows and shrinks a little
    /// after the one before it, only where repeating animations may run.
    fn room_wave(&self, color: Color) -> impl IntoElement {
        let period = WAVE_PERIOD.as_secs_f32();
        let frame = self.motion_frame.clone();
        let moving = super::motion::pulsing();
        let color = hsla(color);
        canvas(
            |_, window, cx| {
                let start = window.use_keyed_state("room-wave", cx, |_, _| Instant::now());
                *start.read(cx)
            },
            move |bounds, start, window, _| {
                if !bounds.intersects(&window.content_mask().bounds) {
                    return;
                }
                let now = Instant::now();
                let elapsed = now.duration_since(start).as_secs_f32();
                for bar in 0..8 {
                    let i = bar as f32;
                    let shape = (i * 1.74 + 1.0).sin() * (i * 0.28 + 1.0).cos();
                    let mut tall = 3.0 + 14.0 * shape.abs();
                    if moving {
                        // There and back: low for a quarter, full from seven tenths on.
                        let cycle = ((elapsed + i * 0.17) / period) % 2.0;
                        let t = if cycle < 1.0 { cycle } else { 2.0 - cycle };
                        let rise = ((t - 0.25) / 0.45).clamp(0.0, 1.0);
                        tall *= 0.45 + 0.55 * ease_in_out(rise);
                    }
                    window.paint_quad(
                        fill(
                            gpui::Bounds {
                                origin: bounds.origin + point(px(i * 3.0), px(10.0 - tall / 2.0)),
                                size: size(px(1.65), px(tall)),
                            },
                            color,
                        )
                        .corner_radii(px(0.8)),
                    );
                }
                if moving && window.is_visible() {
                    frame.painted(now + MOTION_FRAME);
                }
            },
        )
        .w(px(24.))
        .h(px(20.))
        .flex_none()
    }

    fn room_rows(
        &mut self,
        range: Range<usize>,
        visible: &[usize],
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
                let usage = self
                    .sidebar_state
                    .usage
                    .get(&row.path)
                    .filter(|_| row.exists);
                let (count, external) = row_notes(row.note(lead));
                // The row is one line: what it leaves out is in its hover tooltip.
                let title: SharedString =
                    room_tooltip(&row.path, external.as_deref(), usage.map(AsRef::as_ref)).into();
                let path = row.path.clone();
                let dot = div().rounded_full().flex_none().map(|el| {
                    if running {
                        el.size(px(6.)).bg(hsla(c.good))
                    } else {
                        el.size(px(7.)).border(px(1.4)).border_color(hsla(c.faint))
                    }
                });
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
                let mark_height = ROOM_ROW * 0.51;
                let element = div()
                    .id(ElementId::NamedInteger("room".into(), ix as u64))
                    .relative()
                    // A list item is only as wide as its content unless it says otherwise.
                    .w_full()
                    .h(px(ROOM_ROW))
                    .flex()
                    .flex_col()
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .text_color(hsla(if is_selected { c.ink } else { c.muted }))
                    .when(is_selected, |el| el.font_weight(FontWeight(550.)))
                    .when(!row.exists, |el| el.opacity(theme.opacity.missing))
                    .when(!is_selected, |el| pressable(el, &theme, theme.radii.row))
                    .tooltip(tip(title, theme.clone(), self.fonts.mono.clone()))
                    .child(
                        div()
                            .h(px(ROOM_ROW))
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(11.))
                            .px(px(11.))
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
                            })
                            .when(is_selected && running, |el| {
                                el.child(self.room_wave(c.highlight))
                            }),
                    )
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
                // The selected row: the accent wash and the marker at its left edge grow in.
                let wash = c.wash;
                let accent = c.accent_2;
                let top = (ROOM_ROW - mark_height) / 2.;
                if !animate_selection {
                    return element
                        .bg(hsla(wash))
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(top))
                                .w(px(3.))
                                .h(px(mark_height))
                                .rounded(px(5.))
                                .bg(hsla(accent)),
                        )
                        .into_any_element();
                }
                element
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(top))
                            .w(px(3.))
                            .h(px(mark_height))
                            .rounded(px(5.))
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
                        move |el, t| el.bg(hsla(wash.alpha(wash.a * t))),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

/// Splits a row's note into what the row shows and what only its tooltip says: a leader
/// running elsewhere leaves just the working count on the row.
fn row_notes(note: Option<String>) -> (Option<String>, Option<String>) {
    let Some(shown) = note
        .as_deref()
        .and_then(|note| note.strip_prefix("leader elsewhere"))
        .map(|rest| rest.strip_prefix(" · ").map(str::to_owned))
    else {
        return (note, None);
    };
    (shown, note)
}

/// A room row's tooltip: the folder, then the external leader and the token totals, if any.
fn room_tooltip(path: &Path, external: Option<&str>, usage: Option<&str>) -> String {
    let path = path.display().to_string();
    [Some(path.as_str()), external, usage]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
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
        match missing {
            1 => t("sidebar.missing_hidden_one", "1 missing folder").to_owned(),
            _ => t("sidebar.missing_hidden", "{missing} missing folders")
                .replace("{missing}", &missing.to_string()),
        }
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

    pub fn usage() -> &'static str {
        t("sidebar.usage", "Usage")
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

    #[test]
    fn a_leader_elsewhere_moves_from_the_row_to_its_tooltip() {
        let note = |text: &str| Some(text.to_owned());
        assert_eq!(
            row_notes(note("leader elsewhere")),
            (None, note("leader elsewhere"))
        );
        assert_eq!(
            row_notes(note("leader elsewhere · 2 working")),
            (note("2 working"), note("leader elsewhere · 2 working"))
        );
        assert_eq!(row_notes(note("leader")), (note("leader"), None));
        assert_eq!(row_notes(None), (None, None));
    }

    #[test]
    fn a_room_tooltip_keeps_the_external_leader_and_the_totals() {
        let path = Path::new("/rooms/a");
        assert_eq!(room_tooltip(path, None, None), "/rooms/a");
        assert_eq!(
            room_tooltip(path, Some("leader elsewhere"), Some("24h 1.2M · total 48M")),
            "/rooms/a\nleader elsewhere\n24h 1.2M · total 48M"
        );
    }

    #[test]
    fn the_missing_folders_line_is_short_in_singular_and_plural() {
        assert_eq!(text::missing_hidden(1), "1 missing folder");
        assert_eq!(text::missing_hidden(99), "99 missing folders");
    }

    #[test]
    fn sidebar_shares_follow_the_mockups_height_tiers() {
        assert_eq!(sidebar_shares(780.0), (0.36, 0.20));
        assert_eq!(sidebar_shares(781.0), (0.35, 0.22));
        assert_eq!(sidebar_shares(900.0), (0.35, 0.22));
        assert_eq!(sidebar_shares(949.0), (0.35, 0.22));
        assert_eq!(sidebar_shares(950.0), (0.34, 0.24));
    }
}
