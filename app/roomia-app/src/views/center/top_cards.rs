use super::*;
use crate::{
    state::merge::QueueState,
    views::widgets::{Effect, MenuCard, menu_card, pressable},
};

/// The mockup's collapsed queue strip. A taller themed `top_card_height` wins.
const STRIP_HEIGHT: f32 = 44.0;
/// Left padding of a queue row; its dot sits inside it.
const ROW_INDENT: f32 = 26.0;
/// The height of a queue row's first line, as in the mockup.
const LEAD_LINE: f32 = 21.0;
/// Columns of a queue row over the themed menu columns: 185 and 68 at the default sizes.
const WHO_EXTRA: f32 = 15.0;
const STATE_TRIM: f32 = 4.0;
/// The state column when a label such as `landed outside` does not fit the usual one.
const WIDE_STATE_WIDTH: f32 = 96.0;

const PATH_DURATION_MS: f32 = 970.0;
const COUNT_DURATION_MS: f32 = 460.0;
const TURN_DURATION_MS: f32 = 640.0;
const SWEEP_DURATION_MS: f32 = 670.0;

fn show_path(window: &Window) -> bool {
    window.viewport_size().width > px(980.0)
}

/// The strip's height, and how far it rises into the gap over its `slot` in the Leader tab.
fn strip_geometry(slot: f32, gap: f32) -> (f32, f32) {
    let height = slot.max(STRIP_HEIGHT);
    (height, (height - slot).min(gap))
}

/// The mockup's `min(max(430px, 62vh), 100vh - top - 90px)`.
fn queue_max_height(viewport: f32, top: f32) -> f32 {
    (viewport * 0.62)
        .max(430.0)
        .min(viewport - top - 90.0)
        .max(0.0)
}

/// The folder (with its `/`) and the file name, so that only the folder is cut.
fn split_path(path: &str) -> (&str, &str) {
    path.split_at(path.rfind('/').map_or(0, |slash| slash + 1))
}

/// The count columns of a changed file's line: `+N` and `-N`, or `binary` alone.
fn file_counts<'a>(line: &'a str, path: &str) -> (&'a str, Option<&'a str>) {
    let counts = line.strip_suffix(path).unwrap_or(line).trim();
    match counts.split_once(' ') {
        Some((added, removed)) => (added, Some(removed)),
        None => (counts, None),
    }
}

/// The queue's list, as tall as the window leaves room for under its top edge at `top`.
#[derive(gpui::IntoElement)]
struct QueuePopover {
    list: MenuCard,
    top: f32,
}

impl gpui::RenderOnce for QueuePopover {
    fn render(self, window: &mut Window, _: &mut gpui::App) -> impl IntoElement {
        let viewport = f32::from(window.viewport_size().height);
        self.list.max_h(px(queue_max_height(viewport, self.top)))
    }
}

/// Only changes to the queued count or the work in progress move the queue.
#[derive(Clone, PartialEq)]
struct QueueSnapshot {
    count: usize,
    heads: Vec<(String, QueueState)>,
    testing_elsewhere: usize,
}

struct QueueSeen {
    snapshot: QueueSnapshot,
    at: Option<Instant>,
}

