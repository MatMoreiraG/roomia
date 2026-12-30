use gpui::{Bounds, linear_color_stop, linear_gradient};

use super::*;
use crate::state::chair_dock::{self, DockKey, Seat};
use crate::views::widgets::Effect;

/// The rail entries' arrival and nudge, and the Prism sweep, are over by then.
const RAIL_END_MS: f32 = 1200.0;
/// How long the Calm style's fade lasts.
const FADE_MS: f32 = 135.0;

#[derive(Clone, Copy)]
pub(super) struct Lift {
    at: Instant,
    opening: bool,
    /// The dock's height when it started.
    from: f32,
    style: Effect,
}

impl Lift {
    /// Calm only fades the dock: nothing moves and the divider stays dark.
    fn calm(self) -> bool {
        self.style == Effect::Calm
    }

    /// How long the rows move.
    fn ms(self) -> f32 {
        match self.style {
            Effect::Calm => FADE_MS,
            Effect::Orbit => 850.0,
            Effect::Prism => 780.0,
            _ => 720.0,
        }
    }

    fn curve(self) -> [f32; 4] {
        match self.style {
            Effect::Orbit => motion::ORBIT_LIFT,
            Effect::Prism => motion::PRISM_LIFT,
            _ => motion::LIFT,
        }
    }

    /// When the last of its parts (the glow, the chair cards) is at rest.
    fn end(self) -> f32 {
        if self.calm() {
            FADE_MS
        } else {
            self.ms() + 480.0
        }
    }

    /// The opacity of the dock under the Calm style.
    fn fade(self) -> f32 {
        0.66 + 0.34 * motion::eased(self.at, 0.0, FADE_MS, motion::EASE_OUT)
    }
}

/// The chair chosen in the rail changed, or the rail appeared (`from` is then `None`).
#[derive(Clone, Copy)]
struct Switch {
    at: Instant,
    from: Option<Bounds<Pixels>>,
    style: Effect,
}

impl Switch {
    fn cursor_ms(self) -> f32 {
        if self.style == Effect::Orbit {
            740.0
        } else {
            530.0
        }
    }

    fn curve(self) -> [f32; 4] {
        if self.style == Effect::Kinetic {
            motion::SPRING
        } else {
            motion::EASE_OUT
        }
    }
}

/// How a rail entry is drawn while the chosen chair changes.
struct RailPose {
    dx: f32,
    opacity: f32,
    /// The share of its height hidden at the top and at the bottom (Orbit's flip).
    cover: f32,
    /// The progress of the Prism sweep over it.
    sweep: Option<f32>,
}

#[derive(Clone, Copy)]
struct Hover {
    over: bool,
    at: Instant,
    from: f32,
}

impl Hover {
    fn value(self, ms: f32) -> f32 {
        let target = if self.over { 1.0 } else { 0.0 };
        // Hover is a CSS transition: the animation speed does not apply to it.
        let t = self.at.elapsed().as_secs_f32() * 1000.0 / ms;
        self.from + (target - self.from) * motion::bezier(motion::EASE, t)
    }
}

/// What the dock's transitions remember between frames. GPUI has no CSS transitions, so each
/// frame draws them from the time they started.
#[derive(Default)]
pub(super) struct DockMotion {
    /// Alive only while the Leader tab was drawn in the last frame: coming back to the tab
    /// must not play the lift.
    mounted: Option<WeakEntity<()>>,
    room: Option<PathBuf>,
    /// The job of the raised chair, `None` while the dock is lowered.
    job: Option<String>,
    lift: Option<Lift>,
    switch: Option<Switch>,
    hovers: HashMap<String, Hover>,
    /// Heights measured in the last frame, and the width of the rows.
    width: f32,
    area: f32,
    leader: f32,
    lowered: f32,
    dock: f32,
    /// Where each rail entry was painted, by job.
    rail: HashMap<String, Bounds<Pixels>>,
    /// The width of the chair tiles' grid and the window's height in the last frame; zero
    /// before the first one.
    pub(super) chairs_width: f32,
    pub(super) chairs_window_height: f32,
}

