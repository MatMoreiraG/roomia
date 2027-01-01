//! The room vault's notes, backlinks, search, graph and plain user-note editor.

use std::{ops::Range, path::Path, sync::Arc, time::Instant};

type RunOutcome = Arc<std::sync::Mutex<Option<Result<(usize, usize), String>>>>;

use gpui::{
    AnyElement, Context, ElementId, Font, FontWeight, HighlightStyle, InteractiveElement,
    InteractiveText, IntoElement, KeyDownEvent, MouseButton, ParentElement, SharedString, Styled,
    StyledText, Window, deferred, div, prelude::*, px, uniform_list,
};
use roomia_core::vault::{
    affects::Look,
    garden::ReviewAgent,
    note::Value,
    obsidian::{self, ObsidianVault},
    schema::Kind,
    stale::Staleness,
};

use super::{
    MemoryInput, RoomiaApp, Tab,
    graph_scene::note_stem,
    widgets::{Icon, button, hsla, icon, note as note_message, pill, pressable, tip},
};
use crate::state::line_input::{LineInput, Outcome, edit_chars, typed};
use crate::{
    state::dropdown::TopCard,
    state::lands::is_wiki,
    state::memory::{
        self, AffectsRequest, AffectsView, BodyRequest, BodyView, CommentStatus, MemoryNote,
        MemoryView, NoteRefresh, NoteReview, OutcomeTone, VaultResultKind, can_comment,
        is_proposed, is_unverified, note_title, outcome_tone, thousands,
    },
    state::memory_index::Backlinks,
    state::memory_read,
    state::note_blocks::{Block, Span, code_place},
    state::note_body::{self, SearchJob},
    theme::Color,
};

/// Width of the "Refresh notes with AI" card.
const NOTE_REFRESH_CARD_WIDTH: f32 = 340.;
/// How often a running refresh reads the garden log for its progress.
pub(super) const NOTE_REFRESH_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// User-facing strings for the Memory view, routed through `roomia_i18n::t`.
pub(super) mod words;

mod affects;
mod body;
mod bulletin;
mod editor;
mod finder;
mod header;
pub(in crate::views) mod model_picker;
mod note;
mod refresh;
mod review;
mod sidebar_card;
mod tree;
use body::{Reader, linked_body, linked_inline};

impl RoomiaApp {
    fn memory_button(&self, id: &'static str, selected: bool) -> gpui::Stateful<gpui::Div> {
        let c = &self.theme.colors;
        pressable(
            div()
                .id(id)
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .px(px(9.))
                .py(px(6.))
                .rounded(px(self.theme.radii.button))
                .whitespace_nowrap()
                .text_size(px(13.))
                .text_color(hsla(c.muted))
                .when(selected, |el| el.bg(hsla(c.hover)).text_color(hsla(c.ink))),
            &self.theme,
            self.theme.radii.button,
        )
    }