/// One clock per visible queue. The first child sets the time for the icon, badge and path
/// during prepaint, so a single change starts all three and requests just one frame.
fn queue_feedback(
    theme: &Theme,
    key: SharedString,
    snapshot: QueueSnapshot,
    at: Rc<Cell<Option<Instant>>>,
    history: bool,
) -> impl IntoElement + use<> {
    let theme = theme.clone();
    canvas(
        move |bounds, window, cx| {
            let style = motion::cue("queue");
            let duration = match style {
                Effect::Kinetic | Effect::Orbit | Effect::Prism
                    if !history && show_path(window) =>
                {
                    PATH_DURATION_MS
                }
                Effect::Kinetic => COUNT_DURATION_MS,
                Effect::Orbit if !history => TURN_DURATION_MS,
                Effect::Prism if !history => SWEEP_DURATION_MS,
                _ => 0.0,
            };
            let visible = duration > 0.0
                && !cx.reduce_motion()
                && window.is_visible()
                && !bounds.is_empty()
                && bounds.intersects(&window.content_mask().bounds);
            if !visible {
                at.set(None);
                return None;
            }
            let seen = window.use_keyed_state(ElementId::Name(key), cx, |_, _| QueueSeen {
                snapshot: snapshot.clone(),
                at: None,
            });
            let start = seen.update(cx, |seen, _| {
                if seen.snapshot != snapshot {
                    seen.snapshot = snapshot;
                    seen.at = Some(Instant::now());
                }
                seen.at = seen.at.filter(|start| motion::since(*start) < duration);
                seen.at
            });
            at.set(start);
            let start = start?;
            window.request_animation_frame();
            let progress = motion::since(start) / SWEEP_DURATION_MS;
            if style != Effect::Prism || progress >= 1.0 {
                return None;
            }
            let mut sweep = crate::views::jobs::sweep(&theme, progress).into_any_element();
            sweep.layout_as_root(bounds.size.map(gpui::AvailableSpace::Definite), window, cx);
            sweep.prepaint_at(bounds.origin, window, cx);
            Some(sweep)
        },
        |_, sweep, window, cx| {
            if let Some(mut sweep) = sweep {
                sweep.paint(window, cx);
            }
        },
    )
    .absolute()
    .inset_0()
}

/// The count badge pops in Relay mode.
fn count_badge(theme: &Theme, count: usize, at: Rc<Cell<Option<Instant>>>) -> Div {
    let (wash, highlight) = (theme.colors.wash, theme.colors.highlight);
    let (pad, radius, text) = (theme.sizes.icon_gap, 5.0, theme.sizes.text_small);
    let badge = move |scale: f32| {
        div()
            .px(px(pad * scale))
            .rounded(px(radius * scale))
            .bg(hsla(wash))
            .text_color(hsla(highlight))
            .text_size(px(text * scale))
            .font_weight(FontWeight::SEMIBOLD)
            .child(count.to_string())
    };
    if motion::cue("queue") != Effect::Kinetic {
        return badge(1.0).flex_none();
    }
    // The hidden copy keeps the layout still while the painted one is scaled.
    div()
        .relative()
        .flex_none()
        .child(badge(1.0).invisible())
        .child(
            canvas(
                move |bounds, window, cx| {
                    let t = at.get().map_or(1.0, |at| {
                        motion::eased(at, 0.0, COUNT_DURATION_MS, motion::EASE_OUT)
                    });
                    let scale = if t < 1.0 {
                        motion::keyframes(&[(0.0, 0.5), (0.5, 1.55), (1.0, 1.0)], t)
                    } else {
                        1.0
                    };
                    let mut painted = badge(scale).into_any_element();
                    let drawn =
                        painted.layout_as_root(gpui::AvailableSpace::min_size(), window, cx);
                    let origin = bounds.center() - point(drawn.width * 0.5, drawn.height * 0.5);
                    painted.prepaint_at(origin, window, cx);
                    painted
                },
                |_, mut painted, window, cx| painted.paint(window, cx),
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
}

/// The merge and destination marks share a 24-unit grid. Only the merge mark turns in Braids.
fn branch_icon(color: Color, turn: Option<Rc<Cell<Option<Instant>>>>) -> impl IntoElement {
    let merge = turn.is_some();
    let side = if merge { 17.0 } else { 14.0 };
    canvas(
        move |_, _, _| {
            turn.as_ref()
                .and_then(|at| at.get())
                .filter(|_| motion::cue("queue") == Effect::Orbit)
        },
        move |bounds, start, window, _| {
            let angle = start.map_or(0.0, |at| {
                -270.0_f32.to_radians()
                    * (1.0 - motion::eased(at, 0.0, TURN_DURATION_MS, motion::EASE_OUT))
            });
            let (sin, cos) = angle.sin_cos();
            let scale = side / 24.0;
            let place = |x: f32, y: f32| {
                let (x, y) = (x - 12.0, y - 12.0);
                bounds.center()
                    + point(
                        px((x * cos - y * sin) * scale),
                        px((x * sin + y * cos) * scale),
                    )
            };
            let mut path = gpui::PathBuilder::stroke(px(1.3));
            let mut node = |x: f32, y: f32, r: f32| {
                let radius = point(px(r * scale), px(r * scale));
                path.move_to(place(x - r, y));
                path.arc_to(radius, px(0.0), false, true, place(x + r, y));
                path.arc_to(radius, px(0.0), false, true, place(x - r, y));
            };
            if merge {
                node(5.5, 5.0, 2.5);
                node(5.5, 19.0, 2.5);
                node(18.5, 19.0, 2.5);
                path.move_to(place(5.5, 8.0));
                path.line_to(place(5.5, 16.5));
                path.move_to(place(6.0, 7.0));
                path.cubic_bezier_to(place(18.0, 16.0), place(6.0, 14.0), place(18.0, 9.0));
            } else {
                node(6.0, 19.0, 3.0);
                node(18.0, 6.0, 3.0);
                path.move_to(place(6.0, 3.0));
                path.line_to(place(6.0, 16.0));
                path.cubic_bezier_to(place(18.0, 9.0), place(6.0, 10.0), place(18.0, 16.0));
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, hsla(color));
            }
        },
    )
    .size(px(side))
    .flex_none()
}

fn queue_chevron(open: bool, color: Color) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let y = px(if open { 1.625 } else { -1.625 });
            let mut path = gpui::PathBuilder::stroke(px(1.3));
            path.move_to(center + point(px(-3.25), y));
            path.line_to(center - point(px(0.0), y));
            path.line_to(center + point(px(3.25), y));
            if let Ok(path) = path.build() {
                window.paint_path(path, hsla(color));
            }
        },
    )
    .size(px(13.0))
    .flex_none()
}

