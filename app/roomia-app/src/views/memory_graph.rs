//! The Memory tab's graph view: the element, its pointer handlers and the sidebar preview.
//! The view draws the 3D shape (`graph_scene::shape_scene`); `ROOMIA_GRAPH_2D=1` brings back
//! the 2D graph while the new one is evaluated.

#[cfg(test)]
use std::collections::BTreeMap;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, BoxShadow, ContentMask, Context, ElementId, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, LineCap, LineJoin, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, PathBuilder, PathStyle, Pixels, Point, ScrollEvent, StrokeOptions,
    Styled, canvas, deferred, div, point, prelude::*, px, relative,
};

use super::{
    MOTION_FRAME, RoomiaApp, globe,
    graph_scene::{Frost, POINT_LIMIT, frame_timing, paint_scene, present_timing, set_label_limit},
    widgets::{button, hsla, menu_surface, note as note_message, tip},
};
use crate::state::frame_stats::Drawn;
use crate::state::graph_camera::{
    BUTTON_ZOOM_STEP, GraphCamera, KEY_ZOOM_IN, KEY_ZOOM_OUT, ZOOM_MAX, ZOOM_MIN,
};
use crate::state::graph_filter::{SessionAge, visible_counts};
use crate::state::graph_lens::Lens;
use crate::state::graph_map::{BiomeMap, MapCache, MapInput};
use crate::state::graph_prepare::{CardLimits, ShapeSwitchJob};
use crate::state::graph_shape::GraphShape;
use crate::state::lands::{LEGEND_SLOTS, legend_split};
use crate::state::map_level::{Level, MapLevel, MapNote, map_input};
use crate::state::{
    graph_sim::Vec2,
    memory::{Drag, GRAPH_SHAPES, GraphState, MemoryView, Snapshot, Viewport},
};
use crate::theme::{Color, Theme};

/// User-facing strings for the Memory graph view and sidebar preview, routed through
/// `roomia_i18n::t`.
mod words {
    use roomia_i18n::t;

    pub fn no_notes_to_graph() -> &'static str {
        t("memory_graph.no_notes_to_graph", "No notes to graph.")
    }
    pub fn status_region(
        own: &dyn std::fmt::Display,
        ghosts: &dyn std::fmt::Display,
        links: usize,
        zoom: f32,
    ) -> String {
        t(
            "memory_graph.status_region",
            "{own} notes · {ghosts} linked from other regions · {links} links · {zoom}%",
        )
        .replace("{own}", &own.to_string())
        .replace("{ghosts}", &ghosts.to_string())
        .replace("{links}", &links.to_string())
        .replace("{zoom}", &format!("{zoom:.0}"))
    }
    pub fn status_map(notes: &dyn std::fmt::Display, links: usize, zoom: f32) -> String {
        t(
            "memory_graph.status_map",
            "{notes} notes · {links} links · {zoom}%",
        )
        .replace("{notes}", &notes.to_string())
        .replace("{links}", &links.to_string())
        .replace("{zoom}", &format!("{zoom:.0}"))
    }
    pub fn legend_count(name: &str, notes: usize) -> String {
        t("memory_graph.legend_count", "{name} · {notes} notes")
            .replace("{notes}", &notes.to_string())
            .replace("{name}", name)
    }
    pub fn legend_more(groups: usize, notes: usize) -> String {
        t("memory_graph.legend_more", "+{groups} more · {notes} notes")
            .replace("{groups}", &groups.to_string())
            .replace("{notes}", &notes.to_string())
    }
    pub fn status_hover(region: &str, notes: &dyn std::fmt::Display, status: &str) -> String {
        t(
            "memory_graph.status_hover",
            "{region} · {notes} notes   {status}",
        )
        .replace("{region}", region)
        .replace("{notes}", &notes.to_string())
        .replace("{status}", status)
    }
    pub fn back_to_region() -> &'static str {
        t("memory_graph.back_to_region", "Back to region")
    }
    pub fn back_to_map() -> &'static str {
        t("memory_graph.back_to_map", "Back to map")
    }
    pub fn fit_all() -> &'static str {
        t("memory_graph.fit_all", "Fit all")
    }
    pub fn reset() -> &'static str {
        t("memory_graph.reset", "Reset")
    }
    pub fn sessions() -> &'static str {
        t("memory_graph.sessions", "Sessions:")
    }
    pub fn shape_brain() -> &'static str {
        t("memory_graph.shape_brain", "Brain")
    }
    pub fn shape_world() -> &'static str {
        t("memory_graph.shape_world", "World")
    }
    pub fn shape_galaxy() -> &'static str {
        t("memory_graph.shape_galaxy", "Galaxy")
    }
    pub fn bulletin() -> &'static str {
        t("memory_graph.bulletin", "Bulletin")
    }
    pub fn hide_inactive() -> &'static str {
        t("memory_graph.hide_inactive", "Hide inactive")
    }
    pub fn writer() -> &'static str {
        t("memory_graph.writer", "Writer:")
    }
    pub fn writer_all() -> &'static str {
        t("memory_graph.writer_all", "All")
    }
    pub fn visible_count(visible: &dyn std::fmt::Display, total: &dyn std::fmt::Display) -> String {
        t("memory_graph.visible_count", "{visible} of {total} notes")
            .replace("{visible}", &visible.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn filters() -> &'static str {
        t("memory_graph.filters", "Filters ▾")
    }
    pub fn group_folder() -> &'static str {
        t("memory_graph.group_folder", "Folder")
    }
    pub fn group_agent() -> &'static str {
        t("memory_graph.group_agent", "Agent")
    }
    pub fn group_tip() -> &'static str {
        t("memory_graph.group_tip", "Group by folder or agent")
    }
    pub fn overview() -> &'static str {
        t("memory_graph.overview", "← Overview")
    }
    pub fn overview_tip() -> &'static str {
        t("memory_graph.overview_tip", "Back to overview · Esc")
    }
    pub fn vault() -> &'static str {
        t("memory_graph.vault", "vault")
    }
    pub fn preview_empty() -> &'static str {
        t("memory_graph.preview_empty", "No notes yet")
    }
    pub fn preview_unreadable() -> &'static str {
        t("memory_graph.preview_unreadable", "Vault not readable")
    }
    pub fn preview_reading() -> &'static str {
        t("memory_graph.preview_reading", "Reading vault…")
    }
}

thread_local! {
    /// The card's biome map; the UI thread is the only one that paints.
    static CARD_MAPS: RefCell<MapCache> = RefCell::new(MapCache::default());
}

/// What the sidebar card draws before it falls back to clusters.
pub(super) const CARD_LIMITS: CardLimits = CardLimits {
    point_limit: POINT_LIMIT,
};

/// The page inset of the toolbar, the section information and the gesture line.
const INSET: f32 = 21.0;
/// The legend's height, its top border included.
const LEGEND_HEIGHT: f32 = 45.0;

/// A list the toolbar drops over the graph.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolMenu {
    Group,
    Filters,
}

/// How fast the graph moves: 0 when motion is off (the motion style, the speed, reduced motion
/// or an unfocused window), else the chosen speed.
pub(in crate::views) fn graph_pace() -> f32 {
    if super::widgets::effect() == super::widgets::Effect::Off {
        0.0
    } else {
        super::motion::speed()
    }
}

/// How soon the graph view has to draw again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NextFrame {
    /// Nothing moves: the next change draws it.
    OnChange,
    /// Only the idle spin turns the shape. Every frame draws the whole window and the spin is
    /// slow, so one each [`MOTION_FRAME`] is enough.
    Spin,
    /// The physics, the camera, a morph or a new size: every display frame.
    Display,
}

impl NextFrame {
    fn of(moving: bool, spinning: bool) -> Self {
        if moving {
            Self::Display
        } else if spinning {
            Self::Spin
        } else {
            Self::OnChange
        }
    }
}

