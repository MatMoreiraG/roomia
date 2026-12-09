//! The Memory tab's graph view: the element, its pointer handlers and the sidebar preview.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, ContentMask, Context, ElementId, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    ScrollEvent, Styled, canvas, div, fill, point, prelude::*, px,
};

use super::{
    RoomiaApp,
    graph_scene::{
        EdgeBatch, EdgeShape, POINT_EDGES, POINT_LIMIT, build_scene, disc, edge_path, frame_timing,
        paint_scene, push_edge,
    },
    globe,
    widgets::{button, hsla, note as note_message},
};
use crate::state::frame_stats::Drawn;
use crate::state::graph_filter::{SessionAge, visible_counts};
use crate::state::graph_lens::Lens;
use crate::state::graph_map::{BiomeMap, MapCache, MapInput};
use crate::state::graph_prepare::{CardLimits, card_radius};
use crate::state::map_level::{Level, MapLevel, MapNote, map_input};
use crate::state::{
    graph_sim::Vec2,
    memory::{Drag, GraphState, MemoryView, Snapshot, Viewport},
};
use crate::theme::Color;

/// Space kept free around the card's map, in pixels.
const CARD_MARGIN: f32 = 5.0;
/// Radius of the globe turning in the sidebar card's corner.
const CARD_GLOBE: f32 = 13.0;

thread_local! {
    /// The card's biome map; the UI thread is the only one that paints.
    static CARD_MAPS: RefCell<MapCache> = RefCell::new(MapCache::default());
}

