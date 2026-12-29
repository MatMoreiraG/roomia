//! The Leader tab: the dotted canvas with the operations cards around the leader region. The
//! region holds the open rooms: each shows its leader terminal or the room's state and Start
//! control (`terminal.rs`).

use std::{
    cell::Cell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, AnyElement, BoxShadow, Context, Div, DragMoveEvent, ElementId,
    FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton, ParentElement, Pixels, Render,
    SharedString, Styled, WeakEntity, Window, canvas, deferred, div, ease_in_out, fill, point,
    prelude::*, pulsating_between, px, relative, size,
};

mod chat_preview;

use roomia_core::{cost_summary::tokens, leader_usage::TokenTotals, models::display_name};

use super::{
    MOTION_FRAME, RoomiaApp, Tab, marquee, motion, terminal,
    widgets::{
        Icon, agent_icon as draw_agent_icon, button, card, card_head, chair_glyph, hsla, icon,
        note, pill, strip_card, tint_dot, wrapped_tip,
    },
};
use crate::{
    state::{
        Details, DetailsChange,
        agent_icon::{self, ChairGlyph},
        chair_dock::ChairDock,
        chair_x,
        dropdown::{MenuRow, TopCard, merge_rows},
        icon_style,
        job_read::JobCommand,
        jobs::{clip_words, duration, plain, state_colors},
        leader::{self, SwitchEvent, SwitchPhase},
        leader_status::{LeaderStatus, Level, Usage},
        merge::{DiffKind, diff_spans},
        panes::{self, Layout, Split},
        plan_label,
        room::{
            Chair, JobLine, JobState, Leader, RoomDetails, chair_job_text, clock, without_checkout,
        },
        settings::ms,
    },
    theme::{Color, Theme},
};

mod chairs;
/// The raised chairs dock: the leader as a strip on top, the rail of chairs on the left and the
/// chosen chair's conversation beside it. The conversation is the chair chat of `views::chat`;
/// the dock's size and keys are in `state::chair_dock`.
mod dock {
    use super::*;
    use crate::state::chair_dock::{self, DockKey, Seat};

    /// Share of the dock's width the rail takes.
    const RAIL_SHARE: f32 = 0.2;

    /// Dragging the grip on the dock's top edge.
    #[derive(Clone)]
    pub(super) struct DockDrag;

    impl Render for DockDrag {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    impl RoomiaApp {
        /// The room and job the dock shows, `None` while it is lowered.
        pub(super) fn raised_chair(&self) -> Option<(PathBuf, String)> {
            self.docked_chat()
                .map(|(room, job_id)| (room.to_owned(), job_id.to_owned()))
        }

        /// The occupied chairs of `room`, in chair order.
        fn seats(&self, room: &Path) -> Vec<Seat> {
            let Some(Details::Ready(details)) = self.pane_details(room) else {
                return Vec::new();
            };
            details
                .chairs
                .iter()
                .filter_map(|chair| chair.job.as_ref())
                .map(|job| Seat {
                    room: room.to_owned(),
                    job_id: job.id.clone(),
                })
                .collect()
        }

        fn open_seat(&mut self, seat: Seat, cx: &mut Context<Self>) {
            self.center.dock.remember(&seat.room, &seat.job_id);
            self.open_chat(seat.room, seat.job_id, Tab::Leader, cx);
        }

        pub(super) fn raise_focused_dock(&mut self, cx: &mut Context<Self>) {
            if let Some(room) = self.focused_pane_room() {
                self.raise_dock(&room, cx);
            }
        }

        /// Raises the dock on the last conversation of `room`, or its first chair. Nothing happens
        /// while no chair is occupied.
        fn raise_dock(&mut self, room: &Path, cx: &mut Context<Self>) {
            let seats = self.seats(room);
            if let Some(seat) = self.center.dock.pick(&seats).cloned() {
                self.open_seat(seat, cx);
            }
        }