/// State local to this graph. Previewing a note never changes the reader's selection.
#[derive(Default)]
pub(super) struct GraphNav {
    pub(super) pose: GraphCamera,
    pub(super) hide_labels: bool,
    pub(super) hide_links: bool,
    shape: Option<GraphShape>,
    paused: bool,
    fit_preview: bool,
    preview_build: u64,
    rock: f32,
    tick: Option<Instant>,
    preview: Option<(String, Instant)>,
    pub(super) section: Option<usize>,
    agents: bool,
    /// The legend's list of the other groups is open.
    more_open: bool,
    /// The toolbar list that is open.
    menu: Option<ToolMenu>,
    pub(super) agent_colors: Option<Rc<Vec<Color>>>,
    colors_for: Option<(u64, std::sync::Weak<Theme>)>,
    pointer: Option<Vec2>,
    pub(super) frost: Rc<super::graph_scene::FrostCache>,
}

impl GraphNav {
    fn select_shape(&mut self, shape: GraphShape) {
        if self.shape != Some(shape) {
            self.shape = Some(shape);
            self.pose = GraphCamera::overview(shape);
            self.section = None;
            self.rock = 0.;
        }
    }

    fn advance(&mut self, shape: GraphShape, hovering: bool) -> bool {
        self.select_shape(shape);
        let pace = graph_pace();
        if self.paused || hovering || pace == 0.0 {
            self.tick = None;
            return false;
        }
        let now = Instant::now();
        if let Some(prev) = self.tick.replace(now) {
            self.pose.advance_spin(
                shape,
                now.duration_since(prev).as_secs_f32().min(0.1) * 1000.,
                pace,
                &mut self.rock,
            );
        }
        true
    }
}