/// The point at the fraction `t` of the length of the polyline `points`.
fn along(points: &[(f32, f32)], t: f32) -> (f32, f32) {
    let length = |a: (f32, f32), b: (f32, f32)| (b.0 - a.0).hypot(b.1 - a.1);
    let total: f32 = points.windows(2).map(|pair| length(pair[0], pair[1])).sum();
    let mut left = total * t.clamp(0.0, 1.0);
    for pair in points.windows(2) {
        let step = length(pair[0], pair[1]);
        if left <= step && step > 0.0 {
            let part = left / step;
            return (
                pair[0].0 + (pair[1].0 - pair[0].0) * part,
                pair[0].1 + (pair[1].1 - pair[0].1) * part,
            );
        }
        left -= step;
    }
    points.last().copied().unwrap_or_default()
}

/// The mockup's 60x26 merge path: two curves joining into one line. When the queue advances a
/// dot travels each of them.
fn merge_path(theme: &Theme, at: Rc<Cell<Option<Instant>>>) -> impl IntoElement + use<> {
    let line = theme.colors.strong;
    let cyan = motion::cyan(&theme.colors);
    let dots = [theme.colors.teal, theme.colors.purple];
    canvas(
        move |_, _, _| at.get(),
        move |bounds, at, window, _| {
            if bounds.size.width < px(60.0) || !show_path(window) {
                return;
            }
            let place = |(x, y): (f32, f32)| bounds.origin + point(px(x), px(y));
            // The start height of each branch: `M2 y C34 y 18 13 44 13 H58`.
            let branches = [5.0_f32, 21.0];
            let current = at.filter(|_| motion::cue("queue") == Effect::Prism);
            for y in branches {
                let mut path = gpui::PathBuilder::stroke(px(1.25));
                if let Some(start) = current {
                    // Slide the 3/6 dash pattern for four repeats, then restore the solid path.
                    let offset = (36.0 * motion::since(start) / PATH_DURATION_MS) % 9.0;
                    let first = (3.0 - offset).max(0.0);
                    let gap = 9.0 - offset - first;
                    path = path.dash_array(&[px(first), px(gap), px(3.0 - first), px(6.0 - gap)]);
                }
                path.move_to(place((2.0, y)));
                path.cubic_bezier_to(place((44.0, 13.0)), place((34.0, y)), place((18.0, 13.0)));
                path.line_to(place((58.0, 13.0)));
                if let Ok(path) = path.build() {
                    window.paint_path(path, hsla(if current.is_some() { cyan } else { line }));
                }
            }
            let Some(at) = at else {
                return;
            };
            for (i, (y, mut color)) in branches.into_iter().zip(dots).enumerate() {
                let t = motion::eased(at, 110.0 * i as f32, 860.0, motion::EASE_IN_OUT);
                if t >= 1.0 {
                    continue;
                }
                let mut points: Vec<(f32, f32)> = (0..=32)
                    .map(|step| {
                        let u = step as f32 / 32.0;
                        let v = 1.0 - u;
                        let mix = |a: f32, b: f32, c: f32, d: f32| {
                            v * v * v * a
                                + 3.0 * v * v * u * b
                                + 3.0 * v * u * u * c
                                + u * u * u * d
                        };
                        (mix(2.0, 34.0, 18.0, 44.0), mix(y, y, 13.0, 13.0))
                    })
                    .collect();
                points.push((58.0, 13.0));
                let (x, y) = along(&points, t);
                color.a *= motion::keyframes(&[(0.0, 0.0), (0.15, 1.0), (1.0, 1.0)], t);
                let radius = 2.7;
                window.paint_quad(
                    fill(
                        gpui::Bounds {
                            origin: place((x - radius, y - radius)),
                            size: size(px(2.0 * radius), px(2.0 * radius)),
                        },
                        hsla(color),
                    )
                    .corner_radii(px(radius)),
                );
            }
        },
    )
    .w(px(60.0))
    .h(px(26.0))
}

