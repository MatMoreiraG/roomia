//! The Memory tab's graph view: the element, its pointer handlers and the sidebar preview.

use std::time::{Duration, Instant};

use gpui::{
    AnyElement, ContentMask, Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, ScrollEvent, Styled, canvas, div,
    fill, prelude::*, px,
};

use super::{
    RoomiaApp,
    graph_scene::{
        EdgeBatch, EdgeShape, POINT_EDGES, POINT_LIMIT, build_scene, disc, edge_path, frame_timing,
        paint_scene, push_edge,
    },
    widgets::{button, hsla, note as note_message},
};
use crate::state::graph_lens::Lens;
use crate::state::graph_importance::{WORLD_RADIUS, world_radius};
use crate::state::{
    graph_sim::Vec2,
    memory::{Drag, MemoryView, Viewport},
};
use crate::theme::Color;

impl RoomiaApp {
    pub(super) fn memory_graph_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.memory.graph.len() == 0 {
            self.memory.graph.hide();
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, "No notes to graph."))
                .into_any_element();
        }
        self.memory.graph.show();
        self.memory.graph.lens = Lens { d: theme.graph.lens };
        let wants_frame = self.memory.graph.advance(Instant::now());
        let graph_state = &self.memory.graph;
        let selected = self
            .memory
            .selected_path()
            .and_then(|path| graph_state.index_of(path));
        let started = Instant::now();
        let scene = build_scene(graph_state, selected, &theme);
        let built = started.elapsed();
        let viewport = graph_state.viewport.clone();
        let graph = canvas(
            move |bounds, _, _| {
                let now = Viewport {
                    origin: [f32::from(bounds.origin.x), f32::from(bounds.origin.y)],
                    size: [f32::from(bounds.size.width), f32::from(bounds.size.height)],
                };
                // A new size is seen by the next frame, which wakes the physics and refits.
                viewport.replace(now) != now
            },
            move |bounds, resized, window, cx| {
                let started = Instant::now();
                paint_scene(&scene, bounds, window, cx);
                frame_timing(built, started.elapsed(), &scene);
                if (wants_frame || resized) && window.is_visible() {
                    window.request_animation_frame();
                }
            },
        )
        .absolute()
        .size_full();
        let hovering = graph_state.hover.is_some();
        let dragging = !matches!(graph_state.drag, Drag::None);
        let status = format!(
            "{} notes · {} links · {:.0}%",
            graph_state.len(),
            graph_state.edges.len(),
            graph_state.camera.zoom * 100.0
        );
        let tools = div()
            .absolute()
            .top(px(s.pad_small))
            .right(px(s.pad_small))
            .flex()
            .gap(px(s.small))
            // A press on the buttons is theirs, not a pan.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                button(&theme, "memory-graph-fit", "Fit all", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory.graph.camera.fit();
                        cx.notify();
                    },
                )),
            )
            .child(
                button(&theme, "memory-graph-reset", "Reset", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory.graph.reset();
                        cx.notify();
                    },
                )),
            );
        let status = div()
            .absolute()
            .left(px(s.pad_small))
            .bottom(px(s.pad_small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .child(status);
        let folders = graph_state.folders.clone();
        let legend = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .pb(px(s.pad_small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .children(folders.into_iter().map(|folder| {
                let color = c.folder_color(&folder);
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .child(div().size(px(s.status_dot)).rounded_full().bg(hsla(color)))
                    .child(folder)
            }));
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("memory-graph")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when(hovering && !dragging, |el| el.cursor_pointer())
                    .when(dragging, |el| el.cursor_grabbing())
                    .child(graph)
                    .child(status)
                    .child(tools)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.graph_mouse_down(event, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        this.graph_mouse_move(event, cx);
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, _, cx| {
                            this.graph_mouse_up(event.position, cx);
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, _, cx| {
                            this.graph_mouse_up(event.position, cx);
                        }),
                    )
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        this.graph_scroll(event, cx);
                    })),
            )
            .child(legend)
            .into_any_element()
    }

    /// The sidebar card's small graph: the same notes, links and folder colours as the Memory
    /// tab's graph, fitted to its box and not interactive.
    pub(super) fn vault_preview_graph(&self, moving: bool) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let graph = &self.memory.graph;
        let positions = graph.positions();
        if graph.len() == 0 || positions.len() != graph.len() {
            let text = match self.memory.snapshot() {
                Some(Ok(_)) if graph.len() == 0 => "No notes yet",
                Some(Err(_)) => "Vault not readable",
                _ => "Reading vault…",
            };
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(theme.sizes.text_small))
                .text_color(hsla(c.faint))
                .child(text)
                .into_any_element();
        }
        let (lo, hi) = graph.space.bounds;
        let node = |index: usize, at: Vec2| {
            let info = &graph.info[index];
            let mut color = c.folder_color(&info.folder);
            if info.faded {
                color = color.fade(theme.opacity.missing);
            }
            // 1.6 to 3.6 px across the world radius range, so it follows the big graph's sizes.
            let (small, large) = WORLD_RADIUS;
            let size = (world_radius(graph.importance.score_of(index)) - small) / (large - small);
            (at, 1.6 + 2.0 * size, color)
        };
        type Dot = (Vec2, f32, Color);
        let (nodes, edges): (Vec<Dot>, Vec<(usize, usize)>) = if graph.len() > POINT_LIMIT {
            // A big graph in a small box: the layout's clusters at about 160 to the side
            // (built once per layout), hubs on top, a link per pair of clusters.
            let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1.0);
            let clusters = graph.clusters((span / 160.0).log2().ceil() as i32);
            let points = &clusters.points;
            let mut order: Vec<usize> = (0..points.len()).collect();
            order.sort_by_key(|&k| {
                (
                    std::cmp::Reverse(graph.importance.rank_of(points[k].best)),
                    k,
                )
            });
            let mut slot = vec![0; points.len()];
            for (at, &k) in order.iter().enumerate() {
                slot[k] = at;
            }
            let nodes = order
                .iter()
                .map(|&k| node(points[k].best, points[k].at))
                .collect();
            let edges = (0..points.len())
                .flat_map(|k| {
                    let slot = &slot;
                    clusters
                        .links(k)
                        .iter()
                        .filter(move |&&(other, _)| k < other as usize)
                        .map(move |&(other, _)| (slot[k], slot[other as usize]))
                })
                .take(POINT_EDGES)
                .collect();
            (nodes, edges)
        } else {
            let nodes = positions
                .iter()
                .enumerate()
                .map(|(i, p)| node(i, *p))
                .collect();
            (nodes, graph.edges.clone())
        };
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let margin = 5.0;
                let span = [(hi[0] - lo[0]).max(1.0), (hi[1] - lo[1]).max(1.0)];
                let scale = ((w - 2.0 * margin) / span[0]).min((h - 2.0 * margin) / span[1]);
                let mid = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5];
                let at = |p: Vec2| {
                    [
                        w * 0.5 + (p[0] - mid[0]) * scale,
                        h * 0.5 + (p[1] - mid[1]) * scale,
                    ]
                };
                let mut batches: Vec<EdgeBatch> = Vec::new();
                for &(from, to) in &edges {
                    push_edge(
                        &mut batches,
                        nodes[from].2.alpha(0.4),
                        EdgeShape {
                            from: at(nodes[from].0),
                            to: at(nodes[to].0),
                            start_width: 0.8,
                            end_width: 0.8,
                            bow: 0.0,
                        },
                    );
                }
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for batch in &batches {
                        if let Some(path) = edge_path(batch, bounds.origin) {
                            window.paint_path(path, hsla(batch.color));
                        }
                    }
                    for (p, radius, color) in &nodes {
                        window.paint_quad(
                            fill(disc(bounds.origin, at(*p), *radius), hsla(*color))
                                .corner_radii(px(*radius)),
                        );
                    }
                });
                if moving && window.is_visible() {
                    window.request_animation_frame();
                }
            },
        )
        .size_full()
        .into_any_element()
    }

    /// A window point as a point of the graph, from its top left.
    fn graph_point(&self, position: Point<Pixels>) -> Vec2 {
        let viewport = self.memory.graph.viewport.get();
        [
            f32::from(position.x) - viewport.origin[0],
            f32::from(position.y) - viewport.origin[1],
        ]
    }

    fn graph_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let at = self.graph_point(event.position);
        let graph = &mut self.memory.graph;
        match graph.node_at(at) {
            Some(node) if event.click_count >= 2 => {
                // A double click centres the node; the pending single click is dropped.
                graph.click += 1;
                graph.drag = Drag::None;
                graph.release();
                if let Some(world) = graph.positions().get(node).copied() {
                    graph.camera.center_on(world);
                }
            }
            Some(node) => {
                let Some(world) = graph.positions().get(node).copied() else {
                    return;
                };
                let pointer = graph.to_world(at);
                graph.drag = Drag::Node {
                    node,
                    grab: [world[0] - pointer[0], world[1] - pointer[1]],
                    last: at,
                    moved: 0.0,
                };
                graph.pin(node, world);
            }
            None => {
                graph.camera.fling([0.0, 0.0]);
                graph.drag = Drag::Pan {
                    last: at,
                    at: Instant::now(),
                    velocity: [0.0, 0.0],
                    moved: 0.0,
                };
            }
        }
        cx.notify();
    }

    fn graph_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let at = self.graph_point(event.position);
        if event.pressed_button != Some(MouseButton::Left)
            && !matches!(self.memory.graph.drag, Drag::None)
        {
            // The button came up somewhere we did not hear about.
            self.graph_mouse_up(event.position, cx);
        }
        let graph = &mut self.memory.graph;
        match graph.drag {
            Drag::Node {
                node,
                grab,
                last,
                moved,
            } => {
                graph.drag = Drag::Node {
                    node,
                    grab,
                    last: at,
                    moved: moved + (at[0] - last[0]).abs() + (at[1] - last[1]).abs(),
                };
                let pointer = graph.to_world(at);
                graph.pin(node, [pointer[0] + grab[0], pointer[1] + grab[1]]);
                cx.notify();
            }
            Drag::Pan {
                last,
                at: when,
                velocity,
                moved,
            } => {
                // The grabbed point of the world stays under the pointer: move by what the
                // pointer moved before the lens, so the map slides under it.
                let (vp, lens) = (graph.camera.viewport, graph.lens);
                let (from, to) = (lens.inverse(vp, last), lens.inverse(vp, at));
                let delta = [to[0] - from[0], to[1] - from[1]];
                let now = Instant::now();
                let dt = now.duration_since(when).as_secs_f32().max(1e-3);
                graph.drag = Drag::Pan {
                    last: at,
                    at: now,
                    velocity: [
                        velocity[0] * 0.5 + delta[0] / dt * 0.5,
                        velocity[1] * 0.5 + delta[1] / dt * 0.5,
                    ],
                    moved: moved + delta[0].abs() + delta[1].abs(),
                };
                graph.camera.pan_by(delta);
                cx.notify();
            }
            Drag::None => {
                let hover = graph.node_at(at);
                if hover != graph.hover {
                    graph.hover = hover;
                    cx.notify();
                }
            }
        }
    }

    fn graph_mouse_up(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let at = self.graph_point(position);
        let graph = &mut self.memory.graph;
        match std::mem::take(&mut graph.drag) {
            Drag::Node { node, moved, .. } => {
                graph.release();
                if moved < CLICK_SLOP {
                    self.graph_click(node, cx);
                }
            }
            Drag::Pan {
                at: when, velocity, ..
            } => {
                // A pan let go while moving keeps gliding.
                let recent = when.elapsed() < Duration::from_millis(80);
                graph
                    .camera
                    .fling(if recent { velocity } else { [0.0, 0.0] });
                graph.hover = graph.node_at(at);
            }
            Drag::None => return,
        }
        cx.notify();
    }

    /// Opens the note after the double-click time, unless a second click came first.
    fn graph_click(&mut self, node: usize, cx: &mut Context<Self>) {
        let Some(path) = self.memory.graph_note(node).map(|note| note.path.clone()) else {
            return;
        };
        self.memory.graph.click += 1;
        let token = self.memory.graph.click;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DOUBLE_CLICK).await;
            let _ = this.update(cx, |app, cx| {
                if app.memory.graph.click != token || app.memory.view != MemoryView::Graph {
                    return;
                }
                app.memory.select(&path);
                app.memory_input = super::MemoryInput::None;
                cx.notify();
            });
        })
        .detach();
    }

    fn graph_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let at = self.graph_point(event.position);
        let delta = event.delta.pixel_delta(px(16.0));
        let amount = f32::from(delta.y);
        if amount == 0.0 {
            return;
        }
        // About 15% per wheel notch; trackpads give smaller steps.
        // The anchor is the pointer before the lens, so the world point under it stays there.
        let graph = &mut self.memory.graph;
        let anchor = graph.lens.inverse(graph.camera.viewport, at);
        graph.camera.zoom_at(anchor, (amount * 0.0087).exp());
        cx.notify();
    }
}

/// A press that moves less than this (pixels, summed) is a click.
const CLICK_SLOP: f32 = 4.0;
/// How long a single click on a node waits for a second one before opening the note.
const DOUBLE_CLICK: Duration = Duration::from_millis(260);