impl RoomiaApp {
    pub(super) fn memory_graph_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let level = self.hardware.effective_level();
        let s = &theme.sizes;
        let c = &theme.colors;
        let flat = flat_graph();
        // The shape shows with no notes at all; it waits only for the vault's first read.
        let waiting = if flat {
            (self.memory.graph.len() == 0).then(words::no_notes_to_graph)
        } else {
            (self.memory.graph.shape_buffer().is_none()).then(words::preview_reading)
        };
        if let Some(message) = waiting {
            self.memory.graph.hide();
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, message))
                .into_any_element();
        }
        // The shape's places are fixed: no physics, and no lens over it.
        if flat {
            self.memory.graph.show();
        }
        self.memory.graph.lens = Lens {
            d: if flat { theme.graph.lens } else { 0.0 },
        };
        self.memory.graph.set_density(theme.graph.density);
        self.memory.graph.set_knobs(*self.auto.knobs());
        set_label_limit(self.auto.knobs().graph_label_limit);
        // The previous paint's cost goes to Auto before the density takes it.
        self.auto.note_graph_ms(self.memory.graph.frame_ms.get());
        self.memory.graph.take_frame_time();
        let next_frame = if flat {
            let moving = self.memory.graph.advance(Instant::now());
            self.prepare_map_level();
            NextFrame::of(moving, false)
        } else {
            if let Some(job) = self.memory.take_shape_switch_job() {
                self.spawn_shape_switch(job, cx);
            }
            let graph = &mut self.memory.graph;
            let nav = &mut self.graph_scene.nav;
            // The frame has already aimed the camera. Keep that orientation on first entry.
            if let Some((path, section)) = graph.entered_note.take() {
                nav.shape = Some(graph.shape());
                nav.paused = true;
                nav.fit_preview = false;
                nav.section = Some(section);
                if nav.preview.as_ref().is_none_or(|(old, _)| old != &path) {
                    nav.preview = Some((path, Instant::now()));
                }
            } else if nav.preview_build != graph.build_id()
                && let Some((path, _)) = &nav.preview
                && graph.focus_on_entry.is_none()
            {
                // Node and region indices can both change when the vault is rebuilt.
                if graph
                    .index_of(path)
                    .and_then(|node| graph.shape_buffer()?.note(node))
                    .is_some()
                {
                    graph.focus_on_entry = Some(path.clone());
                } else {
                    nav.preview = None;
                    nav.section = None;
                }
            }
            nav.preview_build = graph.build_id();
            let pending_focus = graph.focus_on_entry.is_some();
            let graph = &self.memory.graph;
            let spinning = nav.advance(
                self.memory.graph_shape(),
                graph.hover.is_some() || graph.hover_region.is_some(),
            );
            // Resolve writer metadata only on a graph or theme change, never per orbit frame.
            if nav.agents
                && !nav.colors_for.as_ref().is_some_and(|(build, t)| {
                    *build == graph.build_id() && std::ptr::eq(t.as_ptr(), Arc::as_ptr(&theme))
                })
            {
                nav.agent_colors = Some(Rc::new(
                    (0..graph.len())
                        .map(|node| {
                            self.memory
                                .graph_note(node)
                                .and_then(|n| n.note.field("writer"))
                                .map_or(c.neutral, |writer| agent_color(&theme, writer))
                        })
                        .collect(),
                ));
                nav.colors_for = Some((graph.build_id(), Arc::downgrade(&theme)));
            } else if !nav.agents {
                nav.agent_colors = None;
                nav.colors_for = None;
            }
            let moving = self.memory.graph.advance_shape(Instant::now());
            if nav.fit_preview && self.memory.graph.camera.viewport.iter().all(|&n| n > 1.) {
                nav.fit_preview = false;
                self.graph_fit(None);
                NextFrame::Display
            } else {
                NextFrame::of(moving || pending_focus, spinning)
            }
        };
        let graph_state = &self.memory.graph;
        let nodes_moving = graph_state.awake();
        let selected = if flat {
            self.memory.selected_path()
        } else {
            self.graph_scene
                .nav
                .preview
                .as_ref()
                .map(|(path, _)| path.as_str())
        }
        .and_then(|path| graph_state.index_of(path));
        let started = Instant::now();
        // A repaint with nothing changed (the globe's ticker, another part of the window)
        // keeps the scene and the paths it tessellated; panning, zooming, a hover or moving
        // nodes build a new one.
        let budget = graph_state.budget();
        let shape_scene = (!flat)
            .then(|| {
                self.graph_scene
                    .shape_scene(graph_state, selected, &theme, &budget)
            })
            .flatten();
        let scene = shape_scene.unwrap_or_else(|| {
            self.graph_scene
                .scene(graph_state, selected, &theme, &budget)
                .0
        });
        let built = started.elapsed();
        let viewport = graph_state.viewport.clone();
        let frame_ms = graph_state.frame_ms.clone();
        let frame_requested = graph_state.frame_requested.clone();
        let motion_frame = self.motion_frame.clone();
        let drawn = self.fps.is_some().then(|| graph_state.drawn.clone());
        let calls = if flat {
            None
        } else {
            self.graph_scene.callouts()
        };
        let frost = Rc::new(Frost {
            card: Default::default(),
            hint: Default::default(),
            info: Default::default(),
            base: c.base,
            cache: self.graph_scene.nav.frost.clone(),
        });
        let glass = frost.clone();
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
                if let Some(slow) = forced_slow_paint() {
                    std::thread::sleep(slow);
                }
                paint_scene(&scene, calls.as_deref(), &glass, bounds, window, cx);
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
                let next_frame = if resized {
                    NextFrame::Display
                } else {
                    next_frame
                };
                let animate = window.is_visible()
                    && (window.is_window_active() || super::motion::graph_unfocused(level));
                let every_frame = animate && next_frame == NextFrame::Display;
                if every_frame {
                    window.request_animation_frame();
                    frame_requested.set(true);
                } else if animate && next_frame == NextFrame::Spin {
                    // Not `frame_requested`: Auto would read this pace as slow frames.
                    motion_frame.painted(Instant::now() + MOTION_FRAME);
                }
                present_timing(nodes_moving && every_frame, built + painted, cx);
            },
        )
        .absolute()
        .size_full();
        let map_level = graph_state.level() == Level::Map;
        let sub_map_level = graph_state.is_subregion_map();
        // At the Map level (or a large region's sub-region map) a land is a button: it drills in.
        let hovering = if !flat {
            graph_state.hover.is_some() || graph_state.hover_region.is_some()
        } else if map_level || sub_map_level {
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
                open.label.clone(),
                open.sub_name().map(str::to_owned),
                open.own,
                open.ghosts(),
            )
        });
        let mut status = match &open {
            Some((_, _, own, ghosts)) => words::status_region(
                own,
                ghosts,
                graph_state.edges.len(),
                graph_state.camera.zoom * 100.0,
            ),
            None => words::status_map(
                &shown_notes,
                graph_state.edges.len(),
                graph_state.camera.zoom * 100.0,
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
            status = words::status_hover(&region.label, &notes.notes, &status);
        }
        let nav = &self.graph_scene.nav;
        let hint = nav
            .pointer
            .filter(|_| !flat && !dragging)
            .and_then(|[x, y]| {
                let text = graph_state
                    .hover
                    .and_then(|n| graph_state.info.get(n).map(|i| i.stem.to_string()))
                    .or_else(|| {
                        let r = graph_state
                            .shape_buffer()?
                            .regions()
                            .get(graph_state.hover_region? as usize)?;
                        Some(format!("{} · {}", r.label, r.place))
                    })?;
                let w = graph_state.camera.viewport[0];
                Some(
                    glass_panel(&theme, frost.clone(), false)
                        .left(px((x + 12.)
                            .min(w - 5. - (text.chars().count() as f32 * 7. + 18.))
                            .max(6.)))
                        .top(px((y - 34.).max(5.)))
                        .max_w(px((w - 11.).max(1.)))
                        .px(px(8.))
                        .py(px(5.))
                        .text_size(px(12.))
                        .child(text),
                )
            });
        let info_bounds = frost.clone();
        let card = selected
            .filter(|_| !flat)
            .and_then(|node| self.graph_card(node, frost, cx));
        let dock = (!flat).then(|| self.graph_dock(cx));
        let section = nav
            .section
            .and_then(|i| graph_state.shape_buffer()?.regions().get(i));
        let gestures = if section.is_some() {
            "Drag to orbit　·　Scroll to zoom　·　Click a note · Esc for overview　·　Shift + drag to pan"
        } else {
            "Drag to orbit　·　Scroll to zoom　·　Click a section to explore　·　Shift + drag to pan"
        };
        let lands = graph_state.lands.clone();
        let land_colors = c.land_colors(lands.keys());
        let info = div()
            .absolute()
            .top(px(INSET))
            .left(px(INSET))
            .text_size(px(13.))
            .text_color(hsla(c.muted))
            .child(if let Some(region) = section {
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        button(&theme, "graph-overview", words::overview(), false)
                            .tooltip(tip(
                                words::overview_tip().into(),
                                theme.clone(),
                                self.fonts.ui.clone(),
                            ))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.graph_overview();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(
                                land_colors
                                    .get(region.folder_key.as_deref().unwrap_or(&region.label)),
                            ))
                            .child(region.label.clone()),
                    )
                    .child(format!("/ {}", region.place))
            } else {
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(shape_label(self.memory.graph_shape()))
            })
            .child(
                div()
                    .mt(px(5.))
                    .text_size(px(12.))
                    .child(words::visible_count(&visible_total, &vault_total)),
            )
            .child(
                // Prepaint runs before the graph paints, so its labels see these bounds.
                canvas(
                    move |bounds, _, _| info_bounds.info.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            );
        let back_label = match &open {
            Some((_, Some(_), ..)) => words::back_to_region(),
            _ => words::back_to_map(),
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
                    button(&theme, "memory-graph-back", back_label, false).on_click(cx.listener(
                        |this, _, _, cx| {
                            if this.memory.graph.leave_region() {
                                cx.notify();
                            }
                        },
                    )),
                )
            })
            .child(
                button(&theme, "memory-graph-fit", words::fit_all(), false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory.graph.camera.fit();
                        cx.notify();
                    },
                )),
            )
            .child(
                button(&theme, "memory-graph-reset", words::reset(), false).on_click(cx.listener(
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
        let globe_lands = self
            .memory
            .graph
            .map()
            .map(|map| globe::lands_of(map, |land| land_colors.get(land)))
            .unwrap_or_default();
        let toolbar = self.graph_toolbar(cx);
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
                        .child(words::vault())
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
        // The groups of the legend: the largest beside each other, the others behind one entry.
        let groups: Vec<String> = folders
            .into_iter()
            .filter(|folder| !nav.agents && folder != "log")
            .collect();
        let counts: Vec<usize> = groups.iter().map(|folder| lands.count(folder)).collect();
        let (listed, others) = legend_split(&counts, LEGEND_SLOTS);
        // A folder past the last region shares one, which is where its entry leads.
        let region_of = |folder: &str| {
            graph_state.shape_buffer().and_then(|b| {
                b.regions()
                    .iter()
                    .position(|r| r.members.iter().any(|m| m.folder_key == folder))
            })
        };
        // In the bar a group's count is in its tooltip; the list of the others shows it.
        let land_entry = |folder: &str, listed_below: bool, cx: &mut Context<Self>| {
            let hidden = filter.hides_land(folder);
            let target = region_of(folder);
            let active = target.is_some() && target == nav.section;
            let color = land_colors.get(folder);
            let color = if hidden { color.fade(0.25) } else { color };
            let text_color = if hidden { c.faint.fade(0.45) } else { c.faint };
            let name = folder.to_owned();
            div()
                .id(ElementId::Name(
                    format!("memory-graph-folder-{folder}").into(),
                ))
                .flex()
                .items_center()
                .flex_none()
                .gap(px(6.))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(theme.radii.button))
                .hover(|el| el.bg(hsla(c.hover)))
                .cursor_pointer()
                .text_color(hsla(text_color))
                .when(hidden, |el| el.line_through())
                .when(active, |el| el.bg(hsla(c.hover)).text_color(hsla(c.text)))
                .child(div().size(px(6.)).rounded_full().bg(hsla(color)))
                .child(lands.name(folder))
                .map(|el| {
                    if listed_below {
                        el.child(
                            div()
                                .text_color(hsla(c.faint.fade(0.7)))
                                .child(lands.count(folder).to_string()),
                        )
                    } else {
                        el.tooltip(tip(
                            words::legend_count(&lands.name(folder), lands.count(folder)).into(),
                            theme.clone(),
                            self.fonts.ui.clone(),
                        ))
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.graph_scene.nav.more_open = false;
                    if flat || hidden || target.is_none() {
                        this.memory.toggle_graph_folder(&name);
                    } else if active {
                        this.graph_overview();
                    } else {
                        this.graph_scene.nav.section = target;
                        this.graph_scene.nav.preview = None;
                        this.graph_fit(None);
                    }
                    cx.notify();
                }))
        };
        let legend_bar = div()
            .id("graph-legend")
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .overflow_x_scroll()
            .gap(px(4.))
            .child(
                div()
                    .id("graph-all")
                    .cursor_pointer()
                    .flex_none()
                    .rounded(px(theme.radii.button))
                    .px(px(8.))
                    .py(px(5.))
                    .when(
                        filter.writers.is_empty()
                            && filter.hidden_folders.is_empty()
                            && section.is_none(),
                        |el| el.bg(hsla(c.hover)).text_color(hsla(c.text)),
                    )
                    .hover(|el| el.bg(hsla(c.hover)))
                    .child(words::writer_all())
                    .on_click(cx.listener(|this, _, _, cx| {
                        // Both groupings, so nothing stays hidden behind the other's legend.
                        this.memory.clear_writers();
                        let hidden = this.memory.graph_filter.hidden_folders.clone();
                        for folder in hidden {
                            this.memory.toggle_graph_folder(&folder);
                        }
                        if !flat_graph() {
                            this.graph_overview();
                        }
                        cx.notify();
                    })),
            )
            .children(path)
            .when(nav.agents, |bar| {
                bar.children(writers.iter().enumerate().map(|(i, writer)| {
                    let name = writer.clone();
                    let active = filter.writers.contains(writer);
                    div()
                        .id(("graph-agent", i))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(8.))
                        .py(px(5.))
                        .flex_none()
                        .cursor_pointer()
                        .rounded(px(theme.radii.button))
                        .when(active, |el| el.bg(hsla(c.hover)).text_color(hsla(c.text)))
                        .hover(|el| el.bg(hsla(c.hover)))
                        .child(
                            div()
                                .size(px(6.))
                                .rounded_full()
                                .bg(hsla(agent_color(&theme, writer))),
                        )
                        .child(writer.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.memory.toggle_writer(&name);
                            cx.notify();
                        }))
                }))
            })
            .children(listed.iter().map(|&i| land_entry(&groups[i], false, cx)));
        let more = (!others.is_empty()).then(|| {
            let open = nav.more_open;
            let notes = others.iter().map(|&i| counts[i]).sum();
            let active = nav.section.is_some()
                && others.iter().any(|&i| region_of(&groups[i]) == nav.section);
            div()
                .relative()
                .flex_none()
                .child(
                    div()
                        .id("graph-legend-more")
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(theme.radii.button))
                        .cursor_pointer()
                        .hover(|el| el.bg(hsla(c.hover)))
                        .when(open || active, |el| {
                            el.bg(hsla(c.hover)).text_color(hsla(c.text))
                        })
                        .child(words::legend_more(others.len(), notes))
                        // On the press, so it wins over the list closing on a press outside it.
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.graph_scene.nav.more_open = !open;
                                cx.notify();
                            }),
                        ),
                )
                .when(open, |el| {
                    let list = menu_surface(&theme)
                        .id("graph-legend-more-list")
                        .absolute()
                        .bottom(relative(1.))
                        .right_0()
                        .mb(px(s.tiny))
                        .max_h(px(s.top_menu_max_height))
                        .overflow_y_scroll()
                        .occlude()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.graph_scene.nav.more_open = false;
                            cx.notify();
                        }))
                        .children(others.iter().map(|&i| land_entry(&groups[i], true, cx)));
                    el.child(deferred(list).with_priority(1))
                })
        });
        let legend = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .h(px(LEGEND_HEIGHT))
            .px(px(s.gap))
            .border_t_1()
            .border_color(hsla(c.line))
            .text_size(px(12.))
            .text_color(hsla(c.faint))
            .child(legend_bar)
            .children(more);
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(toolbar)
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
                    .when(flat, |el| {
                        el.child(
                            div()
                                .absolute()
                                .right(px(s.pad_small))
                                .bottom(px(s.pad_small))
                                .child(globe::globe(c.muted, globe_lands)),
                        )
                        .child(status)
                        .child(tools)
                    })
                    .when(!flat, |el| {
                        el.child(info).child(
                            div()
                                .absolute()
                                .bottom(px(12.))
                                .left(px(INSET))
                                .text_size(px(12.))
                                .text_color(hsla(c.muted))
                                .child(gestures),
                        )
                    })
                    .children(dock)
                    .children(hint)
                    .children(card)
                    .children((!flat).then(|| self.graph_find_list(cx)).flatten())
                    .on_hover(cx.listener(|this, over: &bool, _, cx| {
                        if !*over && this.graph_scene.nav.pointer.take().is_some() {
                            this.memory.graph.hover = None;
                            this.memory.graph.hover_region = None;
                            cx.notify();
                        }
                    }))
                    // A press gives the graph the keys, so Escape leaves an open region.
                    .track_focus(&self.graph_focus)
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        let key = &event.keystroke;
                        if key.key == "escape" && this.graph_scene.nav.menu.take().is_some() {
                            // Escape closes the toolbar's list before it leaves a level.
                        } else if flat_graph() {
                            match key.key.as_str() {
                                "home" => this.memory.graph.camera.fit(),
                                "escape" if this.memory.graph.leave_region() => {}
                                _ => return,
                            }
                        } else {
                            if key.modifiers.control || key.modifiers.platform || key.modifiers.alt
                            {
                                return;
                            }
                            let nav = &mut this.graph_scene.nav;
                            let cam = &mut this.memory.graph.camera;
                            match key.key.as_str() {
                                "escape" | "0" => this.graph_overview(),
                                "f" | "home" => this.graph_fit(None),
                                "+" | "=" | "-" => {
                                    let factor = if key.key == "-" {
                                        KEY_ZOOM_OUT
                                    } else {
                                        KEY_ZOOM_IN
                                    };
                                    cam.zoom_at(cam.viewport.map(|v| v * 0.5), factor);
                                    cam.limit_zoom(ZOOM_MIN, ZOOM_MAX);
                                }
                                arrow => {
                                    let (yaw, pitch) = match arrow {
                                        "left" => (-1, 0),
                                        "right" => (1, 0),
                                        "up" => (0, 1),
                                        "down" => (0, -1),
                                        _ => return,
                                    };
                                    cam.pan_by([0., 0.]);
                                    nav.pose.orbit_key(yaw, pitch);
                                }
                            }
                            this.graph_scene.nav.paused = true;
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            // The keys leave the search box, so it stops looking active.
                            this.graph_focus.focus(window, cx);
                            if matches!(
                                this.memory_input,
                                super::MemoryInput::Search | super::MemoryInput::GraphFinder
                            ) {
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
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                        this.graph_scroll(event, window.viewport_size(), cx);
                    })),
            )
            .child(legend)
            .into_any_element()
    }

    /// The graph's one toolbar: the shape, Find a note, the grouping and the filters.
    fn graph_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let flat = flat_graph();
        let nav = &self.graph_scene.nav;
        let filter = &self.memory.graph_filter;
        let active_shape = self.memory.graph_shape();
        // The flat map has no shape, no grouping and no point to aim a search at.
        let shapes = (!flat).then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .p(px(3.0))
                .rounded(px(theme.radii.pill))
                .bg(hsla(c.sidebar))
                .children(GRAPH_SHAPES.into_iter().map(|shape| {
                    let active = active_shape == shape;
                    let (bg, fg) = if active {
                        (c.hover, c.ink)
                    } else {
                        (c.raised.alpha(0.0), c.muted)
                    };
                    div()
                        .id(shape_id(shape))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(theme.radii.button))
                        .cursor_pointer()
                        .text_size(px(12.))
                        .bg(hsla(bg))
                        .text_color(hsla(fg))
                        .when(!active, |el| {
                            el.hover(|style| style.bg(hsla(c.hover.alpha(0.6))))
                        })
                        .child(shape_icon(shape, fg))
                        .child(shape_label(shape))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(job) = this.memory.set_graph_shape(shape) {
                                this.spawn_shape_switch(job, cx);
                            }
                            cx.notify();
                        }))
                }))
        });
        let grouped = !flat && (nav.agents || !self.memory.graph_writers().is_empty());
        let group = grouped.then(|| {
            let label = if nav.agents {
                words::group_agent()
            } else {
                words::group_folder()
            };
            let trigger = button(&theme, "graph-group", format!("{label} ▾"), false).tooltip(tip(
                words::group_tip().into(),
                theme.clone(),
                self.fonts.ui.clone(),
            ));
            self.graph_tool_menu(ToolMenu::Group, trigger, false, cx)
        });
        let filtered = filter.sessions != SessionAge::None
            || filter.bulletin
            || !filter.hide_inactive_status
            || (flat && !filter.writers.is_empty());
        let filters = button(&theme, "graph-filters", words::filters(), false);
        div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(px(50.))
            .gap(px(7.))
            .px(px(INSET))
            .py(px(10.))
            .border_b_1()
            .border_color(hsla(c.line))
            .text_size(px(13.))
            .text_color(hsla(c.muted))
            .children(shapes)
            .child(div().flex_1().min_w_0())
            .when(!flat, |bar| bar.child(self.graph_find_box(cx)))
            .children(group)
            .child(self.graph_tool_menu(ToolMenu::Filters, filters, filtered, cx))
            .into_any_element()
    }

    /// A toolbar button and, while it is open, the list under it.
    fn graph_tool_menu(
        &self,
        menu: ToolMenu,
        trigger: gpui::Stateful<gpui::Div>,
        marked: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let open = self.graph_scene.nav.menu == Some(menu);
        let list = open.then(|| {
            let id = match menu {
                ToolMenu::Group => "graph-group-list",
                ToolMenu::Filters => "graph-filters-list",
            };
            let list = menu_surface(&theme)
                .id(id)
                .absolute()
                .top(relative(1.))
                .right_0()
                .mt(px(s.tiny))
                .gap(px(s.tiny))
                .occlude()
                .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                    // Another button's press may already have opened its own list.
                    if this.graph_scene.nav.menu == Some(menu) {
                        this.graph_scene.nav.menu = None;
                        cx.notify();
                    }
                }));
            let list = match menu {
                ToolMenu::Group => list.children([false, true].map(|agents| {
                    let active = self.graph_scene.nav.agents == agents;
                    div()
                        .id(("graph-group-by", usize::from(agents)))
                        .map(|el| chip(el, &theme, active, chip_colors(&theme, active)))
                        .child(if agents {
                            words::group_agent()
                        } else {
                            words::group_folder()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let nav = &mut this.graph_scene.nav;
                            nav.menu = None;
                            nav.more_open = false;
                            if nav.agents != agents {
                                nav.agents = agents;
                                this.memory.clear_writers();
                            }
                            cx.notify();
                        }))
                })),
                ToolMenu::Filters => list.child(self.graph_filter_list(cx)),
            };
            deferred(list).with_priority(1)
        });
        div()
            .relative()
            .flex_none()
            .child(
                trigger
                    .when(open || marked, |el| {
                        el.bg(hsla(c.hover)).text_color(hsla(c.text))
                    })
                    // On the press, so it wins over the list closing on a press outside it.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.graph_scene.nav.menu = (!open).then_some(menu);
                            cx.notify();
                        }),
                    ),
            )
            .children(list)
            .into_any_element()
    }

    /// The filters that the legend does not hold.
    fn graph_filter_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let filter = &self.memory.graph_filter;
        // The flat map has no grouping, so its writers are picked here.
        let writers = flat_graph()
            .then(|| self.memory.graph_writers())
            .filter(|writers| !writers.is_empty());
        let row = || div().flex().flex_wrap().items_center().gap(px(s.tiny));
        div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            // Session age selector: none / 3d / 7d / 30d / all.
            .child(
                row()
                    .child(words::sessions())
                    .children(SessionAge::ALL.into_iter().map(|age| {
                        let active = filter.sessions == age;
                        div()
                            .id(ElementId::Name(
                                format!("memory-graph-sessions-{}", age.as_str()).into(),
                            ))
                            .map(|el| chip(el, &theme, active, chip_colors(&theme, active)))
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
                div()
                    .id("memory-graph-bulletin")
                    .map(|el| chip(el, &theme, active, chip_colors(&theme, active)))
                    .child(words::bulletin())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.memory.toggle_bulletin();
                        cx.notify();
                    }))
            })
            // Inactive status toggle (hide superseded/removed/rejected, default on).
            .child({
                let active = filter.hide_inactive_status;
                div()
                    .id("memory-graph-inactive")
                    .map(|el| chip(el, &theme, active, chip_colors(&theme, active)))
                    .child(words::hide_inactive())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.memory.toggle_inactive_status();
                        cx.notify();
                    }))
            })
            .when_some(writers, |list, writers| {
                let all = filter.writers.is_empty();
                list.child(
                    row()
                        .child(words::writer())
                        .child(
                            div()
                                .id("memory-graph-writer-all")
                                .map(|el| chip(el, &theme, all, chip_colors(&theme, all)))
                                .child(words::writer_all())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.memory.clear_writers();
                                    cx.notify();
                                })),
                        )
                        .children(writers.iter().cloned().map(|writer| {
                            let active = filter.writers.contains(&writer);
                            let name = writer.clone();
                            div()
                                .id(ElementId::Name(
                                    format!("memory-graph-writer-{writer}").into(),
                                ))
                                .map(|el| chip(el, &theme, active, chip_colors(&theme, active)))
                                .child(writer)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.memory.toggle_writer(&name);
                                    cx.notify();
                                }))
                        })),
                )
            })
            .into_any_element()
    }

    pub(super) fn open_preview_graph(&mut self, section: Option<usize>) {
        self.memory.set_view(MemoryView::Graph);
        if flat_graph() {
            if let Some(id) = section.and_then(|i| u8::try_from(i).ok()) {
                self.memory.graph.open_region(id);
            }
            return;
        }
        self.memory.graph.click += 1;
        let nav = &mut self.graph_scene.nav;
        nav.select_shape(self.memory.graph_shape());
        nav.preview = None;
        nav.section = section;
        // The first visit has no graph viewport until the canvas has laid out.
        nav.fit_preview = section.is_some();
        if section.is_none() {
            nav.pose = GraphCamera::overview(self.memory.graph_shape());
            let camera = &mut self.memory.graph.camera;
            if graph_pace() == 0.0 {
                camera.center = [0., 0.];
                camera.zoom = 1.;
            }
            camera.fit();
        }
    }

    pub(super) fn vault_preview_graph(
        &self,
        hot: Option<usize>,
        preview: Rc<RefCell<globe::Preview>>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let graph = &self.memory.graph;
        let buffer = graph.shape_buffer().filter(|_| !flat_graph()).cloned();
        let snapshot = match self.memory.snapshot() {
            Some(Ok(snapshot)) if buffer.is_some() || (flat_graph() && graph.len() > 0) => {
                Some(snapshot)
            }
            _ => None,
        };
        let Some(snapshot) = snapshot else {
            preview.borrow_mut().hits.clear();
            let text = match self.memory.snapshot() {
                Some(Ok(_)) if graph.len() == 0 => words::preview_empty(),
                Some(Err(_)) => words::preview_unreadable(),
                _ => words::preview_reading(),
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
        let lands = if let Some(buffer) = &buffer {
            preview.borrow_mut().lands(buffer, &theme, || {
                let keys = buffer
                    .regions()
                    .iter()
                    .map(|region| region.folder_key.as_deref().unwrap_or(&region.label));
                let colors = if graph.lands.keys().next().is_some() {
                    c.land_colors(graph.lands.keys())
                } else {
                    c.land_colors(keys.clone())
                };
                buffer
                    .regions()
                    .iter()
                    .zip(keys)
                    .map(|(region, key)| globe::Land {
                        name: key.to_owned(),
                        label: region.label.clone(),
                        color: colors.get(key),
                    })
                    .collect()
            })
        } else {
            let map = card_map(graph.map(), || {
                card_map_input(snapshot.map_seed, &card_notes(snapshot, graph))
            });
            let land_colors = c.land_colors(map.regions.iter().map(|region| region.name.as_str()));
            globe::lands_of(&map, |land| land_colors.get(land))
        };
        let muted = c.muted;
        let label = hot.and_then(|hot| lands.get(hot)).map(|land| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(6.))
                .flex()
                .justify_center()
                .child(
                    div()
                        .px(px(9.))
                        .py(px(4.))
                        .rounded(px(9.))
                        .bg(hsla(c.raised))
                        .text_color(hsla(c.text))
                        .whitespace_nowrap()
                        .child(land.label.clone()),
                )
        });
        let painted = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
                    preview.borrow_mut().paint(
                        window,
                        bounds,
                        muted,
                        &lands,
                        hot,
                        buffer.as_ref().map(|b| &b.placement.cloud),
                    );
                });
            },
        )
        .size_full();
        div()
            .size_full()
            .relative()
            .child(painted)
            .children(label)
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
        let level =
            MapLevel::build_visible(map, &notes, graph.whole_visible_mask(), stamp, filter_rev);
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
        let flat = flat_graph();
        if !flat {
            self.graph_scene.nav.paused = true;
            self.memory.graph.click += 1;
        }
        if !flat
            && event.click_count >= 2
            && let Some(point) = self
                .graph_scene
                .shape_note_at(at)
                .and_then(|node| self.graph_scene.shape_note_point(node))
        {
            // A double click centres the note; the pending single click is dropped.
            let graph = &mut self.memory.graph;
            graph.click += 1;
            graph.drag = Drag::None;
            graph.camera.center_on(graph.camera.to_world(point));
            cx.notify();
            return;
        }
        let graph = &mut self.memory.graph;
        // The Map level and nested sub-region maps have no note hit-test: a press there pans
        // (and a still click drills into the land under the pointer). Nor has the shape a
        // note to hold: a press on it pans, and a still click opens the note.
        let node = if !flat || graph.level() == Level::Map || graph.is_subregion_map() {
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
                if flat_graph() || event.modifiers.shift {
                    graph.camera.pan_by(delta);
                } else {
                    self.graph_scene.nav.pose.orbit_drag(delta[0], delta[1]);
                    if let Drag::Pan { velocity, .. } = &mut graph.drag {
                        *velocity = [0., 0.];
                    }
                }
                cx.notify();
            }
            Drag::None => {
                if self.graph_hover(at) {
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
                // A still click opens the note on the shape, or in the 2D graph the region
                // of a land at the Map level.
                let still = moved < CLICK_SLOP;
                if still && flat_graph() && graph.click_map(at) {
                    cx.notify();
                    return;
                }
                // A pan let go while moving keeps gliding.
                let recent = when.elapsed() < Duration::from_millis(80);
                graph
                    .camera
                    .fling(if recent { velocity } else { [0.0, 0.0] });
                self.graph_hover(at);
                if still && !flat_graph() {
                    if let Some(node) = self.graph_scene.shape_note_at(at) {
                        self.graph_click(node, cx);
                    } else if let Some(region) = self.graph_scene.shape_region_at(at) {
                        self.graph_scene.nav.section = Some(region as usize);
                        self.graph_scene.nav.preview = None;
                        self.graph_fit(None);
                    } else {
                        self.graph_scene.nav.preview = None;
                    }
                }
            }
            Drag::None => return,
        }
        cx.notify();
    }

    fn graph_overlay_move(
        &mut self,
        _: &MouseMoveEvent,
        _: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.memory.graph.drag, Drag::None) {
            if self.graph_scene.nav.pointer.take().is_some() {
                self.memory.graph.hover = None;
                self.memory.graph.hover_region = None;
                cx.notify();
            }
            cx.stop_propagation();
        }
    }

    /// Updates the hover for the pointer at `at`. Returns whether it changed.
    fn graph_hover(&mut self, at: Vec2) -> bool {
        if flat_graph() {
            return self.memory.graph.hover_at(at);
        }
        let node = self.graph_scene.shape_note_at(at);
        let region = match node {
            Some(_) => None,
            None => self.graph_scene.shape_region_at(at),
        };
        let graph = &mut self.memory.graph;
        let moved = self.graph_scene.nav.pointer.replace(at) != Some(at);
        let changed = node != graph.hover
            || region != graph.hover_region
            || (moved && (node.is_some() || region.is_some()));
        graph.hover = node;
        graph.hover_region = region;
        changed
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
                if flat_graph() {
                    app.memory.select(&path);
                } else {
                    let node = app.memory.graph.index_of(&path);
                    app.graph_scene.nav.preview = Some((path, Instant::now()));
                    app.graph_scene.nav.section = app
                        .memory
                        .graph
                        .shape_buffer()
                        .and_then(|b| b.note(node?))
                        .map(|n| n.region as usize);
                }
                app.memory_input = super::MemoryInput::None;
                cx.notify();
            });
        })
        .detach();
    }

    fn graph_scroll(
        &mut self,
        event: &ScrollEvent,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let at = self.graph_point(event.position);
        let delta = event.delta.pixel_delta(px(16.0), viewport);
        let amount = f32::from(delta.y);
        if amount == 0.0 {
            return;
        }
        // About 15% per wheel notch; trackpads give smaller steps.
        // The anchor is the pointer before the lens, so the world point under it stays there.
        let graph = &mut self.memory.graph;
        let anchor = graph.lens.inverse(graph.camera.viewport, at);
        graph.camera.zoom_at(anchor, (amount * 0.0087).exp());
        if !flat_graph() {
            self.graph_scene.nav.paused = true;
            graph.camera.limit_zoom(ZOOM_MIN, ZOOM_MAX);
        }
        cx.notify();
    }

    /// Re-projects the current vault onto the chosen 3D shape off the UI thread and swaps the
    /// buffer in on completion, dropping the retired buffer off the UI thread.
    fn spawn_shape_switch(&mut self, job: ShapeSwitchJob, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move { job.run() })
                .await;
            let retired = this.update(cx, |app, cx| {
                let retired = app.memory.apply_shape_switch(built);
                cx.notify();
                retired
            });
            if let Ok(Some(retired)) = retired {
                cx.background_executor()
                    .spawn(async move { drop(retired) })
                    .detach();
            }
        })
        .detach();
    }
}