    pub(super) fn memory_view(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let view = self.memory.view;
        let graph = view == MemoryView::Graph;
        // The graph view advances the physics and camera, so it is built before the borrows
        // below.
        let graph_view = graph.then(|| self.animated_memory_graph(cx));
        let search = &self.memory.search;
        let list_open = theme.layout.memory_list_open;
        let editor_open = self.memory.editor.is_some();

        let mut tabs = div().flex().flex_wrap().items_center().gap(px(3.));
        for (id, label, target) in [
            ("memory-view-wiki", words::view_wiki(), MemoryView::Wiki),
            ("memory-view-notes", words::view_notes(), MemoryView::Notes),
            (
                "memory-view-bulletin",
                words::view_bulletin(),
                MemoryView::Bulletin,
            ),
            ("memory-view-graph", words::view_graph(), MemoryView::Graph),
        ] {
            tabs = tabs.child(
                self.memory_button(id, view == target)
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if target == MemoryView::Wiki {
                            this.toggle_wiki_parts(cx);
                        } else {
                            this.memory.set_view(target);
                            cx.notify();
                        }
                    })),
            );
        }
        let heading = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(px(50.))
            .gap(px(7.))
            .px(px(21.))
            .py(px(10.))
            .text_size(px(13.))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(words::title()),
            )
            .child(tabs)
            .child(
                self.memory_button("memory-list-toggle", list_open)
                    .child(icon(
                        Icon::Jobs,
                        15.,
                        if list_open { c.ink } else { c.muted },
                    ))
                    .child(words::list())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_memory_list(cx))),
            )
            .child(self.vault_actions(cx))
            .child(if self.memory.saving || editor_open {
                button(&theme, "memory-new", words::new_note(), false)
                    .text_color(hsla(c.faint))
                    .tooltip(tip(
                        words::new_note_disabled_tip().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
            } else {
                button(&theme, "memory-new", words::new_note(), true)
                    .text_size(px(13.))
                    .px(px(9.))
                    .py(px(6.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.memory_input = super::MemoryInput::Title;
                        this.memory_title = LineInput::default();
                        this.memory.set_view(MemoryView::Notes);
                        this.memory_title_focus.focus(window, cx);
                        cx.notify();
                    }))
            });

        let search_modes = self.memory_search_modes(cx);
        let search_box = match self.memory_search_mode() {
            finder::SearchMode::Titles => self.memory_finder_box(cx),
            finder::SearchMode::FullText => self.memory_search(search, cx),
        };
        let finder_list =
            (self.memory_input == super::MemoryInput::Finder).then(|| self.memory_finder_list(cx));
        let tree_view = list_open.then(|| self.memory_tree_view(cx));
        let center = if let Some(graph_view) = graph_view {
            graph_view
        } else if view == MemoryView::Wiki {
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                // The Wiki screen pads its own rows, as the mockup's one reader padding does.
                .text_size(px(13.))
                .child(self.wiki_parts_view(cx))
                .into_any_element()
        } else if editor_open {
            self.memory_editor_view(cx)
        } else if self.memory_input == super::MemoryInput::Title {
            self.memory_title_view(cx)
        } else if view == MemoryView::Bulletin {
            self.memory_bulletin_view(cx)
        } else {
            self.memory_note_view(cx)
        };
        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .bg(hsla(theme.backdrop(c.base)))
            .when_some(tree_view, |el, tree_view| {
                el.child(
                    div()
                        .w(gpui::relative(0.42))
                        .min_w(px(440.))
                        .max_w(px(720.))
                        .px(px(14.))
                        .py(px(18.))
                        .gap(px(2.))
                        .bg(hsla(c.sidebar))
                        .text_size(px(13.))
                        .flex_none()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .border_r_1()
                        .border_color(hsla(c.line))
                        .child(search_modes)
                        .child(search_box)
                        .map(|el| match finder_list {
                            Some(list) => el.child(list),
                            None => el.child(tree_view),
                        }),
                )
            })
            .child(center);

        let message: Option<(String, Color)> = match self.memory.snapshot() {
            None => Some((words::reading_vault().to_owned(), c.faint)),
            Some(Err(error)) => Some((error.clone(), c.bad)),
            _ => None,
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(heading)
            .when_some(self.memory.vault_result.as_ref(), |el, result| {
                let id = match result.kind {
                    VaultResultKind::Rebuild => "memory-rebuild-result",
                    VaultResultKind::Refresh => "memory-refresh-result",
                    VaultResultKind::Review => "memory-review-result",
                };
                el.child(
                    div()
                        .id(id)
                        .flex_none()
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(if result.failed { c.bad } else { c.faint }))
                        .child(result.text.clone()),
                )
            })
            .when_some(self.memory.obsidian_help.clone(), |el, vault| {
                let text = obsidian::help_text(&vault);
                let copy = vault.display().to_string();
                el.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .child(div().flex_1().child(text))
                        .child(
                            button(&theme, "memory-obsidian-copy", words::copy_path(), false)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.write_clipboard(
                                        gpui::ClipboardKind::Standard,
                                        gpui::ClipboardItem::new_string(copy.clone()),
                                    )
                                })),
                        )
                        .child(
                            button(&theme, "memory-obsidian-close", words::close(), false)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.memory.obsidian_help = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when_some(message, |el, (text, color)| {
                el.child(
                    div()
                        .flex_none()
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(text),
                )
            })
            .child(body)
    }
}