impl DockMotion {
    /// Called once a frame with what the Leader tab is about to show.
    fn track(&mut self, room: Option<&Path>, job: Option<&str>, moving: bool) {
        let mounted = self
            .mounted
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some();
        let same_room = self.room.as_deref() == room;
        // Cards that leave the tree never report that the pointer left them.
        if !mounted || !same_room || self.job.is_some() != job.is_some() {
            self.hovers.clear();
        }
        if !mounted || !same_room || !moving {
            self.lift = None;
            self.switch = None;
        } else if self.job.as_deref() != job {
            let opening = job.is_some();
            let lift = motion::cue("lift");
            let picker = motion::cue("picker");
            let switch = |from| {
                (picker != Effect::Off).then(|| Switch {
                    at: Instant::now(),
                    from,
                    style: picker,
                })
            };
            if opening != self.job.is_some() {
                let from = if opening { self.lowered } else { self.dock };
                // Without a measured height there is nothing to move from, or back to.
                let measured = from > 0.0 && self.lowered > 0.0;
                self.lift = (measured && lift != Effect::Off).then(|| Lift {
                    at: Instant::now(),
                    opening,
                    from,
                    style: lift,
                });
                self.switch = if opening { switch(None) } else { None };
            } else {
                let from = self.job.as_ref().and_then(|job| self.rail.get(job));
                self.switch = switch(from.copied());
            }
        }
        self.lift = self.lift.filter(|lift| motion::since(lift.at) < lift.end());
        self.switch = self
            .switch
            .filter(|switch| motion::since(switch.at) < RAIL_END_MS);
        self.room = room.map(Path::to_owned);
        self.job = job.map(str::to_owned);
    }

    /// The hover progress of `key` and whether it is still moving; without `ms` it jumps.
    pub(super) fn hover(&self, key: &str, ms: Option<f32>) -> (f32, bool) {
        let Some(hover) = self.hovers.get(key) else {
            return (0.0, false);
        };
        match ms {
            Some(ms) => (
                hover.value(ms),
                hover.at.elapsed().as_secs_f32() * 1000.0 < ms,
            ),
            None => (if hover.over { 1.0 } else { 0.0 }, false),
        }
    }

    pub(super) fn set_hover(&mut self, key: &str, over: bool, ms: f32) {
        let from = self.hovers.get(key).map_or(0.0, |hover| hover.value(ms));
        self.hovers.insert(
            key.to_owned(),
            Hover {
                over,
                at: Instant::now(),
                from,
            },
        );
    }

    /// The progress of the card at `index` as it arrives in a lowering dock (1 at rest), and
    /// whether it is still on its way.
    pub(super) fn card_arrival(&self, index: usize) -> (f32, bool) {
        let Some(lift) = self.lift.filter(|lift| !lift.opening && !lift.calm()) else {
            return (1.0, false);
        };
        let delay = lift.ms() * 0.25 + index as f32 * 49.0;
        let arrival = motion::eased(lift.at, delay, 460.0, motion::SPRING);
        let arriving = motion::since(lift.at) < delay + 460.0;
        (arrival, arriving)
    }

    /// The pose of the rail entry at `index`, `distance` entries away from the chosen one.
    fn rail_pose(&self, index: usize, distance: usize) -> RailPose {
        let mut pose = RailPose {
            dx: 0.0,
            opacity: 1.0,
            cover: 0.0,
            sweep: None,
        };
        let Some(switch) = self.switch else {
            return pose;
        };
        let appearing = switch.from.is_none();
        let start = if appearing { 80.0 } else { 0.0 };
        if switch.style == Effect::Calm {
            if distance == 0 {
                let t = motion::eased(switch.at, 0.0, FADE_MS, motion::EASE_OUT);
                pose.opacity = 0.66 + 0.34 * t;
            }
            return pose;
        }
        // Prism's light runs over the chosen entry.
        if switch.style == Effect::Prism && distance == 0 {
            let t = (motion::since(switch.at) - start) / 600.0;
            pose.sweep = (0.0..1.0).contains(&t).then_some(t);
        }
        let delay = start + index as f32 * 57.0;
        let ms = switch.cursor_ms() * 0.85;
        if switch.style == Effect::Orbit {
            // A flip about the middle: the entry's height grows from its centre.
            let t = motion::eased(switch.at, delay, ms, switch.curve());
            pose.cover = (0.5 * (1.0 - (89_f32.to_radians() * (1.0 - t)).cos())).max(0.0);
            pose.opacity = t.clamp(0.0, 1.0);
        } else if appearing {
            let t = motion::eased(switch.at, delay, ms, switch.curve());
            pose.dx = (-24.0 - index as f32 * 11.0) * (1.0 - t);
            pose.opacity = t.clamp(0.0, 1.0);
        } else {
            let delay = distance as f32 * 72.0;
            let t = motion::eased(switch.at, delay, 320.0, motion::EASE_OUT);
            pose.dx = motion::keyframes(&[(0.0, 0.0), (0.5, 10.0), (1.0, 0.0)], t);
        }
        pose
    }
}

