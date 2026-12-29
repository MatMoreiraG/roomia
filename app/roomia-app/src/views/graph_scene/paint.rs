use super::*;

pub(in crate::views) fn disc(origin: Point<Pixels>, center: Vec2, radius: f32) -> Bounds<Pixels> {
    Bounds {
        origin: origin + point(px(center[0] - radius), px(center[1] - radius)),
        size: size(px(radius * 2.0), px(radius * 2.0)),
    }
}

/// Paints a scene with GPUI's GPU primitives: shadows for halos, glows and depth, analytic
/// anti-aliased fill paths for the links, rounded quads for the nodes, shaped text for labels.
pub(in crate::views) fn paint_scene(
    scene: &Scene,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let origin = bounds.origin;
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        // Links first, so a continent fill fades them and its border, the dots and the
        // names stay readable on top.
        let paths = scene.paths_at(origin);
        for (batch, path) in scene.edges.iter().zip(&paths.edges) {
            if let Some(path) = path {
                window.paint_path(path.clone(), hsla(batch.color));
            }
        }
        for (cable, path) in scene.cables.iter().zip(&paths.fans) {
            if let Some(path) = path {
                let mut color = cable.color;
                color.a *= 0.22;
                window.paint_path(path.clone(), color);
            }
        }
        for (cable, path) in scene.cables.iter().zip(&paths.cables) {
            if let Some(path) = path {
                window.paint_path(path.clone(), cable.color);
            }
        }
        for (land, path) in scene.lands.iter().zip(&paths.land_fills) {
            if let (Some(fill_color), Some(path)) = (land.fill, path) {
                window.paint_path(path.clone(), hsla(fill_color));
            }
        }
        for (land, path) in scene.lands.iter().zip(&paths.land_outlines) {
            if let (Some(stroke), Some(path)) = (land.stroke, path) {
                window.paint_path(path.clone(), hsla(stroke));
            }
        }
        for halo in &scene.halos {
            let area = disc(origin, halo.at, halo.radius);
            window.paint_drop_shadows(
                area,
                Corners::all(px(halo.radius)),
                &[BoxShadow::new(px(0.0), px(0.0), hsla(halo.color))
                    .blur_radius(px(halo.radius * 0.6))],
            );
        }
        for label in &scene.folders {
            paint_label(label, origin, window, cx);
        }
        for node in &scene.nodes {
            let area = disc(origin, node.at, node.radius);
            let round = Corners::all(px(node.radius));
            if let Some(shadow) = node.shadow {
                window.paint_drop_shadows(
                    area,
                    round,
                    &[
                        BoxShadow::new(px(0.0), px(node.radius * 0.3 + 0.5), hsla(shadow))
                            .blur_radius(px(node.radius * 0.7 + 1.0)),
                    ],
                );
            }
            if let Some(glow) = node.glow {
                window.paint_drop_shadows(
                    area,
                    round,
                    &[BoxShadow::new(px(0.0), px(0.0), hsla(glow))
                        .blur_radius(px(node.radius * 1.4 + 4.0))
                        .spread_radius(px(node.radius * 0.25))],
                );
            }
            window.paint_quad(
                fill(area, hsla(node.fill))
                    .corner_radii(px(node.radius))
                    .border_widths(px(node.ring_width))
                    .border_color(hsla(node.ring)),
            );
        }
        for label in scene.labels.iter().chain(&scene.region_labels) {
            paint_label(label, origin, window, cx);
        }
    });
    LABEL_LINES.with_borrow_mut(LabelLines::end_frame);
}

/// What a shaped label line depends on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct LabelKey {
    pub(super) text: SharedString,
    pub(super) font: gpui::Font,
    pub(super) size: u32,
    /// `0xRRGGBB` and the alpha's bits: a shaped line carries its colour.
    pub(super) color: (u32, u32),
}