        /// The keys of the dock on the Leader tab. Returns whether it took the key. Lowered, it only
        /// listens while no terminal or text field has the keyboard.
        pub(super) fn dock_shortcut(
            &mut self,
            event: &KeyDownEvent,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> bool {
            let raised = self.raised_chair();
            let modifiers = event.keystroke.modifiers;
            let plain =
                !(modifiers.control || modifiers.alt || modifiers.platform || modifiers.shift);
            let key = event.keystroke.key.as_str();
            if raised.is_none() && !self.center.focus.is_focused(window) {
                return false;
            }
            if raised.is_some() && key == "escape" {
                self.chat_key(event, cx);
                return true;
            }
            let action = chair_dock::dock_key(key, raised.is_some())
                .filter(|_| plain && !self.chat_modal_open());
            let Some(action) = action else {
                return false;
            };
            match (action, raised) {
                (DockKey::Raise, _) => {
                    self.raise_focused_dock(cx);
                }
                (DockKey::Lower, _) => self.close_chat(cx),
                (DockKey::Previous | DockKey::Next, Some((room, job_id))) => {
                    let seats = self.seats(&room);
                    let forward = action == DockKey::Next;
                    if let Some(seat) = chair_dock::step(&seats, (&room, &job_id), forward).cloned()
                    {
                        self.open_seat(seat, cx);
                    }
                }
                (DockKey::Previous | DockKey::Next, None) => return false,
            }
            cx.stop_propagation();
            true
        }

        fn focused_pane_room(&self) -> Option<PathBuf> {
            self.center
                .layout
                .as_ref()
                .and_then(|layout| layout.panes.get(layout.focused))
                .map(|pane| pane.room.clone())
        }

        /// The handle on the top edge of the chairs, lowered or raised: a click raises or lowers,
        /// a drag sizes the dock.
        fn dock_grip(&self, room: &Path, raised: bool, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = &self.theme;
            let s = &theme.sizes;
            let room = room.to_owned();
            div()
                .id("chair-dock-grip")
                .absolute()
                .top_0()
                .left(relative(0.5))
                .ml(px(-32.0))
                .w(px(64.0))
                .h(px(s.pad_small))
                .flex()
                .items_center()
                .justify_center()
                .cursor_row_resize()
                .child(
                    div()
                        .w(px(46.0))
                        .h(px(s.tiny))
                        .rounded_full()
                        .bg(hsla(theme.colors.line)),
                )
                .on_drag(DockDrag, |_, _, _, cx| cx.new(|_| DockDrag))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if raised {
                        this.close_chat(cx);
                    } else {
                        this.raise_dock(&room, cx);
                    }
                }))
        }