fn agent_color(theme: &Theme, writer: &str) -> Color {
    let color = theme.tint(writer.trim());
    if color == theme.colors.neutral {
        theme.colors.folder_color(writer)
    } else {
        color
    }
}

fn glass_panel(theme: &Theme, frost: Rc<Frost>, card: bool) -> gpui::Div {
    let c = &theme.colors;
    div()
        .absolute()
        .max_h(relative(0.92))
        .rounded(px(theme.radii.card))
        .border_1()
        .border_color(hsla(c.strong))
        .bg(hsla(c.raised.alpha(0.94)))
        .shadow(vec![
            BoxShadow::new(px(0.), px(12.), hsla(c.scrim)).blur_radius(px(36.)),
        ])
        .child(
            canvas(
                move |bounds, _, _| {
                    if card {
                        frost.card.set(Some(bounds));
                    } else {
                        frost.hint.set(Some(bounds));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        )
}

#[derive(Clone, Copy)]
enum GraphIcon {
    Play,
    Pause,
    Plus,
    Minus,
    Fit,
    Labels,
    Links,
    Close,
    Arrow,
}

fn graph_icon(icon: GraphIcon, side: f32, color: Color) -> AnyElement {
    use GraphIcon::*;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let at = |x, y| bounds.origin + point(px(x * side / 24.), px(y * side / 24.));
            let width = 1.7 * side / 24.;
            let mut path =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            let mut line = |pts: &[(f32, f32)]| {
                path.move_to(at(pts[0].0, pts[0].1));
                for &(x, y) in &pts[1..] {
                    path.line_to(at(x, y));
                }
            };
            match icon {
                Play => line(&[(7., 4.), (7., 20.), (19., 12.), (7., 4.)]),
                Pause => {
                    line(&[(8., 5.), (8., 19.)]);
                    line(&[(16., 5.), (16., 19.)]);
                }
                Plus | Minus => {
                    line(&[(5., 12.), (19., 12.)]);
                    if matches!(icon, Plus) {
                        line(&[(12., 5.), (12., 19.)]);
                    }
                }
                Fit => {
                    line(&[(4., 9.), (4., 4.), (9., 4.)]);
                    line(&[(15., 4.), (20., 4.), (20., 9.)]);
                    line(&[(20., 15.), (20., 20.), (15., 20.)]);
                    line(&[(9., 20.), (4., 20.), (4., 15.)]);
                }
                Labels => {
                    line(&[
                        (13., 5.),
                        (4., 5.),
                        (4., 20.),
                        (8., 18.),
                        (17., 18.),
                        (17., 12.),
                    ]);
                    line(&[
                        (10., 13.),
                        (11., 9.),
                        (18., 2.),
                        (21., 5.),
                        (14., 12.),
                        (10., 13.),
                    ]);
                }
                Links => {
                    for (cx, cy) in [(6., 5.), (18., 8.), (11., 18.)] {
                        let circle: [_; 17] = std::array::from_fn(|i| {
                            let a = i as f32 * std::f32::consts::TAU / 16.;
                            (cx + 3. * a.cos(), cy + 3. * a.sin())
                        });
                        line(&circle);
                    }
                    line(&[(9., 6.), (15., 7.)]);
                    line(&[(7., 8.), (10., 15.)]);
                    line(&[(13., 16.), (17., 11.)]);
                }
                Close => {
                    line(&[(6., 6.), (18., 18.)]);
                    line(&[(6., 18.), (18., 6.)]);
                }
                Arrow => {
                    line(&[(5., 19.), (19., 5.)]);
                    line(&[(6., 5.), (19., 5.), (19., 18.)]);
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, hsla(color));
            }
        },
    )
    .size(px(side))
    .flex_none()
    .into_any_element()
}

impl RoomiaApp {
    fn graph_overview(&mut self) {
        self.memory.graph.focus_on_entry = None;
        self.memory.graph.click += 1;
        self.graph_scene.nav.section = None;
        self.graph_scene.nav.preview = None;
        self.graph_fit(None);
    }

    fn graph_fit(&mut self, node: Option<usize>) {
        let graph = &mut self.memory.graph;
        let Some(buffer) = graph.shape_buffer() else {
            return;
        };
        let nav = &mut self.graph_scene.nav;
        nav.paused = true;
        let viewport = graph.camera.viewport;
        let pose = if let Some(point) = node.and_then(|n| buffer.note(n)) {
            nav.section = Some(point.region as usize);
            nav.pose.zoom = graph.camera.zoom;
            nav.pose
                .focus_point_pose(buffer.shape, viewport, point.position)
        } else if let Some(index) = nav.section.filter(|&i| i < buffer.regions().len()) {
            let points: Vec<_> = buffer
                .region_dots(index)
                .iter()
                .map(|d| d.position)
                .chain(
                    buffer
                        .region_notes(index)
                        .iter()
                        .filter_map(|&i| buffer.note(i).map(|n| n.position)),
                )
                .collect();
            nav.pose.fit_section_pose(buffer.shape, viewport, &points)
        } else {
            GraphCamera::overview(buffer.shape)
        };
        nav.pose = pose;
        let center = [-pose.x / pose.zoom, -pose.y / pose.zoom];
        if graph_pace() == 0.0 {
            graph.camera.center = center;
            graph.camera.zoom = pose.zoom;
        }
        graph.camera.glide_to(center, pose.zoom);
    }

    fn graph_dock(&self, cx: &mut Context<Self>) -> AnyElement {
        use GraphIcon::*;
        let theme = &self.theme;
        let c = &theme.colors;
        let nav = &self.graph_scene.nav;
        let spin = !nav.paused && graph_pace() > 0.0;
        let actions = [
            (
                if spin { Pause } else { Play },
                if graph_pace() > 0.0 {
                    "Toggle rotation"
                } else {
                    "Rotation off · Motion settings"
                },
                false,
            ),
            (Plus, "Zoom in", false),
            (Minus, "Zoom out", false),
            (Fit, words::fit_all(), false),
            (
                Labels,
                if nav.hide_labels {
                    "Show labels"
                } else {
                    "Hide labels"
                },
                !nav.hide_labels,
            ),
            (
                Links,
                if nav.hide_links {
                    "Show links"
                } else {
                    "Hide links"
                },
                !nav.hide_links,
            ),
        ];
        let mut dock = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(3.))
            .p(px(5.))
            .rounded(px(theme.radii.card))
            .bg(hsla(c.raised))
            .border_1()
            .border_color(hsla(c.line))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(cx.listener(Self::graph_overlay_move))
            .on_scroll(|_, _, cx| cx.stop_propagation());
        for (i, (icon, title, selected)) in actions.into_iter().enumerate() {
            if i == 2 {
                dock = dock.child(
                    div()
                        .text_size(px(10.))
                        .line_height(px(14.2))
                        .text_color(hsla(c.muted))
                        .child(format!("{:.0}%", self.memory.graph.camera.zoom * 100.)),
                );
            }
            dock = dock.child(
                div()
                    .id(("graph-action", i))
                    .cursor_pointer()
                    .p(px(6.))
                    .rounded(px(theme.radii.button))
                    .when(selected, |el| el.bg(hsla(c.hover)))
                    .hover(|el| el.bg(hsla(c.hover)))
                    .tooltip(tip(title.into(), theme.clone(), self.fonts.ui.clone()))
                    .child(graph_icon(
                        icon,
                        16.,
                        if selected { c.text } else { c.muted },
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let nav = &mut this.graph_scene.nav;
                        match icon {
                            Play | Pause => nav.paused = matches!(icon, Pause),
                            Plus | Minus => {
                                nav.paused = true;
                                let cam = &mut this.memory.graph.camera;
                                cam.zoom_at(
                                    cam.viewport.map(|v| v * 0.5),
                                    if matches!(icon, Plus) {
                                        BUTTON_ZOOM_STEP
                                    } else {
                                        BUTTON_ZOOM_STEP.recip()
                                    },
                                );
                                cam.limit_zoom(ZOOM_MIN, ZOOM_MAX);
                            }
                            Fit => this.graph_fit(None),
                            Labels => nav.hide_labels = !nav.hide_labels,
                            Links => nav.hide_links = !nav.hide_links,
                            _ => {}
                        }
                        cx.notify();
                    })),
            );
        }
        div()
            .absolute()
            .right(px(15.))
            .h_full()
            .flex()
            .items_center()
            .child(dock)
            .into_any_element()
    }

    fn graph_card(
        &self,
        node: usize,
        frost: Rc<Frost>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = &self.theme;
        let c = &theme.colors;
        let graph = &self.memory.graph;
        let note = self.memory.graph_note(node)?;
        let path = note.path.clone();
        let info = graph.info.get(node)?;
        let buffer = graph.shape_buffer()?;
        let region = buffer.regions().get(buffer.note(node)?.region as usize)?;
        let tint = self
            .graph_scene
            .nav
            .agent_colors
            .as_ref()
            .and_then(|colors| colors.get(node))
            .copied()
            .unwrap_or_else(|| c.land_colors(graph.lands.keys()).get(&info.folder));
        let (_, start) = self.graph_scene.nav.preview.as_ref()?;
        let entering = graph_pace() > 0.0 && super::motion::since(*start) < 420.;
        let t = if entering {
            super::motion::eased(*start, 0., 420., super::motion::SPRING)
        } else {
            1.
        };
        let scale = 0.89 + 0.11 * t;
        let width = 286f32.min(graph.camera.viewport[0] * 0.44);
        let summary = info.title.clone();
        let linked = graph
            .neighbours
            .get(node)
            .into_iter()
            .flatten()
            .filter_map(|&n| {
                let target = self.memory.graph_note(n)?.path.clone();
                let label = graph.info.get(n)?.stem.clone();
                Some(
                    div()
                        .id(("graph-link", n))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .cursor_pointer()
                        .rounded(px(theme.radii.button))
                        .p(px(4.))
                        .hover(|el| el.bg(hsla(c.hover)))
                        .child(graph_icon(GraphIcon::Links, 13., c.muted))
                        .child(div().min_w_0().truncate().child(label))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.graph_scene.nav.preview = Some((target.clone(), Instant::now()));
                            this.graph_fit(Some(n));
                            cx.notify();
                        })),
                )
            });
        let panel = glass_panel(theme, frost, true)
            .right(px(78. - 34. * (1. - t) + width * (1. - scale) * 0.5))
            .top(relative(0.04))
            .w(px(width * scale))
            .opacity(t.clamp(0., 1.))
            .occlude()
            .when(entering, |el| el.child(super::motion::frames()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(cx.listener(Self::graph_overlay_move))
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .child(
                div()
                    .id(("graph-card", node))
                    .overflow_y_scroll()
                    .min_h_0()
                    .px(px(16. * scale))
                    .py(px(12. * scale))
                    .text_size(px(13. * scale))
                    .text_color(hsla(c.text))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(12.))
                            .text_color(hsla(tint))
                            .child(format!("{} / {}", region.label, region.place))
                            .child(
                                div()
                                    .id("graph-clear")
                                    .cursor_pointer()
                                    .p(px(6.))
                                    .rounded(px(theme.radii.button))
                                    .hover(|el| el.bg(hsla(c.hover)))
                                    .child(graph_icon(GraphIcon::Close, 16., c.muted))
                                    .tooltip(tip(
                                        "Clear selection".into(),
                                        theme.clone(),
                                        self.fonts.ui.clone(),
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.graph_scene.nav.preview = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .mt(px(8.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(15. * scale))
                            .child(info.stem.clone()),
                    )
                    .child(
                        div()
                            .mt(px(7.))
                            .mb(px(14.))
                            .line_height(px(20.8 * scale))
                            .text_color(hsla(c.muted))
                            .child(summary),
                    )
                    .when(!graph.is_visible(node), |el| {
                        el.child(
                            button(
                                theme,
                                "graph-clear-filter",
                                "Hidden by filters · Clear",
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    // Reveal just this note without changing saved age or status filters.
                                    if let Some(path) =
                                        this.memory.graph_note(node).map(|note| note.path.clone())
                                    {
                                        this.memory.set_temp_revealed(Some(path));
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .child(
                        div()
                            .text_color(hsla(c.muted))
                            .text_size(px(12.))
                            .child("Linked notes"),
                    )
                    .children(linked)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(6.))
                            .mt(px(13.))
                            .child(
                                button(theme, "graph-open", "Open note", true)
                                    .child(graph_icon(GraphIcon::Arrow, 13., c.button_text))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.memory.select(&path);
                                        this.graph_scene.nav.preview = None;
                                        cx.notify();
                                    })),
                            )
                            .child(button(theme, "graph-fly", "Fly to note", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.graph_fit(Some(node));
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        Some(panel.into_any_element())
    }
}

fn shape_label(shape: GraphShape) -> &'static str {
    match shape {
        GraphShape::Brain => words::shape_brain(),
        GraphShape::World => words::shape_world(),
        GraphShape::Galaxy => words::shape_galaxy(),
    }
}

fn shape_id(shape: GraphShape) -> &'static str {
    match shape {
        GraphShape::Brain => "memory-graph-shape-brain",
        GraphShape::World => "memory-graph-shape-world",
        GraphShape::Galaxy => "memory-graph-shape-galaxy",
    }
}

/// Small 13px stroked glyph for the Brain, World and Galaxy selector buttons.
fn shape_icon(shape: GraphShape, color: Color) -> AnyElement {
    let color = hsla(color);
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let s = f32::from(bounds.size.width.min(bounds.size.height));
            let o = |x: f32, y: f32| bounds.origin + point(px(x * s / 14.0), px(y * s / 14.0));
            let width = 1.25 * s / 14.0;
            let mut path =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.0,
                }));
            let poly = |p: &mut PathBuilder, pts: &[(f32, f32)]| {
                p.move_to(o(pts[0].0, pts[0].1));
                for &(x, y) in &pts[1..] {
                    p.line_to(o(x, y));
                }
            };
            match shape {
                GraphShape::Brain => {
                    // Left and right hemisphere contours with a central fissure.
                    poly(
                        &mut path,
                        &[
                            (7.0, 2.4),
                            (4.5, 2.4),
                            (2.8, 4.0),
                            (2.5, 6.2),
                            (3.3, 8.2),
                            (2.8, 10.2),
                            (4.5, 11.6),
                            (7.0, 11.4),
                        ],
                    );
                    poly(
                        &mut path,
                        &[
                            (7.0, 2.4),
                            (9.5, 2.4),
                            (11.2, 4.0),
                            (11.5, 6.2),
                            (10.7, 8.2),
                            (11.2, 10.2),
                            (9.5, 11.6),
                            (7.0, 11.4),
                        ],
                    );
                    poly(&mut path, &[(7.0, 2.4), (7.0, 11.4)]);
                }
                GraphShape::World => {
                    let ring: Vec<(f32, f32)> = (0..=16)
                        .map(|step| {
                            let angle = step as f32 * std::f32::consts::TAU / 16.0;
                            (7.0 + 5.0 * angle.cos(), 7.0 + 5.0 * angle.sin())
                        })
                        .collect();
                    poly(&mut path, &ring);
                    poly(&mut path, &[(2.0, 7.0), (12.0, 7.0)]);
                    let meridian: Vec<(f32, f32)> = (0..=12)
                        .map(|step| {
                            let angle = step as f32 * std::f32::consts::TAU / 12.0;
                            (7.0 + 2.3 * angle.cos(), 7.0 + 5.0 * angle.sin())
                        })
                        .collect();
                    poly(&mut path, &meridian);
                }
                GraphShape::Galaxy => {
                    // Two opposing spiral arms around the core.
                    poly(
                        &mut path,
                        &[
                            (2.4, 4.2),
                            (5.0, 2.4),
                            (8.8, 2.8),
                            (10.6, 5.2),
                            (9.2, 7.2),
                            (7.0, 7.0),
                        ],
                    );
                    poly(
                        &mut path,
                        &[
                            (11.6, 9.8),
                            (9.0, 11.6),
                            (5.2, 11.2),
                            (3.4, 8.8),
                            (4.8, 6.8),
                            (7.0, 7.0),
                        ],
                    );
                }
            }
            if let Ok(built) = path.build() {
                window.paint_path(built, color);
            }
        },
    )
    .size(px(13.0))
    .flex_none()
    .into_any_element()
}