/// Shaped label lines kept across frames. GPUI's own line cache only keeps the last frame's
/// lines; this one keeps a label shaped while it stays on screen or comes back soon, so
/// panning and zooming (with sizes snapped to `LABEL_SIZE_STEP`) shape almost nothing.
#[derive(Default)]
pub(super) struct LabelLines {
    frame: u64,
    pub(super) lines: std::collections::HashMap<LabelKey, (gpui::ShapedLine, u64)>,
    pub(super) hits: u64,
    pub(super) misses: u64,
    /// Lines kept before old ones are dropped; 0 means [`LABEL_LINES_KEEP`].
    pub(super) keep: usize,
}

/// Lines kept before old ones are dropped, until a label limit is set: four frames of the Max
/// label limit.
const LABEL_LINES_KEEP: usize = 4 * 600;
/// Frames of labels the cache keeps, as a multiple of the label limit.
const LABEL_CACHE_FRAMES: usize = 4;

/// Sizes the shaped-line cache for a label limit: four frames of labels.
pub(in crate::views) fn set_label_limit(limit: usize) {
    LABEL_LINES.with_borrow_mut(|lines| lines.keep = LABEL_CACHE_FRAMES * limit.max(1));
}

impl LabelLines {
    fn line(
        &mut self,
        key: LabelKey,
        shape: impl FnOnce(&LabelKey) -> gpui::ShapedLine,
    ) -> gpui::ShapedLine {
        let frame = self.frame;
        if let Some((line, used)) = self.lines.get_mut(&key) {
            *used = frame;
            self.hits += 1;
            return line.clone();
        }
        self.misses += 1;
        let line = shape(&key);
        self.lines.insert(key, (line.clone(), frame));
        line
    }

    fn end_frame(&mut self) {
        let keep = if self.keep == 0 {
            LABEL_LINES_KEEP
        } else {
            self.keep
        };
        if self.lines.len() > keep {
            let frame = self.frame;
            // Keep what was used in the last second or so, else only this frame's.
            self.lines.retain(|_, (_, used)| frame - *used < 60);
            if self.lines.len() > 2 * keep {
                self.lines.retain(|_, (_, used)| *used == frame);
            }
        }
        self.frame += 1;
    }
}

thread_local! {
    /// The paint runs on the UI thread only; one cache serves every graph view.
    pub(super) static LABEL_LINES: std::cell::RefCell<LabelLines> = std::cell::RefCell::default();
}

/// The shaped label lines kept now and the distinct font sizes among them (each size fills the
/// GPU's glyph atlas anew), for the memory log.
pub(in crate::views) fn label_cache_sizes() -> (usize, usize) {
    LABEL_LINES.with_borrow(|cache| {
        let sizes: std::collections::HashSet<u32> =
            cache.lines.keys().map(|key| key.size).collect();
        (cache.lines.len(), sizes.len())
    })
}

fn paint_label(label: &LabelDraw, origin: Point<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let style = window.text_style();
    let mut font = style.font();
    if label.bold {
        font.weight = FontWeight::SEMIBOLD;
    }
    let key = LabelKey {
        text: label.text.clone(),
        font,
        size: label.size.to_bits(),
        color: (label.color.rgb_u32(), label.color.a.to_bits()),
    };
    let line = LABEL_LINES.with_borrow_mut(|lines| {
        lines.line(key, |key| {
            let mut run = style.to_run(key.text.len());
            run.font = key.font.clone();
            run.color = hsla(label.color);
            window
                .text_system()
                .shape_line(key.text.clone(), px(label.size), &[run], None)
        })
    });
    let width = f32::from(line.width());
    let height = label.size * LABEL_LINE_HEIGHT;
    let left = label.at[0] - width * 0.5;
    if let Some(backing) = label.backing {
        let pad = label.size * LABEL_BACKING_PAD;
        window.paint_quad(
            fill(
                Bounds {
                    origin: origin + point(px(left - pad), px(label.at[1])),
                    size: size(px(width + pad * 2.0), px(height)),
                },
                hsla(backing),
            )
            .corner_radii(px(height * 0.5)),
        );
    }
    let _ = line.paint(
        origin + point(px(left), px(label.at[1])),
        px(height),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}