/// The mockup's `random(seed)`.
fn random(seed: usize) -> f32 {
    let n = ((seed as f64 + 4.0) * 43.12).sin() * 15236.24;
    (n - n.floor()) as f32
}

/// The rainbow bar and its light rays along the dock's top edge at `top`.
fn paint_divider(window: &mut Window, theme: &Theme, lift: Lift, area: Bounds<Pixels>, top: f32) {
    let c = &theme.colors;
    let elapsed = motion::since(lift.at);
    let (ms, glow_ms) = (lift.ms(), lift.ms() + 170.0);
    if lift.calm() || elapsed >= glow_ms {
        return;
    }
    let t = motion::eased(lift.at, 0.0, glow_ms, motion::EASE_OUT);
    let stretch = motion::keyframes(&[(0.0, 0.02), (0.3, 1.0), (1.0, 0.2)], t);
    let fade = motion::keyframes(&[(0.0, 0.0), (0.3, 1.0), (0.68, 0.85), (1.0, 0.0)], t);
    let width = f32::from(area.size.width);
    let middle = f32::from(area.origin.x) + width * 0.5;
    let y = f32::from(area.origin.y) + top - 1.0;
    let rect = |x: f32, y: f32, w: f32, h: f32| Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    };
    let left = middle - width * stretch * 0.5;
    if motion::glow() {
        window.paint_drop_shadows(
            rect(left, y, width * stretch, 2.0),
            gpui::Corners::default(),
            // GPUI takes the Gaussian's sigma, half of the CSS blur radius.
            &[BoxShadow::new(px(0.), px(0.), hsla(c.accent_2.fade(fade))).blur_radius(px(5.0))],
        );
    }
    let (purple, cyan) = (motion::purple(c), motion::cyan(c));
    let stops = [
        purple.fade(0.0),
        purple,
        cyan,
        c.accent_3,
        c.accent_2,
        c.accent_2.fade(0.0),
    ];
    let segment = width * stretch / (stops.len() - 1) as f32;
    for (index, pair) in stops.windows(2).enumerate() {
        window.paint_quad(fill(
            rect(left + segment * index as f32, y, segment, 2.0),
            linear_gradient(
                90.0,
                linear_color_stop(hsla(pair[0].fade(fade)), 0.0),
                linear_color_stop(hsla(pair[1].fade(fade)), 1.0),
            ),
        ));
    }
    // The rays go down as the dock rises and up as it lowers.
    let direction = if lift.opening { 1.0 } else { -1.0 };
    let rays = if lift.style == Effect::Prism { 38 } else { 19 };
    for index in 0..rays {
        let delay = ms * 0.38 * random(index + 4);
        let (start, end) = (delay, delay + ms * 0.6);
        if elapsed < start || elapsed >= end {
            continue;
        }
        let t = motion::eased(lift.at, delay, ms * 0.6, motion::EASE_OUT);
        let scale = motion::keyframes(&[(0.0, 0.0), (0.45, 1.0), (1.0, 0.05)], t);
        let shift = motion::keyframes(&[(0.0, 0.0), (0.45, 0.0), (1.0, 40.0)], t) * direction;
        let opacity = motion::keyframes(&[(0.0, 0.0), (0.45, 0.65), (1.0, 0.0)], t) * fade;
        let length = (18.0 + random(index) * 78.0) * scale;
        let x = (index * 37 % 100) as f32 / 100.0 * width + 0.75 - width * 0.5;
        let color = if index % 3 == 2 { purple } else { cyan };
        let (ray_top, angle) = if lift.opening {
            (y + shift, 180.0)
        } else {
            (y + shift - length, 0.0)
        };
        window.paint_quad(fill(
            rect(
                middle + (x - 0.75) * stretch,
                ray_top,
                1.5 * stretch,
                length,
            ),
            linear_gradient(
                angle,
                linear_color_stop(hsla(color.fade(opacity)), 0.0),
                linear_color_stop(hsla(color.fade(0.0)), 1.0),
            ),
        ));
    }
}