        /// The button at the end of the chairs' head that raises or lowers the dock.
        fn dock_toggle(
            &self,
            room: &Path,
            raised: bool,
            cx: &mut Context<Self>,
        ) -> impl IntoElement {
            let theme = &self.theme;
            let s = &theme.sizes;
            let room = room.to_owned();
            div()
                .id("chair-dock-toggle")
                .flex_none()
                .px(px(s.pad_small))
                .rounded(px(theme.radii.button))
                .cursor_pointer()
                .text_color(hsla(theme.colors.muted))
                .hover(|style| style.bg(hsla(theme.colors.hover)))
                .tooltip(wrapped_tip(
                    if raised {
                        words::collapse_chairs()
                    } else {
                        words::open_chairs()
                    }
                    .into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
                .child(if raised { "▾" } else { "▴" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if raised {
                        this.close_chat(cx);
                    } else {
                        this.raise_dock(&room, cx);
                    }
                }))
        }

        /// The lowered chairs card, with the grip and the raise button once a chair is occupied.
        pub(super) fn lowered_chairs(&self, room: Option<&Path>, cx: &mut Context<Self>) -> Div {
            let room_to_raise = room.filter(|room| !self.seats(room).is_empty());
            let toggle =
                room_to_raise.map(|room| self.dock_toggle(room, false, cx).into_any_element());
            div()
                .relative()
                .flex_none()
                .flex()
                .flex_col()
                .child(self.chairs_strip(room, toggle, cx))
                .children(room_to_raise.map(|room| self.dock_grip(room, false, cx)))
        }

        /// The leader while a chair is raised: its head only. The terminal or chat under it is not
        /// drawn, and keeps its size and state. A click lowers the chairs.
        fn leader_strip(&self, room: &Path, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = &self.theme;
            let c = &theme.colors;
            let s = &theme.sizes;
            let details = self.pane_details(room);
            let tint = self.pane_tint(Some(room), details);
            let account = self
                .leaders
                .get(room)
                .map(|pane| (pane.launch.account.clone(), pane.live()));
            let running = account.as_ref().is_some_and(|(_, live)| *live);
            div()
                .id("leader-strip")
                .h(px(s.pane_head_height))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(s.icon_gap))
                .px(px(s.pad))
                .rounded(px(theme.radii.pane))
                .border_1()
                .border_color(hsla(tint.alpha(theme.card.pane_border)))
                .bg(hsla(c.base))
                .text_size(px(s.text_small))
                .cursor_pointer()
                .hover(|style| style.bg(hsla(c.hover)))
                .on_click(cx.listener(|this, _, _, cx| this.close_chat(cx)))
                .child(tint_dot(theme, tint, running))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(s.text_label))
                        .child(self.room_name(room)),
                )
                .when_some(account, |el, (account, _)| {
                    el.child(div().text_color(hsla(c.muted)).child(account))
                })
                .child(div().flex_1())
                .child(
                    div()
                        .text_color(hsla(c.faint))
                        .child(words::expand_leader()),
                )
        }

        /// One chair of the rail.
        fn rail_entry(
            &self,
            id: String,
            glyph: (ChairGlyph, Color),
            name: String,
            title: String,
            current: bool,
        ) -> gpui::Stateful<Div> {
            let theme = &self.theme;
            let c = &theme.colors;
            let s = &theme.sizes;
            div()
                .id(SharedString::from(id))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .p(px(s.pad_small))
                .rounded(px(theme.radii.chair))
                .border_1()
                .border_color(hsla(if current { c.accent_2 } else { c.line_soft }))
                .bg(hsla(if current { c.hover } else { c.raised }))
                .cursor_pointer()
                .hover(|style| style.border_color(hsla(c.accent_2)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .min_w_0()
                        .child(chair_glyph(theme, glyph.0, s.icon_small, glyph.1))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(s.text_label))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(name),
                        ),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(title),
                )
        }

        /// The chairs as a list; chairs of other rooms that are busy follow, named by their room.
        fn rail(&self, room: &Path, job_id: &str, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = &self.theme;
            let s = &theme.sizes;
            let chairs = match self.pane_details(room) {
                Some(Details::Ready(details)) => details.chairs.as_slice(),
                _ => &[],
            };
            let own = chairs.iter().filter_map(|chair| {
                let job = chair.job.as_ref()?;
                let (glyph, color) =
                    agent_icon::chair_icon(Some(&job.program), Some(job.state), theme);
                let glyph = match glyph {
                    ChairGlyph::Free => glyph,
                    _ => ChairGlyph::Agent(icon_style::icon(theme, &job.agent, &job.program)),
                };
                let seat = Seat {
                    room: room.to_owned(),
                    job_id: job.id.clone(),
                };
                Some(
                    self.rail_entry(
                        format!("rail-{}", job.id),
                        (glyph, color),
                        job.agent.clone(),
                        job.title.clone(),
                        job.id == job_id,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.open_seat(seat.clone(), cx))),
                )
            });
            let own: Vec<_> = own.collect();
            let foreign: Vec<_> = self
                .center
                .busy_elsewhere
                .iter()
                .filter(|chair| chair.room != room)
                .map(|chair| {
                    let seat = Seat {
                        room: chair.room.clone(),
                        job_id: chair.job_id.clone(),
                    };
                    self.rail_entry(
                        format!("rail-foreign-{}-{}", chair.room.display(), chair.job_id),
                        agent_icon::chair_icon(None, None, theme),
                        chair.agent.clone(),
                        format!("{} #{}", self.room_name(&chair.room), chair.number),
                        false,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.open_seat(seat.clone(), cx)))
                })
                .collect();
            div()
                .id("chair-rail")
                .flex_none()
                .w(relative(RAIL_SHARE))
                .h_full()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(s.icon_gap))
                .p(px(s.pad_small))
                .border_r_1()
                .border_color(hsla(theme.colors.line_soft))
                .children(own)
                .children(foreign)
        }

        /// The raised state: the leader strip over the dock, which fills the rest until it is
        /// resized.
        pub(super) fn raised_dock(
            &self,
            room: &Path,
            job_id: &str,
            conversation: AnyElement,
            cx: &mut Context<Self>,
        ) -> [AnyElement; 2] {
            let theme = &self.theme;
            let c = &theme.colors;
            let s = &theme.sizes;
            let busy = match self.pane_details(room) {
                Some(Details::Ready(details)) => details.chairs_busy,
                _ => 0,
            };
            let share = self.center.dock.share();
            let leader = div()
                .flex()
                .flex_col()
                .min_h_0()
                .map(|el| match share {
                    Some(_) => el.flex_1(),
                    None => el.flex_none(),
                })
                .child(self.leader_strip(room, cx));
            let head = div()
                .relative()
                .flex_none()
                .h(px(s.card_head_height))
                .flex()
                .items_center()
                .gap(px(s.pad_small))
                .px(px(s.pad))
                .border_b_1()
                .border_color(hsla(c.line_soft))
                .child(
                    div()
                        .id("chair-dock-title")
                        .flex()
                        .gap(px(s.pad_small))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.close_chat(cx)))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(words::fact_chairs()),
                        )
                        .child(
                            div()
                                .text_color(hsla(c.faint))
                                .child(words::rail_working(busy)),
                        ),
                )
                .child(div().flex_1())
                .child(self.dock_toggle(room, true, cx))
                .child(self.dock_grip(room, true, cx));
            let dock = div()
                .flex()
                .flex_col()
                .min_h_0()
                .map(|el| match share {
                    Some(share) => el.flex_none().h(relative(share)),
                    None => el.flex_1(),
                })
                .rounded(px(theme.radii.region))
                .overflow_hidden()
                .border_1()
                .border_color(hsla(c.line_soft))
                .bg(hsla(c.base))
                .child(head)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .child(self.rail(room, job_id, cx))
                        .child(conversation),
                );
            [leader.into_any_element(), dock.into_any_element()]
        }

        /// The width the dock's conversation has in a center area `center` wide.
        pub(in crate::views) fn dock_conversation_width(&self, center: f32) -> f32 {
            let s = &self.theme.sizes;
            ((center - 2.0 * (s.gap + s.tiny)) * (1.0 - RAIL_SHARE)).max(0.0)
        }
    }
}
mod grid;
mod layout;
mod leader_switch;
mod pane;
mod room_body;
mod top_cards;
pub(super) use grid::RoomPaneDrag;
use pane::{PaneClosePrompt, pane_close_choices};
mod words;