/// `ROOMIA_GRAPH_2D=1`: the graph view draws the 2D graph instead of the 3D shape. Read once.
fn flat_graph() -> bool {
    static FLAT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAT.get_or_init(|| std::env::var_os("ROOMIA_GRAPH_2D").is_some_and(|value| value == "1"))
}

/// A press that moves less than this (pixels, summed) is a click.
const CLICK_SLOP: f32 = 4.0;
/// How long a single click on a node waits for a second one before opening the note.
const DOUBLE_CLICK: Duration = Duration::from_millis(260);

/// What the card needs to know about a note.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CardNote {
    /// Stable per-note text; seeds the dot's spot in its region.
    pub(crate) key: String,
    pub(crate) folder: String,
    pub(crate) score: f32,
    /// 0 is the most important note of the vault.
    pub(crate) rank: u32,
}

/// A note's dot, in map (world) units.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct CardDot {
    note: usize,
    at: Vec2,
}

/// The card's picture before it is fitted: coasts per folder, the dots and their extent.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
struct CardLayout {
    coasts: Vec<(String, Vec<Vec<Vec2>>)>,
    dots: Vec<CardDot>,
    bounds: (Vec2, Vec2),
}

/// The card's facts for every node of the whole graph (also while a region is open). The
/// graph's indices are the snapshot's note order; while one lags the other, the folder and file
/// stem stand in for the path.
pub(crate) fn card_notes(snapshot: &Snapshot, graph: &GraphState) -> Vec<CardNote> {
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

/// The card's map: the graph's own when it has one, else the cached map of `input`. `input` (which
/// walks every note) runs only in the second case.
fn card_map(own: Option<&Arc<BiomeMap>>, input: impl FnOnce() -> MapInput) -> Arc<BiomeMap> {
    own.cloned()
        .unwrap_or_else(|| CARD_MAPS.with(|cache| cache.borrow_mut().get(&input())))
}

/// The map's input for a vault: one category per land, weighted by its notes' importance.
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

/// A chip's background and text.
fn chip_colors(theme: &Theme, active: bool) -> (Color, Color) {
    let c = &theme.colors;
    if active {
        (c.accent.alpha(0.18), c.accent)
    } else {
        (c.raised.alpha(0.0), c.faint)
    }
}

/// The look of a chip in the toolbar's lists.
fn chip<E>(element: E, theme: &Theme, active: bool, (bg, fg): (Color, Color)) -> E
where
    E: Styled + StatefulInteractiveElement + FluentBuilder,
{
    element
        .px(px(theme.sizes.small))
        .py(px(2.0))
        .rounded(px(theme.radii.button))
        .cursor_pointer()
        .bg(hsla(bg))
        .text_color(hsla(fg))
        .when(!active, |el| {
            el.hover(|style| style.bg(hsla(theme.colors.hover)))
        })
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
#[cfg(test)]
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
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fit {
    scale: f32,
    /// Card position of the map's origin.
    offset: Vec2,
}

#[cfg(test)]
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

/// `ROOMIA_FORCE_SLOW_PAINT=<ms>`: sleeps this long in every graph paint, so Auto can be seen
/// lowering a dial. Read once.
fn forced_slow_paint() -> Option<std::time::Duration> {
    static SLOW: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *SLOW.get_or_init(|| {
        let ms: u64 = std::env::var("ROOMIA_FORCE_SLOW_PAINT")
            .ok()?
            .trim()
            .parse()
            .ok()?;
        (ms > 0).then(|| std::time::Duration::from_millis(ms))
    })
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
    fn a_legend_tooltip_keeps_the_group_count() {
        assert_eq!(words::legend_count("Files", 12), "Files · 12 notes");
    }

    #[test]
    fn only_the_idle_spin_draws_at_the_slow_pace() {
        assert_eq!(NextFrame::of(false, false), NextFrame::OnChange);
        assert_eq!(NextFrame::of(false, true), NextFrame::Spin);
        assert_eq!(NextFrame::of(true, false), NextFrame::Display);
        assert_eq!(NextFrame::of(true, true), NextFrame::Display);
    }

    #[test]
    fn card_map_walks_the_notes_only_without_a_graph_map() {
        let notes = vault();
        let own = Arc::new(map_of(&notes));
        let calls = std::cell::Cell::new(0);
        let input = || {
            calls.set(calls.get() + 1);
            card_map_input(7, &notes)
        };
        let got = card_map(Some(&own), input);
        assert!(Arc::ptr_eq(&got, &own));
        assert_eq!(calls.get(), 0, "the graph's map needs no card notes");
        let built = card_map(None, input);
        assert_eq!(calls.get(), 1);
        assert_eq!(*built, *own);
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
