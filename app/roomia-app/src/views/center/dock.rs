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
        let plain = !(modifiers.control || modifiers.alt || modifiers.platform || modifiers.shift);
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
                if let Some(seat) = chair_dock::step(&seats, (&room, &job_id), forward).cloned() {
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
    fn dock_toggle(&self, room: &Path, raised: bool, cx: &mut Context<Self>) -> impl IntoElement {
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
        let toggle = room_to_raise.map(|room| self.dock_toggle(room, false, cx).into_any_element());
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
            let (glyph, color) = agent_icon::chair_icon(Some(&job.program), Some(job.state), theme);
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