pub(super) struct Center {
    layout: Option<Layout>,
    prefer_saved_focus: bool,
    layout_path: Option<PathBuf>,
    save: Arc<Mutex<LayoutSave>>,
    details: HashMap<PathBuf, Details>,
    busy_elsewhere: Vec<BusyChair>,
    focus: FocusHandle,
    divider_origin: Rc<Cell<Pixels>>,
    dock: ChairDock,
    room_drag_preview: Option<WeakEntity<RoomPaneDrag>>,
    close_prompt: Option<PaneClosePrompt>,
}

#[derive(Default)]
struct LayoutSave {
    pending: Option<Layout>,
    writing: bool,
}

#[derive(PartialEq, Eq)]
struct BusyChair {
    room: PathBuf,
    job_id: String,
    number: usize,
    agent: String,
}

impl Center {
    pub(super) fn new(prefer_saved_focus: bool, cx: &mut Context<RoomiaApp>) -> Self {
        let layout_path =
            roomia_core::quota::config_root().map(|config| config.join("layout.toml"));
        // Where older versions kept it.
        let old_path = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .map(|state| state.join("roomia/layout.toml"));
        Self {
            layout: layout_path
                .as_deref()
                .and_then(|path| panes::load_or_adopt(path, old_path.as_deref())),
            prefer_saved_focus,
            layout_path,
            save: Arc::default(),
            details: HashMap::new(),
            busy_elsewhere: Vec::new(),
            focus: cx.focus_handle(),
            divider_origin: Rc::new(Cell::new(px(0.0))),
            dock: ChairDock::default(),
            room_drag_preview: None,
            close_prompt: None,
        }
    }

    fn commit(&mut self, layout: Layout, cx: &gpui::App) -> bool {
        if self.layout.as_ref() == Some(&layout) {
            return false;
        }
        self.details
            .retain(|room, _| layout.panes.iter().any(|pane| &pane.room == room));
        if layout.panes.is_empty() {
            self.busy_elsewhere.clear();
        }
        if self.close_prompt.as_ref().is_some_and(|prompt| {
            layout.panes.len() < 2 || !layout.panes.iter().any(|pane| pane.room == prompt.room)
        }) {
            self.close_prompt = None;
        }
        self.save_layout(&layout, cx);
        self.layout = (!layout.panes.is_empty()).then_some(layout);
        true
    }

    fn save_layout(&self, layout: &Layout, cx: &gpui::App) {
        let Some(path) = self.layout_path.clone() else {
            return;
        };
        let mut save = self.save.lock().unwrap();
        save.pending = Some(layout.clone());
        if save.writing {
            return;
        }
        save.writing = true;
        drop(save);

        // Keep writes ordered and coalesce queued updates during a divider drag.
        let save = self.save.clone();
        cx.background_executor()
            .spawn(async move {
                loop {
                    let layout = {
                        let mut save = save.lock().unwrap();
                        let Some(layout) = save.pending.take() else {
                            save.writing = false;
                            break;
                        };
                        layout
                    };
                    if let Err(error) = panes::save(&path, &layout) {
                        eprintln!("could not save {}: {error}", path.display());
                    }
                }
            })
            .detach();
    }