impl RoomiaApp {
    fn animated_memory_graph(&mut self, cx: &mut Context<Self>) -> AnyElement {
        use super::widgets::{Effect, effect};
        use memory::ShapeStyle;
        self.memory.graph.motion_speed = Some(super::memory_graph::graph_pace());
        if std::env::var_os("ROOMIA_GRAPH_2D").is_some_and(|v| v == "1") {
            return self.memory_graph_view(cx);
        }
        let effect = effect();
        let style = match effect {
            Effect::Kinetic => Some(ShapeStyle::Kinetic),
            Effect::Orbit => Some(ShapeStyle::Orbit),
            Effect::Prism => Some(ShapeStyle::Prism),
            _ => None,
        };
        self.memory
            .graph
            .begin_shape_frame(&mut self.graph_scene.nav.pose, style, Instant::now());
        let view = self.memory_graph_view(cx);
        let graph = &mut self.memory.graph;
        let fx = graph.end_shape_frame(self.graph_scene.nav.pose);
        if effect == Effect::Calm
            && let Some(buffer) = graph.shape_buffer()
        {
            use gpui::{Animation, AnimationExt};
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .child(view)
                .with_animation(
                    ("memory-shape-fade", buffer.shape as usize),
                    // Calm implies motion is on, so the speed is above 0.
                    Animation::new(
                        std::time::Duration::from_millis(135).div_f32(super::motion::speed()),
                    ),
                    |el, t| {
                        el.opacity(0.66 + 0.34 * super::motion::bezier(super::motion::EASE_OUT, t))
                    },
                )
                .into_any_element();
        }
        let Some((fx, style)) = fx.zip(style) else {
            return view;
        };
        let theme = self.theme.clone();
        let colors = &theme.colors;
        let lands = colors.land_colors(graph.lands.keys());
        let agents = &self.graph_scene.nav.agent_colors;
        let trails: Vec<_> = fx
            .trails
            .into_iter()
            .map(|(node, p, prev, width)| {
                let color = agents
                    .as_ref()
                    .and_then(|a| a.get(node))
                    .copied()
                    .unwrap_or_else(|| {
                        graph
                            .info
                            .get(node)
                            .map_or(colors.neutral, |info| lands.get(&info.folder))
                    });
                (p, prev, width, color)
            })
            .collect();
        let viewport = graph.viewport.clone();
        let overlay = gpui::canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                use gpui::{Bounds, ContentMask, PathBuilder, point, size};
                use std::f32::consts::{PI, TAU};
                let c = &theme.colors;
                let memory::Viewport {
                    origin: [x, y],
                    size: [w, h],
                } = viewport.get();
                let bounds = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
                let at = |[x, y]: [f32; 2]| bounds.origin + point(px(x), px(y));
                let energy = (fx.progress * PI).sin();
                let [cx, cy] = fx.center;
                let purple = super::motion::purple(c);
                let cyan = super::motion::cyan(c);
                window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
                    let stroke =
                        |window: &mut Window, path: PathBuilder, color: Color, alpha: f32| {
                            if let Ok(path) = path.build() {
                                window.paint_path(path, hsla(color.alpha(alpha)));
                            }
                        };
                    let scale = if style == ShapeStyle::Prism { 2.8 } else { 1.8 };
                    for (p, prev, width, color) in trails {
                        let mut path = PathBuilder::stroke(px(width));
                        path.move_to(at(p));
                        path.line_to(at(std::array::from_fn(|i| p[i] + (prev[i] - p[i]) * scale)));
                        stroke(window, path, color, 0.43 * energy);
                    }
                    if style == ShapeStyle::Prism && fx.flight {
                        for band in 0..4 {
                            let age = ((fx.progress - band as f32 * 0.12) * 1.5).clamp(0., 1.);
                            let r = 18. + age * h * 0.61;
                            let mut path = PathBuilder::stroke(px(1.8));
                            path.move_to(at([cx + r, cy]));
                            for i in 1..=180 {
                                let (sin, cos) = (TAU * i as f32 / 180.).sin_cos();
                                path.line_to(at([cx + r * cos, cy + r * sin]));
                            }
                            path.close();
                            stroke(
                                window,
                                path,
                                if band % 2 == 0 { cyan } else { purple },
                                0.5 * (age * PI).sin(),
                            );
                        }
                    } else if style == ShapeStyle::Kinetic {
                        for i in 0..80 {
                            let (sin, cos) = (TAU * memory::shape_random(i + 400)).sin_cos();
                            let distance = (memory::shape_random(i) + fx.progress * 0.65).fract();
                            let r = distance * w.max(h) * 0.72;
                            let ray = |k: f32| at([cx + cos * r * k, cy + sin * r * k]);
                            let mut path = PathBuilder::stroke(px(1.15));
                            path.move_to(ray(1.));
                            path.line_to(ray(1. + 0.25 * energy));
                            stroke(
                                window,
                                path,
                                if i % 3 == 0 { c.accent_3 } else { c.blue },
                                energy * (1. - distance) * 0.65,
                            );
                        }
                    }
                    // Composite concentric disks to obtain a linear radial alpha ramp.
                    let color = if style == ShapeStyle::Orbit {
                        purple
                    } else {
                        cyan
                    };
                    let step = 0.25 * energy / 112.;
                    for i in (1..=112).rev() {
                        let r = i as f32;
                        let alpha = step / (1. - step * (112. - r));
                        let rect = Bounds::new(at([cx - r, cy - r]), size(px(2. * r), px(2. * r)));
                        window.paint_quad(
                            gpui::fill(rect, hsla(color.alpha(alpha))).corner_radii(px(r)),
                        );
                    }
                });
            },
        )
        .absolute()
        .inset_0();
        div()
            .relative()
            .flex_1()
            .flex()
            .min_w_0()
            .min_h_0()
            .child(view)
            .child(overlay)
            .into_any_element()
    }
}