/// What the sidebar card draws before it falls back to clusters.
pub(super) const CARD_LIMITS: CardLimits = CardLimits {
    point_limit: POINT_LIMIT,
    point_edges: POINT_EDGES,
};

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
        self.memory.graph.lens = Lens {
            d: theme.graph.lens,
        };
        self.memory.graph.set_density(theme.graph.density);
        self.memory.graph.take_frame_time();
        let wants_frame = self.memory.graph.advance(Instant::now());
        self.prepare_map_level();
        let graph_state = &self.memory.graph;
        let selected = self
            .memory
            .selected_path()
            .and_then(|path| graph_state.index_of(path));
        let started = Instant::now();
        let scene = build_scene(graph_state, selected, &theme, &graph_state.budget());
        let built = started.elapsed();
        let viewport = graph_state.viewport.clone();
        let frame_ms = graph_state.frame_ms.clone();
        let drawn = self.fps.is_some().then(|| graph_state.drawn.clone());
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
                let painted = started.elapsed();
                frame_ms.set((built + painted).as_secs_f32() * 1000.0);
                frame_timing(built, painted, &scene);
                if let Some(drawn) = &drawn {
                    let (nodes, labels) = scene.counts();
                    drawn.set(Drawn {
                        nodes,
                        labels,
                        ms: (built + painted).as_secs_f32() * 1000.0,
                    });
                }
                if (wants_frame || resized) && window.is_visible() {
                    window.request_animation_frame();
                }
            },
        )
        .absolute()
        .size_full();
        let map_level = graph_state.level() == Level::Map;
        let sub_map_level = graph_state.is_subregion_map();
        // At the Map level (or a large region's sub-region map) a land is a button: it drills in.
        let hovering = if map_level || sub_map_level {
            graph_state.hover_region.is_some()
        } else {
            graph_state.hover.is_some()
        };
        let dragging = !matches!(graph_state.drag, Drag::None);
        let (visible_total, vault_total) = if graph_state.whole_visible_mask().is_empty() {
            (graph_state.whole_len(), graph_state.whole_len())
        } else {
            visible_counts(graph_state.whole_visible_mask())
        };
        let shown_notes = if graph_state.visible_mask.is_empty() {
            graph_state.len()
        } else {
            visible_counts(&graph_state.visible_mask).0
        };
        let open = graph_state.region().map(|open| {
            (
                open.name.clone(),
                open.sub_name().map(str::to_owned),
                open.own,
                open.ghosts(),
            )
        });
        let mut status = match &open {
            Some((_, _, own, ghosts)) => format!(
                "{own} notes · {ghosts} linked from other regions · {} links · {:.0}%",
                graph_state.edges.len(),
                graph_state.camera.zoom * 100.0
            ),
            None => format!(
                "{shown_notes} notes · {} links · {:.0}%",
                graph_state.edges.len(),
                graph_state.camera.zoom * 100.0
            ),
        };
        let hovered_map = if map_level {
            graph_state.map_level.as_ref()
        } else if sub_map_level {
            graph_state.sub_level()
        } else {
            None
        };
        if let (Some(id), Some(level)) = (graph_state.hover_region, hovered_map)
            && let (Some(region), Some(notes)) = (
                level.map.regions.get(id as usize),
                level.regions.get(id as usize),
            )
        {
            status = format!("{} · {} notes   {status}", region.name, notes.notes);
        }
        let back_label = match &open {
            Some((_, Some(_), ..)) => "Back to region",
            _ => "Back to map",
        };
        let tools = div()
            .absolute()
            .top(px(s.pad_small))
            .right(px(s.pad_small))
            .flex()
            .gap(px(s.small))
            // A press on the buttons is theirs, not a pan.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(open.is_some(), |tools| {
                tools.child(
                    button(&theme, "memory-graph-back", back_label, false).on_click(
                        cx.listener(|this, _, _, cx| {
                            if this.memory.graph.leave_region() {
                                cx.notify();
                            }
                        }),
                    ),
                )
            })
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
        let filter = self.memory.graph_filter.clone();
        let writers = self.memory.graph_writers();
        let chip_style = |active: bool| {
            let (bg, fg) = if active {
                (c.accent.alpha(0.18), c.accent)
            } else {
                (c.raised.alpha(0.0), c.faint)
            };
            (bg, fg)
        };
        let filter_bar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.small))
            .border_b_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            // Session age selector: none / 3d / 7d / 30d / all.
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .child("Sessions:")
                    .children(SessionAge::ALL.into_iter().map(|age| {
                        let active = filter.sessions == age;
                        let (bg, fg) = chip_style(active);
                        div()
                            .id(ElementId::Name(
                                format!("memory-graph-sessions-{}", age.as_str()).into(),
                            ))
                            .px(px(s.small))
                            .py(px(2.0))
                            .rounded(px(theme.radii.button))
                            .cursor_pointer()
                            .bg(hsla(bg))
                            .text_color(hsla(fg))
                            .when(!active, |el| el.hover(|style| style.bg(hsla(c.hover))))
                            .child(age.as_str())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.memory.set_session_age(age);
                                cx.notify();
                            }))
                    })),
            )
            // Bulletin toggle (default off).
            .child({
                let active = filter.bulletin;
                let (bg, fg) = chip_style(active);
                div()
                    .id("memory-graph-bulletin")
                    .px(px(s.small))
                    .py(px(2.0))
                    .rounded(px(theme.radii.button))
                    .cursor_pointer()
                    .bg(hsla(bg))
                    .text_color(hsla(fg))
                    .when(!active, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .child("Bulletin")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.memory.toggle_bulletin();
                        cx.notify();
                    }))
            })
            // Compact inactive status toggle (hide superseded/removed/rejected, default on).
            .child({
                let active = filter.hide_inactive_status;
                let (bg, fg) = chip_style(active);
                div()
                    .id("memory-graph-inactive")
                    .px(px(s.small))
                    .py(px(2.0))
                    .rounded(px(theme.radii.button))
                    .cursor_pointer()
                    .bg(hsla(bg))
                    .text_color(hsla(fg))
                    .when(!active, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .child("Hide inactive")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.memory.toggle_inactive_status();
                        cx.notify();
                    }))
            })
            // Writer filter chips when writers exist.
            .when(!writers.is_empty(), |bar| {
                let all_active = filter.writers.is_empty();
                let (all_bg, all_fg) = chip_style(all_active);
                bar.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(s.tiny))
                        .child("Writer:")
                        .child(
                            div()
                                .id("memory-graph-writer-all")
                                .px(px(s.small))
                                .py(px(2.0))
                                .rounded(px(theme.radii.button))
                                .cursor_pointer()
                                .bg(hsla(all_bg))
                                .text_color(hsla(all_fg))
                                .when(!all_active, |el| {
                                    el.hover(|style| style.bg(hsla(c.hover)))
                                })
                                .child("All")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.memory.clear_writers();
                                    cx.notify();
                                })),
                        )
                        .children(writers.into_iter().map(|writer| {
                            let active = filter.writers.contains(&writer);
                            let (bg, fg) = chip_style(active);
                            let name = writer.clone();
                            div()
                                .id(ElementId::Name(
                                    format!("memory-graph-writer-{writer}").into(),
                                ))
                                .px(px(s.small))
                                .py(px(2.0))
                                .rounded(px(theme.radii.button))
                                .cursor_pointer()
                                .bg(hsla(bg))
                                .text_color(hsla(fg))
                                .when(!active, |el| el.hover(|style| style.bg(hsla(c.hover))))
                                .child(writer)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.memory.toggle_writer(&name);
                                    cx.notify();
                                }))
                        })),
                )
            })
            // Visible count indicator.
            .child(
                div()
                    .ml_auto()
                    .text_color(hsla(c.faint))
                    .child(format!("{visible_total} of {vault_total} visible")),
            );
        // In an open region the legend starts with where the reader is: `vault / region` or
        // `vault / region / sub-region`, with clickable parent segments.
        let path = open.map(|(name, sub_name, ..)| {
            let row = div()
                .flex()
                .items_center()
                .gap(px(s.tiny))
                .child(
                    div()
                        .id("memory-graph-path-vault")
                        .text_color(hsla(c.accent))
                        .cursor_pointer()
                        .child("vault")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.memory.graph.leave_to_map() {
                                cx.notify();
                            }
                        })),
                )
                .child("/");
            match sub_name {
                Some(sub_name) => row
                    .child(
                        div()
                            .id("memory-graph-path-region")
                            .text_color(hsla(c.accent))
                            .cursor_pointer()
                            .child(name)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.memory.graph.leave_region() {
                                    cx.notify();
                                }
                            })),
                    )
                    .child("/")
                    .child(div().text_color(hsla(c.text)).child(sub_name)),
                None => row.child(div().text_color(hsla(c.text)).child(name)),
            }
        });
        let legend = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .pb(px(s.pad_small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .children(path)
            .children(
                folders
                    .into_iter()
                    .filter(|folder| folder != "log")
                    .map(|folder| {
                        let hidden = filter.hidden_folders.contains(&folder);
                        let color = if hidden {
                            c.folder_color(&folder).fade(0.25)
                        } else {
                            c.folder_color(&folder)
                        };
                        let text_color = if hidden {
                            c.faint.fade(0.45)
                        } else {
                            c.faint
                        };
                        let name = folder.clone();
                        div()
                            .id(ElementId::Name(
                                format!("memory-graph-folder-{folder}").into(),
                            ))
                            .flex()
                            .items_center()
                            .gap(px(s.tiny))
                            .cursor_pointer()
                            .text_color(hsla(text_color))
                            .when(hidden, |el| el.line_through())
                            .child(div().size(px(s.status_dot)).rounded_full().bg(hsla(color)))
                            .child(folder)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.memory.toggle_graph_folder(&name);
                                cx.notify();
                            }))
                    }),
            );
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(filter_bar)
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
                    .child(
                        div()
                            .absolute()
                            .right(px(s.pad_small))
                            .bottom(px(s.pad_small))
                            .child(globe::globe(c.accent)),
                    )
                    .child(status)
                    .child(tools)
                    // A press gives the graph the keys, so Escape leaves an open region.
                    .track_focus(&self.graph_focus)
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" && this.memory.graph.leave_region() {
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            // The keys leave the search box, so it stops looking active.
                            this.graph_focus.focus(window, cx);
                            if this.memory_input == super::MemoryInput::Search {
                                this.memory_input = super::MemoryInput::None;
                            }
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

    /// The sidebar card's small map: each folder's coast as a thin line in its colour and the
    /// notes as dots inside it, placed by the biome map (`graph_map`). Nothing moves: there is
    /// no physics, no clock and no animation frame. The map is cached by its key, so a repaint
    /// of the same vault only places the dots again.
    pub(super) fn vault_preview_graph(&self) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let graph = &self.memory.graph;
        let snapshot = match self.memory.snapshot() {
            Some(Ok(snapshot)) if graph.len() > 0 => Some(snapshot),
            _ => None,
        };
        let Some(snapshot) = snapshot else {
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
        };
        let notes = card_notes(snapshot, graph);
        let map = graph.map().cloned().unwrap_or_else(|| {
            CARD_MAPS.with(|cache| {
                cache
                    .borrow_mut()
                    .get(&card_map_input(snapshot.map_seed, &notes))
            })
        });
        let layout = card_layout(&map, &notes);
        let coasts: Vec<(Color, Vec<Vec<Vec2>>)> = layout
            .coasts
            .into_iter()
            .map(|(folder, rings)| (c.folder_color(&folder).alpha(0.7), rings))
            .collect();
        let dots: Vec<(Vec2, f32, Color)> = layout
            .dots
            .iter()
            .map(|dot| {
                let info = &graph.whole_info()[dot.note];
                let mut color = c.folder_color(&info.folder);
                if info.faded {
                    color = color.fade(theme.opacity.missing);
                }
                (dot.at, card_radius(notes[dot.note].score), color)
            })
            .collect();
        let extent = layout.bounds;
        let globe_color = c.accent;
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let fit = Fit::new(extent, [w, h], CARD_MARGIN);
                let mut batches: Vec<EdgeBatch> = Vec::new();
                for (color, rings) in &coasts {
                    for ring in rings {
                        for (i, &from) in ring.iter().enumerate() {
                            let to = ring[(i + 1) % ring.len()];
                            push_edge(
                                &mut batches,
                                *color,
                                EdgeShape {
                                    from: fit.apply(from),
                                    to: fit.apply(to),
                                    start_width: 0.8,
                                    end_width: 0.8,
                                    bow: 0.0,
                                },
                            );
                        }
                    }
                }
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for batch in &batches {
                        if let Some(path) = edge_path(batch, bounds.origin) {
                            window.paint_path(path, hsla(batch.color));
                        }
                    }
                    for (p, radius, color) in &dots {
                        window.paint_quad(
                            fill(disc(bounds.origin, fit.apply(*p), *radius), hsla(*color))
                                .corner_radii(px(*radius)),
                        );
                    }
                    let r = CARD_GLOBE;
                    let at = point(
                        bounds.origin.x + bounds.size.width - px(r + 6.0),
                        bounds.origin.y + px(r + 6.0),
                    );
                    globe::paint(window, at, r, globe_color);
                });
            },
        )
        .size_full()
        .into_any_element()
    }

    /// Builds the graph's Map level once per layout: the notes sorted into regions and each
    /// region's best dots placed. The biome map is the one the physics lays the notes out in
    /// (prepared with the graph, off the UI thread), so lands and nodes share their units.
    fn prepare_map_level(&mut self) {
        let graph = &self.memory.graph;
        let Some(Ok(snapshot)) = self.memory.snapshot() else {
            return;
        };
        let Some(map) = graph.map().cloned() else {
            return;
        };
        if graph.whole_len() == 0 {
            return;
        }
        let stamp = (graph.build_id(), snapshot.map_seed);
        let filter_rev = graph.filter_rev();
        if graph
            .map_level
            .as_ref()
            .is_some_and(|level| level.built_for == stamp && level.filter_rev == filter_rev)
        {
            return;
        }
        // The whole vault's notes, also while a region is open: the Map level is the vault's.
        let cards = card_notes(snapshot, graph);
        let info = graph.whole_info();
        let notes: Vec<MapNote> = cards
            .iter()
            .enumerate()
            .map(|(index, note)| MapNote {
                folder: &note.folder,
                salt: key_hash(&note.key),
                rank: note.rank,
                score: note.score,
                faded: info[index].faded,
            })
            .collect();
        let level = MapLevel::build_visible(
            map,
            &notes,
            graph.whole_visible_mask(),
            stamp,
            filter_rev,
        );
        self.memory.graph.map_level = Some(Rc::new(level));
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
        // The Map level and nested sub-region maps have no note hit-test: a press there pans
        // (and a still click drills into the land under the pointer).
        let node = if graph.level() == Level::Map || graph.is_subregion_map() {
            None
        } else {
            graph.node_at(at)
        };
        match node {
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
                if graph.hover_at(at) {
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
                at: when,
                velocity,
                moved,
                ..
            } => {
                // A still click on a land at the Map level opens that region.
                if moved < CLICK_SLOP && graph.click_map(at) {
                    cx.notify();
                    return;
                }
                // A pan let go while moving keeps gliding.
                let recent = when.elapsed() < Duration::from_millis(80);
                graph
                    .camera
                    .fling(if recent { velocity } else { [0.0, 0.0] });
                graph.hover_at(at);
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

/// What the card needs to know about a note.
#[derive(Clone, Debug, PartialEq)]
struct CardNote {
    /// Stable per-note text; seeds the dot's spot in its region.
    key: String,
    folder: String,
    score: f32,
    /// 0 is the most important note of the vault.
    rank: u32,
}

/// A note's dot, in map (world) units.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CardDot {
    note: usize,
    at: Vec2,
}

/// The card's picture before it is fitted: coasts per folder, the dots and their extent.
#[derive(Clone, Debug, PartialEq)]
struct CardLayout {
    coasts: Vec<(String, Vec<Vec<Vec2>>)>,
    dots: Vec<CardDot>,
    bounds: (Vec2, Vec2),
}

/// The card's facts for every node of the whole graph (also while a region is open). The
/// graph's indices are the snapshot's note order; while one lags the other, the folder and file
/// stem stand in for the path.
fn card_notes(snapshot: &Snapshot, graph: &GraphState) -> Vec<CardNote> {
    let info = graph.whole_info();
    let importance = graph.whole_importance();
    let paths_match = snapshot.notes.len() == info.len();
    info.iter()
        .enumerate()
        .map(|(index, info)| CardNote {
            key: if paths_match {
                snapshot.notes[index].path.clone()
            } else {
                format!("{}/{}", info.folder, info.stem)
            },
            folder: info.folder.to_string(),
            score: importance.score_of(index),
            rank: importance.rank_of(index),
        })
        .collect()
}

/// The map's input for a vault: one category per folder, weighted by its notes' importance.
/// The same as the graph's Map level uses (`map_level::map_input`), so both share one map.
fn card_map_input(seed: u64, notes: &[CardNote]) -> MapInput {
    let notes: Vec<MapNote> = notes
        .iter()
        .map(|note| MapNote {
            folder: &note.folder,
            salt: 0,
            rank: note.rank,
            score: note.score,
            faded: false,
        })
        .collect();
    map_input(seed, &notes)
}

/// FNV-1a over a note's key.
fn key_hash(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Coasts and dots for the notes on the map. Pure: the same map and notes give the same
/// picture. A note whose folder has no land is left out. Within a folder the most important
/// notes land near the region's core, the least near its coast.
fn card_layout(map: &BiomeMap, notes: &[CardNote]) -> CardLayout {
    let mut by_region: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
    for (index, note) in notes.iter().enumerate() {
        if let Some(region) = map.region(&note.folder) {
            by_region.entry(region).or_default().push(index);
        }
    }
    let mut dots = Vec::with_capacity(notes.len());
    for (region, members) in &mut by_region {
        members.sort_by_key(|&i| (notes[i].rank, i));
        let last = members.len().saturating_sub(1).max(1) as f32;
        for (place, &note) in members.iter().enumerate() {
            let at = map.spawn(*region, key_hash(&notes[note].key), place as f32 / last);
            dots.push(CardDot { note, at });
        }
    }
    dots.sort_by_key(|dot| dot.note);
    let mut coasts = Vec::new();
    let mut lo = [f32::MAX; 2];
    let mut hi = [f32::MIN; 2];
    let mut grow = |p: Vec2| {
        for axis in 0..2 {
            lo[axis] = lo[axis].min(p[axis]);
            hi[axis] = hi[axis].max(p[axis]);
        }
    };
    for region in by_region
        .keys()
        .filter_map(|&id| map.regions.get(id as usize))
    {
        region.contours.iter().flatten().for_each(|&p| grow(p));
        coasts.push((region.name.clone(), region.contours.clone()));
    }
    dots.iter().for_each(|dot| grow(dot.at));
    let bounds = if coasts.is_empty() && dots.is_empty() {
        ([0.0; 2], [0.0; 2])
    } else {
        (lo, hi)
    };
    CardLayout {
        coasts,
        dots,
        bounds,
    }
}

/// Uniform scale and offset that centre a box of map units in a card, keeping a margin.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fit {
    scale: f32,
    /// Card position of the map's origin.
    offset: Vec2,
}

impl Fit {
    fn new(bounds: (Vec2, Vec2), card: Vec2, margin: f32) -> Self {
        let (lo, hi) = bounds;
        let span = [(hi[0] - lo[0]).max(1.0), (hi[1] - lo[1]).max(1.0)];
        let room = [
            (card[0] - 2.0 * margin).max(1.0),
            (card[1] - 2.0 * margin).max(1.0),
        ];
        let scale = (room[0] / span[0]).min(room[1] / span[1]);
        let mid = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5];
        Self {
            scale,
            offset: [
                card[0] * 0.5 - mid[0] * scale,
                card[1] * 0.5 - mid[1] * scale,
            ],
        }
    }

    fn apply(&self, p: Vec2) -> Vec2 {
        [
            p[0] * self.scale + self.offset[0],
            p[1] * self.scale + self.offset[1],
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::graph_map::build;

    fn note(key: &str, folder: &str, score: f32, rank: u32) -> CardNote {
        CardNote {
            key: key.into(),
            folder: folder.into(),
            score,
            rank,
        }
    }

    fn vault() -> Vec<CardNote> {
        let mut notes = Vec::new();
        for (f, folder) in ["decisions", "knowledge", "files", "weird"]
            .iter()
            .enumerate()
        {
            for n in 0..12 {
                let rank = (f * 12 + n) as u32;
                let key = format!("{folder}/n{n}.md");
                notes.push(note(&key, folder, 1.0 + n as f32, rank));
            }
        }
        notes
    }

    fn map_of(notes: &[CardNote]) -> BiomeMap {
        build(&card_map_input(7, notes))
    }

    #[test]
    fn card_builds_from_a_map_and_notes() {
        let notes = vault();
        let map = map_of(&notes);
        let layout = card_layout(&map, &notes);
        assert_eq!(layout.dots.len(), notes.len());
        assert_eq!(layout.coasts.len(), 4);
        for dot in &layout.dots {
            let region = map.region(&notes[dot.note].folder).unwrap();
            assert!(map.inside(region, dot.at), "dot outside its region");
        }
        let (lo, hi) = layout.bounds;
        assert!(
            layout
                .dots
                .iter()
                .all(|d| (0..2).all(|a| d.at[a] >= lo[a] && d.at[a] <= hi[a]))
        );
    }

    #[test]
    fn same_input_same_positions() {
        let notes = vault();
        let a = card_layout(&map_of(&notes), &notes);
        let b = card_layout(&map_of(&notes), &notes);
        assert_eq!(a, b);
        assert_eq!(key_hash("a/b.md"), key_hash("a/b.md"));
        assert_ne!(key_hash("a/b.md"), key_hash("a/c.md"));
    }

    #[test]
    fn important_notes_sit_closer_to_the_core_than_the_least() {
        let notes: Vec<CardNote> = (0..40)
            .map(|n| note(&format!("files/{n}.md"), "files", 1.0, n))
            .collect();
        let map = map_of(&notes);
        let layout = card_layout(&map, &notes);
        let core = map.regions[map.region("files").unwrap() as usize].core;
        let dist = |d: &CardDot| ((d.at[0] - core[0]).powi(2) + (d.at[1] - core[1]).powi(2)).sqrt();
        let near: f32 = layout.dots[..5].iter().map(dist).sum();
        let far: f32 = layout.dots[35..].iter().map(dist).sum();
        assert!(near < far);
    }

    #[test]
    fn empty_vault_and_single_region_do_not_break() {
        let map = map_of(&[]);
        let layout = card_layout(&map, &[]);
        assert!(layout.dots.is_empty() && layout.coasts.is_empty());
        let fit = Fit::new(layout.bounds, [200.0, 100.0], 5.0);
        assert!(fit.scale.is_finite() && fit.apply([0.0, 0.0]).iter().all(|v| v.is_finite()));

        let one = vec![note("files/a.md", "files", 1.0, 0)];
        let layout = card_layout(&map_of(&one), &one);
        assert_eq!((layout.dots.len(), layout.coasts.len()), (1, 1));
    }

    #[test]
    fn a_note_in_a_folder_without_land_is_left_out() {
        let notes = vault();
        let map = map_of(&notes[..12]);
        assert_eq!(card_layout(&map, &notes).dots.len(), 12);
    }

    #[test]
    fn fit_keeps_the_drawing_inside_the_card_with_margin() {
        let notes = vault();
        let layout = card_layout(&map_of(&notes), &notes);
        for card in [[200.0, 161.0], [320.0, 90.0], [60.0, 400.0]] {
            let fit = Fit::new(layout.bounds, card, 5.0);
            let (lo, hi) = layout.bounds;
            for p in [lo, hi, [lo[0], hi[1]], [hi[0], lo[1]]] {
                let q = fit.apply(p);
                assert!(q[0] >= 5.0 - 1e-3 && q[0] <= card[0] - 5.0 + 1e-3);
                assert!(q[1] >= 5.0 - 1e-3 && q[1] <= card[1] - 5.0 + 1e-3);
            }
            let mid = fit.apply([(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5]);
            assert!((mid[0] - card[0] * 0.5).abs() < 1e-3);
            assert!((mid[1] - card[1] * 0.5).abs() < 1e-3);
        }
        // A degenerate box still fits.
        let fit = Fit::new(([3.0, 3.0], [3.0, 3.0]), [10.0, 10.0], 5.0);
        assert!(fit.apply([3.0, 3.0]).iter().all(|v| v.is_finite()));
    }
}