    /// Whether the pane shows read details, which an unchanged room may keep.
    pub(super) fn has_details(&self, room: &Path) -> bool {
        matches!(self.details.get(room), Some(Details::Ready(_)))
    }

    /// The details last kept for a pane's room.
    pub(super) fn last_details(&self, room: &Path) -> Option<&Details> {
        self.details.get(room)
    }

    pub(super) fn set_details(
        &mut self,
        room: &Path,
        details: Result<RoomDetails, String>,
    ) -> DetailsChange {
        if !self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.panes.iter().any(|pane| pane.room == room))
        {
            return DetailsChange::None;
        }
        let details = Details::after_read(self.details.get(room), details);
        let change = self
            .details
            .get(room)
            .map_or(DetailsChange::Changed, |old| old.change_from(&details));
        if change == DetailsChange::None {
            return change;
        }
        self.details.insert(room.to_owned(), details);
        change
    }
}

impl RoomiaApp {
    /// `conversation` is the chair chat while the chairs are raised (`dock.rs`).
    pub(super) fn leader_view(
        &self,
        conversation: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let dot = hsla(theme.colors.canvas_dot);
        let (step, dot_size) = (s.canvas_step, s.canvas_dot);
        let grid = canvas(
            |_, _, _| (),
            move |bounds, _, window: &mut Window, _| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let mut y = step * 0.5;
                while y < h {
                    let mut x = step * 0.5;
                    while x < w {
                        window.paint_quad(
                            fill(
                                gpui::Bounds {
                                    origin: bounds.origin + point(px(x), px(y)),
                                    size: size(px(dot_size), px(dot_size)),
                                },
                                dot,
                            )
                            .corner_radii(px(dot_size * 0.5)),
                        );
                        x += step;
                    }
                    y += step;
                }
            },
        )
        .absolute()
        .size_full();

        // `layout.top_cards`: order and which are shown (`switch_leader` is the pane-head menu).
        let cards: Vec<TopCard> = theme
            .layout
            .top_cards
            .iter()
            .filter_map(|name| match name.as_str() {
                "merge_queue" => Some(TopCard::MergeQueue),
                _ => None,
            })
            .collect();
        let top = (!cards.is_empty()).then(|| {
            div()
                .h(px(s.top_strip_height()))
                .flex_none()
                .flex()
                .gap(px(s.gap))
                .children(cards.into_iter().map(|card| self.top_card(card, cx)))
        });
        let layout = self.center.layout.as_ref();
        let focused_room = layout
            .and_then(|layout| layout.panes.get(layout.focused))
            .map(|pane| pane.room.as_path());

        // The leader and the chairs, which the grip on the chairs sizes.
        let panes = div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(s.gap))
            .on_drag_move(cx.listener(
                move |this, event: &DragMoveEvent<dock::DockDrag>, _, cx| {
                    let changed = this.center.dock.drag_to(
                        f32::from(event.event.position.y),
                        f32::from(event.bounds.origin.y),
                        f32::from(event.bounds.size.height),
                    );
                    // Dragging lowered chairs up raises them.
                    if this.raised_chair().is_none() {
                        this.raise_focused_dock(cx);
                    }
                    if changed {
                        cx.notify();
                    }
                },
            ));
        let panes = match self.raised_chair().zip(conversation) {
            Some(((room, job_id), conversation)) => {
                panes.children(self.raised_dock(&room, &job_id, conversation, cx))
            }
            None => panes
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .p(px(s.pad_small + s.tiny))
                        .rounded(px(theme.radii.region))
                        .border_1()
                        .border_color(hsla(theme.colors.line_soft))
                        .bg(hsla(theme.colors.region))
                        .child(self.pane_grid(layout, cx)),
                )
                .child(self.lowered_chairs(focused_room, cx)),
        };

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .gap(px(s.gap))
            .pt(px(s.gap))
            .px(px(s.gap + s.tiny))
            .pb(px(s.bottom_edge()))
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .track_focus(&self.center.focus)
            .capture_key_down(cx.listener(Self::pane_shortcut))
            .child(grid)
            .children(
                layout
                    .filter(|layout| !layout.minimized.is_empty())
                    .map(|layout| self.minimized_tabs(layout, cx)),
            )
            .children(top)
            .child(panes)
    }
}