fn merge_seen(details: &RoomDetails) -> Option<(SharedString, QueueSnapshot)> {
    let merge = &details.merge;
    if merge.error.is_some() {
        return None;
    }
    let mut heads = merge
        .entries
        .iter()
        .filter(|entry| entry.state.is_head())
        .map(|entry| (entry.id.clone(), entry.state.clone()))
        .collect::<Vec<_>>();
    // A batch can arrive in a different order on the next refresh.
    heads.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let key = SharedString::from(format!("merge-advance-{}", details.room.display()));
    let snapshot = QueueSnapshot {
        count: merge.queued(),
        heads,
        testing_elsewhere: merge.testing_elsewhere,
    };
    Some((key, snapshot))
}

impl RoomiaApp {
    /// The compact Merge queue entry for the Jobs History toolbar: uses the same count badge and
    /// advance state as the Leader bar, and toggles the same queue dropdown.
    pub(in crate::views) fn history_merge_queue_entry(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(Details::Ready(details)) = self.shell.details() else {
            return None;
        };
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let merge = &details.merge;
        let seen = merge_seen(details);
        let at = Rc::new(Cell::new(None));
        let has_items = merge.has_items();
        let open = self.dropdown.open() == Some(TopCard::MergeQueue);
        // Show the summary line inline when the queue is unreadable, or when there are items
        // outside the queued count (landed outside) so an interactive `0` stays explained.
        let note = if merge.error.is_some() {
            Some((merge.line(), c.bad))
        } else if has_items && merge.queued() == 0 {
            Some((merge.line(), c.muted))
        } else {
            None
        };
        Some(
            div()
                .id("history-merge-queue")
                .relative()
                .when_some(seen.clone(), |el, (key, snapshot)| {
                    el.child(queue_feedback(&theme, key, snapshot, at.clone(), true))
                })
                .flex_none()
                .h(px(s.button + s.small))
                .px(px(s.pad_small))
                .flex()
                .items_center()
                .gap(px(s.small + s.tiny))
                .whitespace_nowrap()
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(if open {
                    c.accent
                } else if has_items {
                    c.line
                } else {
                    c.line_soft
                }))
                .text_size(px(s.text_label))
                .when(has_items, |el| pressable(el, &theme, theme.radii.button))
                .child(
                    div()
                        .flex_none()
                        .when(has_items, |el| {
                            el.font_weight(FontWeight::SEMIBOLD)
                                .text_color(hsla(c.text))
                        })
                        .when(!has_items, |el| el.text_color(hsla(c.faint)))
                        .child(words::merge_queue()),
                )
                .when_some(seen, |el, (_, snapshot)| {
                    el.child(count_badge(&theme, snapshot.count, at))
                })
                .when_some(note, |el, (text, color)| {
                    el.child(
                        div()
                            .max_w(px(220.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(s.text_small))
                            .text_color(hsla(color))
                            .child(text),
                    )
                })
                .when(has_items, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(if open { "▴" } else { "▾" }),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_dropdown(TopCard::MergeQueue, has_items, window, cx)
                }))
                .into_any_element(),
        )
    }

    /// The Merge queue dropdown, when open, positioned under a `relative` toolbar such as Jobs
    /// History.
    pub(in crate::views) fn merge_queue_dropdown(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.dropdown.open() != Some(TopCard::MergeQueue) {
            return None;
        }
        let Some(Details::Ready(details)) = self.shell.details() else {
            return None;
        };
        let s = &self.theme.sizes;
        let inset = px(s.pad + s.small);
        // Under the top bar and the History head, which is at least 50px tall.
        let top = s.top_bar_height + 50.0;
        let list = self
            .queue_list(details, None, true, cx)
            .left(inset)
            .right(inset);
        Some(
            deferred(QueuePopover { list, top })
                .with_priority(1)
                .into_any_element(),
        )
    }

    /// A top bar: one line over a bottom line, and its dropdown under it while open.
    pub(super) fn top_card(&self, which: TopCard, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let details = match self.shell.details() {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let (name, id) = match which {
            TopCard::MergeQueue => (words::merge_queue(), "top-card-merge"),
            TopCard::SwitchLeader
            | TopCard::Rooms
            | TopCard::VaultActions
            | TopCard::LeadModel(_)
            | TopCard::LeadEffort(_)
            | TopCard::JobsFilter(_)
            | TopCard::Setting(_) => (words::switch_leader(), "switch-leader-card"),
        };
        let merge = details
            .filter(|_| which == TopCard::MergeQueue)
            .map(|details| &details.merge)
            .filter(|merge| merge.error.is_none());
        let seen = details
            .filter(|_| which == TopCard::MergeQueue)
            .and_then(merge_seen);
        let at = Rc::new(Cell::new(None));
        let branch = merge.and_then(|merge| merge.branch.clone());
        let (line, line_color, has_items) = match (which, details) {
            (_, None) => (String::new(), c.muted, false),
            (TopCard::MergeQueue, Some(details)) => {
                let merge = &details.merge;
                let color = if merge.error.is_some() {
                    c.bad
                } else {
                    c.muted
                };
                (merge.line(), color, merge.has_items())
            }
            (
                TopCard::SwitchLeader
                | TopCard::Rooms
                | TopCard::VaultActions
                | TopCard::LeadModel(_)
                | TopCard::LeadEffort(_)
                | TopCard::JobsFilter(_)
                | TopCard::Setting(_),
                Some(details),
            ) => (details.name.clone(), c.muted, false),
        };
        let open = self.dropdown.open() == Some(which);
        let (strip, lift) = strip_geometry(s.top_strip_height(), s.gap);
        // The list's border lies on the strip's bottom line.
        let list_top = s.top_bar_height + s.gap - lift + strip - s.card_border_width;
        // A flat bar over a bottom line, not a boxed card.
        let bar = div()
            .id(id)
            .relative()
            .when_some(seen.clone(), |el, (key, snapshot)| {
                el.child(queue_feedback(&theme, key, snapshot, at.clone(), false))
            })
            .flex_1()
            .min_w_0()
            .h(px(strip))
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.tiny))
            .border_b(px(s.card_border_width))
            .border_color(hsla(c.line))
            .text_size(px(s.text_label - 1.0))
            .whitespace_nowrap()
            .when(which == TopCard::MergeQueue, |el| {
                el.child(branch_icon(c.highlight, Some(at.clone())))
            })
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name),
            )
            .when_some(seen, |el, (_, snapshot)| {
                el.child(count_badge(&theme, snapshot.count, at.clone()))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_color(hsla(line_color))
                    .child(line),
            )
            .when(has_items, |el| el.child(queue_chevron(open, c.muted)))
            .when(which == TopCard::MergeQueue, |el| {
                el.child(merge_path(&theme, at.clone()))
            })
            .when_some(branch, |el, branch| {
                el.child(
                    div()
                        .id("merge-destination")
                        .flex()
                        .items_center()
                        .gap(px(s.small))
                        .min_w_0()
                        .max_w(relative(0.3))
                        .px(px(s.tiny))
                        .rounded(px(theme.radii.button))
                        .font(self.fonts.mono.clone())
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .cursor_pointer()
                        .hover(|style| style.bg(hsla(c.hover)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            // The bar under it toggles the list; this click only shows the files.
                            cx.stop_propagation();
                            this.show_tab(super::Tab::Project, cx);
                        }))
                        .child(branch_icon(c.muted, None))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(branch),
                        ),
                )
            })
            .when(has_items, |el| el.cursor_pointer())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(which, has_items, window, cx)
            }));
        let queue = details.filter(|_| open && which == TopCard::MergeQueue);
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(strip))
            .mt(px(-lift))
            // With the tab's own padding, the mockup's inset.
            .mx(px(s.small + 1.0))
            .flex()
            .child(bar)
            .when_some(queue, |el, details| {
                let list = self.queue_list(details, Some(&at), false, cx);
                el.child(
                    deferred(QueuePopover {
                        list,
                        top: list_top,
                    })
                    .with_priority(1),
                )
            })
            .into_any_element()
    }

    pub(in crate::views) fn toggle_dropdown(
        &mut self,
        which: TopCard,
        has_items: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.toggle(which, has_items);
        if self.dropdown.open().is_some() {
            // Escape reaches the dropdown, not the terminal under it.
            self.menu_focus.focus(window, cx);
        }
        self.read_merge_diffs(cx);
        cx.notify();
    }

    /// While the Merge queue list is open: reads the changed files of each listed job not read
    /// yet, off the UI thread, once per sealed head (`MergeDiffs`).
    pub(in crate::views) fn read_merge_diffs(&mut self, cx: &mut Context<Self>) {
        // The Jobs panel lists the changed files of its open job too.
        let jobs_panel = self.shown_tab() == super::Tab::Jobs && self.jobs.open().is_some();
        if self.dropdown.open() != Some(TopCard::MergeQueue) && !jobs_panel {
            return;
        }
        crate::crash::event("merge queue refresh");
        let Some(Details::Ready(details)) = self.shell.details() else {
            return;
        };
        self.merge_diffs.retain(&details.merge);
        let wanted = self.merge_diffs.start(&details.merge);
        if wanted.is_empty() {
            return;
        }
        let room = details.room.clone();
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    let room = roomia_core::room::Room::open(&room);
                    wanted
                        .into_iter()
                        .map(|(id, head)| {
                            let files = match &room {
                                Ok(room) => roomia_core::view::job_changes(room, &id, &head)
                                    .map_err(|error| format!("{error:#}")),
                                Err(error) => Err(format!("{error:#}")),
                            };
                            (head, files)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                for (head, files) in read {
                    app.merge_diffs.finish(&head, files);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::views) fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        self.open_error = None;
        if self.dropdown.close() {
            self.focus_pending = true;
            cx.notify();
        }
    }

    /// While a dropdown is open: an invisible layer over the window that closes it on a click
    /// outside the list or on Escape. The list itself is drawn above it.
    pub(in crate::views) fn menu_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.dropdown.open()?;
        Some(
            div()
                .id("top-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_dropdown(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_dropdown(cx)),
                )
                .occlude()
                .into_any_element(),
        )
    }

    /// The open queue's list, under its bar and as wide as it. `titled` repeats the summary line
    /// over a bar that does not show it; a list without entries always has it.
    fn queue_list(
        &self,
        details: &RoomDetails,
        at: Option<&Rc<Cell<Option<Instant>>>>,
        titled: bool,
        cx: &mut Context<Self>,
    ) -> MenuCard {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let rows = merge_rows(&details.merge, &self.merge_diffs, &theme);
        let head = (titled || rows.is_empty()).then(|| details.merge.line());
        let foot = details.merge.other_rooms_line();
        let caption = |text: String| {
            div()
                .flex_none()
                .pl(px(ROW_INDENT))
                .pr(px(s.pad))
                .py(px(s.icon_gap))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        // One width for the whole list keeps the columns aligned.
        let state_width = if rows.iter().any(|row| row.label.chars().count() > 9) {
            WIDE_STATE_WIDTH
        } else {
            s.top_menu_state_width - STATE_TRIM
        };
        let radius = px(theme.radii.card - s.card_border_width);
        let first_is_row = head.is_none();
        let last_is_row = foot.is_none() && self.open_error.is_none();
        menu_card(&theme, "top-menu")
            .p_0()
            .mt(px(-s.card_border_width))
            .max_w_full()
            .rounded(px(theme.radii.card))
            .bg(hsla(c.sidebar))
            .text_size(px(s.text_small + 0.5))
            .line_height(px(s.text_small + 6.0))
            .when_some(head, |el, head| el.child(caption(head)))
            .children(rows.iter().enumerate().map(|(index, row)| {
                self.menu_row(index, row, state_width, at, cx)
                    // A hovered end row keeps the list's round corners.
                    .when(first_is_row && index == 0, |el| el.rounded_t(radius))
                    .when(last_is_row && index + 1 == rows.len(), |el| {
                        el.rounded_b(radius)
                    })
            }))
            .when_some(self.open_error.clone(), |el, error| {
                el.child(caption(error).text_color(hsla(c.bad)))
            })
            .when_some(foot, |el, foot| el.child(caption(foot)))
    }

    /// Closes the queue list and shows the job in the Jobs tab's panel.
    pub(in crate::views) fn open_queued_job(&mut self, id: &str, cx: &mut Context<Self>) {
        self.show_tab(super::Tab::Jobs, cx);
        if self.jobs.open() != Some(id) {
            self.toggle_job(id, cx);
        } else {
            self.close_job_diff(cx);
            cx.notify();
        }
    }

    /// A queue entry: dot, id, title, agent mark and model, state, then why it is there and for
    /// how long, its changes and one line per changed file. A click opens the job; a click on a
    /// file opens the file. The dot shows the entry’s state.
    fn menu_row(
        &self,
        index: usize,
        row: &MenuRow,
        state_width: f32,
        at: Option<&Rc<Cell<Option<Instant>>>>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let ellipsis = || div().overflow_hidden().whitespace_nowrap().text_ellipsis();
        let dot_size = px(s.status_dot);
        let dot = div()
            .flex_none()
            .size(dot_size)
            .rounded_full()
            .bg(hsla(row.color));
        let dot = if let Some(at) = at.filter(|_| row.pulse && motion::pulsing()) {
            let at = at.clone();
            let period = theme.motion.merge_pulse_ms as f32;
            let ease = pulsating_between(theme.opacity.free_chair, 1.0);
            let color = hsla(row.color);
            div().flex_none().size(dot_size).child(
                canvas(
                    move |_, _, _| at.get(),
                    move |bounds, start, window, _| {
                        let mut color = color;
                        if let Some(start) = start {
                            let t = (motion::since(start) / period.min(PATH_DURATION_MS)).min(1.0);
                            color.a *= ease(0.25 + t);
                        }
                        window.paint_quad(fill(bounds, color).corner_radii(dot_size * 0.5));
                    },
                )
                .size_full(),
            )
        } else {
            dot
        };
        // A changes line with its `+N` green and its `-N` red.
        let detail_diff = |text: &str| {
            let spans = diff_spans(text).into_iter().map(|(run, kind)| {
                let span = div().child(run.to_owned());
                match kind {
                    DiffKind::Added => span.text_color(hsla(c.diff_added)),
                    DiffKind::Removed => span.text_color(hsla(c.diff_removed)),
                    DiffKind::Plain => span,
                }
            });
            ellipsis().flex().text_color(hsla(c.muted)).children(spans)
        };
        // Four characters of the monospace font, so that the counts and paths line up.
        let count_width = px(s.text_small * 0.6 * 4.0);
        let count = move |text: &str, color: Color| {
            div()
                .flex_none()
                .min_w(count_width)
                .text_color(hsla(color))
                .child(text.to_owned())
        };
        let mark = (!row.agent.is_empty()).then(|| {
            let mark = icon_style::icon(theme, &row.agent, &row.program);
            draw_agent_icon(mark, s.icon_small, theme.tint(&row.program))
        });
        let mut why = row.note.clone().unwrap_or_default();
        if let Some(since) = row.since {
            let seconds = (chrono::Utc::now() - since).num_seconds().max(0);
            why.push_str(&format!(" · {} in the queue", duration(seconds)));
        }
        let id = row.lead.clone();
        div()
            .id(SharedString::from(format!("merge-row-{index}")))
            .relative()
            .flex_none()
            .flex()
            .flex_col()
            .pl(px(ROW_INDENT))
            .pr(px(s.pad))
            .py(px(s.icon_gap))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .on_click(cx.listener(move |this, _, _, cx| this.open_queued_job(&id, cx)))
            .when(index > 0, |el| {
                el.border_t_1().border_color(hsla(c.line))
            })
            // In the indent, level with the middle of the first line.
            .child(
                div()
                    .absolute()
                    .left(px(s.pad))
                    .top(px(s.icon_gap + (LEAD_LINE - s.status_dot) * 0.5))
                    .child(dot),
            )
            .child(
                div()
                    .h(px(LEAD_LINE))
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_none()
                            .font(self.fonts.mono.clone())
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(row.lead.clone()),
                    )
                    .child(
                        ellipsis()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(s.text_label - 0.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(row.title.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(s.top_menu_who_width + WHO_EXTRA))
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .text_color(hsla(c.muted))
                            .children(mark)
                            .child(ellipsis().min_w_0().child(row.who.clone())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(state_width))
                            .flex()
                            .justify_end()
                            .whitespace_nowrap()
                            .text_color(hsla(row.color))
                            .child(row.label),
                    ),
            )
            // Wraps rather than being cut: it is the reason the entry has not landed.
            .child(div().text_color(hsla(c.muted)).child(why))
            .when_some(row.changes.as_deref(), |el, changes| {
                el.child(detail_diff(changes))
            })
            .children(
                row.files
                    .iter()
                    .zip(&row.paths)
                    .enumerate()
                    .map(|(n, (file, path))| {
                        let (added, removed) = file_counts(file, path);
                        let (folder, name) = split_path(path);
                        let open = path.clone();
                        div()
                            .id(SharedString::from(format!("merge-file-{index}-{n}")))
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .whitespace_nowrap()
                            .font(self.fonts.mono.clone())
                            .text_size(px(s.text_small))
                            .cursor_pointer()
                            .hover(|style| style.bg(hsla(c.hover)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_in_editor(&open, cx);
                            }))
                            .map(|el| match removed {
                                Some(removed) => el
                                    .child(count(added, c.diff_added))
                                    .child(count(removed, c.diff_removed)),
                                // As wide as both count columns.
                                None => el.child(
                                    count(added, c.muted).min_w(count_width * 2.0 + px(s.icon_gap)),
                                ),
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .child(
                                        ellipsis()
                                            .min_w_0()
                                            .text_color(hsla(c.muted))
                                            .child(folder.to_owned()),
                                    )
                                    .child(
                                        ellipsis()
                                            .flex_none()
                                            .max_w_full()
                                            .text_color(hsla(c.text))
                                            .child(name.to_owned()),
                                    ),
                            )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{file_counts, queue_max_height, split_path, strip_geometry};

    #[test]
    fn the_strip_is_44px_and_rises_no_further_than_the_gap() {
        assert_eq!(strip_geometry(26.0, 14.0), (44.0, 14.0));
        assert_eq!(strip_geometry(40.0, 14.0), (44.0, 4.0));
        assert_eq!(strip_geometry(52.0, 14.0), (52.0, 0.0));
    }

    #[test]
    fn the_list_height_follows_the_mockup() {
        // 62% of the window.
        assert_eq!(queue_max_height(1000.0, 94.0), 620.0);
        // Never under 430px while there is room for it.
        assert_eq!(queue_max_height(640.0, 94.0), 430.0);
        // 90px stay free under the list.
        assert_eq!(queue_max_height(500.0, 94.0), 316.0);
        assert_eq!(queue_max_height(100.0, 94.0), 0.0);
    }

    #[test]
    fn a_path_keeps_its_file_name_apart() {
        assert_eq!(split_path("src/views/a.rs"), ("src/views/", "a.rs"));
        assert_eq!(split_path("Cargo.toml"), ("", "Cargo.toml"));
    }

    #[test]
    fn a_file_line_splits_into_its_count_columns() {
        assert_eq!(
            file_counts("+12 -3  src/a b.rs", "src/a b.rs"),
            ("+12", Some("-3"))
        );
        assert_eq!(
            file_counts("binary  logo.png", "logo.png"),
            ("binary", None)
        );
    }
}