/// Writes the size of its parent into the dock's motion state.
fn measure(
    state: Rc<RefCell<DockMotion>>,
    store: impl Fn(&mut DockMotion, f32, f32) + 'static,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, _, _| {
            let size = bounds.size;
            store(
                &mut state.borrow_mut(),
                f32::from(size.height),
                f32::from(size.width),
            )
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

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
        // Letters and arrows typed in the reply composer are its own.
        if self.chair_composer_focused(window, cx) {
            return false;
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
        let room = room.to_owned();
        div()
            .id("chair-dock-grip")
            .group("dock-grip")
            .absolute()
            .top(px(-8.0))
            .left(relative(0.5))
            .ml(px(-32.0))
            .w(px(64.0))
            .h(px(15.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_row_resize()
            .child(
                div()
                    .w(px(46.0))
                    .h(px(4.0))
                    .rounded(px(4.0))
                    .bg(hsla(theme.colors.text.alpha(0.21)))
                    .group_hover("dock-grip", |style| style.bg(hsla(theme.colors.accent_2))),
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
            // The mockup's `.raised button.current`: a wash behind the chair and ink for its name.
            .bg(hsla(if current { c.wash } else { c.raised }))
            .cursor_pointer()
            // One call: GPUI refuses a second hover style on the same element.
            .hover(|style| {
                let style = style.border_color(hsla(c.accent_2));
                if current {
                    style
                } else {
                    style.bg(hsla(c.quiet))
                }
            })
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
                            .when(current, |el| el.text_color(hsla(self.ink())))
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
            Some((
                self.rail_entry(
                    format!("rail-{}", job.id),
                    (glyph, color),
                    job.agent.clone(),
                    job.title.clone(),
                    job.id == job_id,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.open_seat(seat.clone(), cx))),
                job.id.clone(),
            ))
        });
        let mut entries: Vec<_> = own.collect();
        entries.extend(
            self.center
                .busy_elsewhere
                .iter()
                .filter(|chair| chair.room != room)
                .map(|chair| {
                    let seat = Seat {
                        room: chair.room.clone(),
                        job_id: chair.job_id.clone(),
                    };
                    let entry = self
                        .rail_entry(
                            format!("rail-foreign-{}-{}", chair.room.display(), chair.job_id),
                            agent_icon::chair_icon(None, None, theme),
                            chair.agent.clone(),
                            format!("{} #{}", self.room_name(&chair.room), chair.number),
                            false,
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.open_seat(seat.clone(), cx)),
                        );
                    (entry, chair.job_id.clone())
                }),
        );
        let chosen = entries
            .iter()
            .position(|(_, job)| job == job_id)
            .unwrap_or(0);
        let state = &self.center.motion;
        let switching = state.borrow().switch.is_some();
        let paper = hsla(theme.colors.base);
        let entries = entries
            .into_iter()
            .enumerate()
            .map(|(index, (entry, job))| {
                let pose = state.borrow().rail_pose(index, index.abs_diff(chosen));
                let dx = pose.dx;
                let mask = |cover: f32| {
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .h(relative(cover))
                        .bg(paper)
                };
                let state = state.clone();
                // Records where the entry rests, for the cursor that slides between them.
                let record = canvas(
                    |_, _, _| (),
                    move |mut bounds: Bounds<Pixels>, _, _, _| {
                        bounds.origin.x -= px(dx);
                        state.borrow_mut().rail.insert(job.clone(), bounds);
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full();
                entry
                    .relative()
                    .left(px(dx))
                    .opacity(pose.opacity)
                    .child(record)
                    .when(pose.cover > 0.0, |el| {
                        el.child(mask(pose.cover).top_0())
                            .child(mask(pose.cover).bottom_0())
                    })
                    .when_some(pose.sweep, |el, t| {
                        el.child(crate::views::jobs::sweep(theme, t))
                    })
            });
        let entries: Vec<_> = entries.collect();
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
            .children(entries)
            .when(switching, |el| el.child(motion::frames()))
    }

    /// The outline that slides from the chair chosen before to the one chosen now.
    fn rail_cursor(&self, job_id: &str) -> impl IntoElement {
        let state = self.center.motion.clone();
        let job = job_id.to_owned();
        let cyan = motion::cyan(&self.theme.colors);
        // The mockup's `--wash`.
        let wash = self.theme.colors.accent_2.alpha(0.13);
        let radius = self.theme.radii.chair;
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                let state = state.borrow();
                let Some((switch, from)) =
                    state.switch.and_then(|switch| Some((switch, switch.from?)))
                else {
                    return;
                };
                let Some(&to) = state.rail.get(&job) else {
                    return;
                };
                let ms = switch.cursor_ms();
                if switch.style == Effect::Calm || motion::since(switch.at) >= ms {
                    return;
                }
                let left = 1.0 - motion::eased(switch.at, 0.0, ms, switch.curve());
                let bounds = Bounds {
                    origin: to.origin
                        + point(
                            (from.origin.x - to.origin.x) * left,
                            (from.origin.y - to.origin.y) * left,
                        ),
                    size: to.size,
                };
                let corners = gpui::Corners::all(px(radius));
                if motion::glow() {
                    window.paint_inset_shadows(
                        bounds,
                        corners,
                        &[BoxShadow::new(px(0.), px(0.), hsla(wash))
                            .blur_radius(px(7.5))
                            .inset()],
                    );
                }
                window.paint_quad(
                    gpui::outline(bounds, hsla(cyan), gpui::BorderStyle::Solid)
                        .corner_radii(px(radius)),
                );
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    /// The raised state: the leader strip over the dock, which fills the rest until it is
    /// resized. While it rises, the dock's height is the transition's.
    fn raised_dock(
        &self,
        room: &Path,
        job_id: &str,
        conversation: AnyElement,
        lift: Option<Lift>,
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
        let fade = lift.filter(|lift| lift.calm()).map(Lift::fade);
        let lift = lift.filter(|lift| !lift.calm());
        let height = lift.map(|lift| {
            let area = self.center.motion.borrow().area;
            let to = share.map_or(area - s.pane_head_height - s.gap, |share| area * share);
            let t = motion::eased(lift.at, 0.0, lift.ms(), lift.curve());
            lift.from + (to - lift.from) * t
        });
        // The strip arrives from below at 92% of its size.
        let (arrival, arriving) = lift.map_or((1.0, false), |lift| {
            let delay = lift.ms() * 0.6;
            (
                motion::eased(lift.at, delay, 320.0, motion::EASE_OUT),
                motion::since(lift.at) < delay + 320.0,
            )
        });
        let scale = 0.92 + 0.08 * arrival;
        let leader = div()
            .flex()
            .flex_col()
            .min_h_0()
            .map(|el| match (height, share) {
                (None, None) => el.flex_none(),
                _ => el.flex_1(),
            })
            .child(
                div()
                    .relative()
                    .top(px(19.0 * (1.0 - arrival)))
                    .mx_auto()
                    .w(relative(scale))
                    .flex_none()
                    .opacity(arrival)
                    .child(self.leader_strip(room, cx))
                    .when(arriving, |el| el.child(motion::frames())),
            );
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
            .child(self.dock_toggle(room, true, cx));
        let dock = div()
            .flex()
            .flex_col()
            .min_h_0()
            .map(|el| match (height, share) {
                (Some(height), _) => el.flex_none().h(px(height.max(0.0))),
                (None, _) => el.flex_1(),
            })
            .relative()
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
                    .relative()
                    .flex()
                    .child(self.rail(room, job_id, cx))
                    .child(conversation)
                    .child(self.rail_cursor(job_id)),
            )
            .child(measure(self.center.motion.clone(), |state, height, _| {
                state.dock = height
            }));
        // The grip sits over the top edge, outside what the dock clips.
        let dock = div()
            .flex()
            .flex_col()
            .min_h_0()
            .relative()
            .when_some(fade, |el, fade| el.opacity(fade))
            .map(|el| match (height, share) {
                (None, None) => el.flex_1(),
                _ => el.flex_none(),
            })
            .when_some(share.filter(|_| height.is_none()), |el, share| {
                el.h(relative(share))
            })
            .child(dock)
            .child(self.dock_grip(room, true, cx));
        [leader.into_any_element(), dock.into_any_element()]
    }

    /// The leader and the chairs below the top cards: lowered, raised, or on the way between.
    pub(super) fn dock_panes(
        &self,
        layout: Option<&Layout>,
        focused_room: Option<&Path>,
        conversation: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let raised = self.raised_chair().zip(conversation);
        let lift = {
            let mut state = self.center.motion.borrow_mut();
            let room = raised
                .as_ref()
                .map(|((room, _), _)| room.as_path())
                .or(focused_room);
            let job = raised.as_ref().map(|((_, job_id), _)| job_id.as_str());
            state.track(room, job, motion::moving());
            state.lift
        };
        let state = self.center.motion.clone();
        let mounted = canvas(
            move |_, window, cx| {
                let token = window.use_keyed_state("dock-mounted", cx, |_, _| ());
                state.borrow_mut().mounted = Some(token.downgrade());
            },
            |_, _, _, _| (),
        )
        .absolute()
        .size_full();
        let area = measure(self.center.motion.clone(), |state, height, width| {
            state.area = height;
            state.width = width;
        });
        let mut panes = vec![mounted.into_any_element(), area.into_any_element()];
        match raised {
            Some(((room, job_id), conversation)) => {
                panes.extend(self.raised_dock(&room, &job_id, conversation, lift, cx));
                panes.extend(lift.and_then(|lift| self.leaving_leader(layout, lift, cx)));
            }
            None => panes.extend(self.lowered_dock(layout, focused_room, lift, cx)),
        }
        if let Some(lift) = lift {
            let theme = self.theme.clone();
            let state = self.center.motion.clone();
            panes.push(
                canvas(
                    |_, _, _| (),
                    move |bounds: Bounds<Pixels>, _, window, _| {
                        let top = f32::from(bounds.size.height) - state.borrow().dock;
                        paint_divider(window, &theme, lift, bounds, top);
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .into_any_element(),
            );
            panes.push(motion::frames().into_any_element());
        }
        panes
    }

    /// The leader's panes in their bounded region.
    fn leader_region(&self, layout: Option<&Layout>, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        div()
            .relative()
            .min_h_0()
            .flex()
            .p(px(s.pad_small + s.tiny))
            .rounded(px(theme.radii.region))
            .border_1()
            .border_color(hsla(theme.colors.line_soft))
            .bg(hsla(theme.colors.region))
            .child(self.pane_grid(layout, cx))
    }

    /// The leader on its way out of a rising dock while it fades. Kinetic moves it up by 36% and
    /// closes it to 32% of its height, Orbit tips it back, Prism closes it towards the top
    /// middle. It keeps its own size, so no terminal is resized.
    fn leaving_leader(
        &self,
        layout: Option<&Layout>,
        lift: Lift,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let ms = lift.ms() * 0.76;
        let (height, width) = {
            let state = self.center.motion.borrow();
            (state.leader, state.width)
        };
        if !lift.opening
            || lift.calm()
            || height <= 0.0
            || width <= 0.0
            || motion::since(lift.at) >= ms
        {
            return None;
        }
        let t = motion::eased(lift.at, 0.0, ms, lift.curve());
        let mut tipped = None;
        let (top, inset, shown) = match lift.style {
            Effect::Orbit => {
                // `perspective(950px) rotateX(-86deg) scale(.82)` about the top middle.
                let (sin, cos) = (-86.0 * t).to_radians().sin_cos();
                let k = 1.0 - 0.18 * t;
                let [half, bottom] =
                    motion::project(950.0, [k * width * 0.5, k * height * cos, k * height * sin]);
                tipped = Some((k * width * 0.5, half, bottom));
                (0.0, 0.0, bottom)
            }
            Effect::Prism => (0.0, 0.225 * width * t, height * (1.0 - 0.86 * t)),
            _ => (-0.36 * height * t, 0.0, height * (1.0 - 0.68 * t)),
        };
        let paper = self.theme.colors.base;
        Some(
            div()
                .absolute()
                .left(px(inset))
                .w(px((width - 2.0 * inset).max(0.0)))
                .top(px(top))
                .h(px(shown.max(0.0)))
                .overflow_hidden()
                .opacity((1.0 - t).clamp(0.0, 1.0))
                .child(
                    self.leader_region(layout, cx)
                        .left(px(-inset))
                        .h(px(height))
                        .w(px(width))
                        .flex_none(),
                )
                .when_some(tipped, |el, (upper, lower, bottom)| {
                    el.child(motion::cover(paper, move |w, _| {
                        let middle = w * 0.5;
                        vec![
                            [middle - upper, 0.0],
                            [middle + upper, 0.0],
                            [middle + lower, bottom],
                            [middle - lower, bottom],
                        ]
                    }))
                })
                .into_any_element(),
        )
    }

    /// The lowered state: the leader's region over the chairs card.
    fn lowered_dock(
        &self,
        layout: Option<&Layout>,
        focused_room: Option<&Path>,
        lift: Option<Lift>,
        cx: &mut Context<Self>,
    ) -> [AnyElement; 2] {
        let fade = lift.filter(|lift| lift.calm()).map(Lift::fade);
        let lift = lift.filter(|lift| !lift.calm());
        let (height, rest) = {
            let state = self.center.motion.borrow();
            let height = lift.map(|lift| {
                let t = motion::eased(lift.at, 0.0, lift.ms(), lift.curve());
                lift.from + (state.lowered - lift.from) * t
            });
            (height, state.leader)
        };
        // While the chairs lower, the leader is drawn at the size it will rest at, so its
        // terminal is resized once, and slides down into place (Orbit tips it up instead).
        let leader = match lift.filter(|_| rest > 0.0) {
            Some(lift) => {
                let t = motion::eased(lift.at, lift.ms() * 0.2, lift.ms() * 0.8, motion::EASE_OUT);
                let orbit = lift.style == Effect::Orbit;
                let dy = if orbit { 0.0 } else { -40.0 * (1.0 - t) };
                let paper = self.theme.colors.base;
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        self.leader_region(layout, cx)
                            .top(px(dy))
                            .h(px(rest))
                            .w_full()
                            .opacity(t.clamp(0.0, 1.0)),
                    )
                    // The shape of the CSS transform, about the top middle.
                    .child(motion::cover(paper, move |w, _| {
                        let middle = w * 0.5;
                        let (upper, lower, bottom) = if orbit {
                            let (sin, cos) = (58.0 * (1.0 - t)).to_radians().sin_cos();
                            let [lower, bottom] =
                                motion::project(900.0, [middle, rest * cos, rest * sin]);
                            (middle, lower, bottom)
                        } else {
                            let k = 0.89 + 0.11 * t;
                            (middle * k, middle * k, rest * k)
                        };
                        vec![
                            [middle - upper, dy],
                            [middle + upper, dy],
                            [middle + lower, dy + bottom],
                            [middle - lower, dy + bottom],
                        ]
                    }))
            }
            None => self
                .leader_region(layout, cx)
                .flex_1()
                .child(measure(self.center.motion.clone(), |state, height, _| {
                    state.leader = height
                })),
        };
        let resting = height.is_none();
        let chairs = div()
            .flex_none()
            .relative()
            .flex()
            .flex_col()
            .when_some(height, |el, height| {
                el.h(px(height.max(0.0))).overflow_hidden()
            })
            .when_some(fade, |el, fade| el.opacity(fade))
            .child(self.lowered_chairs(focused_room, cx))
            .child(measure(
                self.center.motion.clone(),
                move |state, height, _| {
                    state.dock = height;
                    if resting {
                        state.lowered = height;
                    }
                },
            ));
        let grip = focused_room
            .filter(|room| !self.seats(room).is_empty())
            .map(|room| self.dock_grip(room, false, cx));
        let chairs = div()
            .flex_none()
            .relative()
            .flex()
            .flex_col()
            .child(chairs)
            .children(grip);
        [leader.into_any_element(), chairs.into_any_element()]
    }

    /// The width the dock's conversation has in a center area `center` wide.
    pub(in crate::views) fn dock_conversation_width(&self, center: f32) -> f32 {
        let s = &self.theme.sizes;
        ((center - 2.0 * (s.gap + s.tiny)) * (1.0 - RAIL_SHARE)).max(0.0)
    }
}
