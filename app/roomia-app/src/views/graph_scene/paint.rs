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
        if let Some(sky) = &scene.sky {
            paint_radial(Radial::sky(sky.edge), bounds, window, cx);
            paint_stars(sky.star, bounds, window);
        }
        for glow in &scene.core_glows {
            let area = disc(origin, glow.at, glow.radius);
            paint_radial(Radial::glow(glow.color), area, window, cx);
        }
        // One layer, so the many overlapping glows stay one draw call.
        if !scene.arm_glows.is_empty() {
            window.paint_layer(|window| {
                for glow in &scene.arm_glows {
                    let area = disc(origin, glow.at, glow.radius);
                    paint_radial(Radial::glow(glow.color), area, window, cx);
                }
            });
        }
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
    for image in RADIALS.with_borrow_mut(RadialImages::end_frame) {
        cx.drop_image(image, Some(&mut *window));
    }
}

/// Texels across a radial image, without its border. The gradients are linear, so stretching a
/// small image with the GPU's linear filter stays smooth at any zoom.
const RADIAL_TEXELS: usize = 128;
/// Radial images kept before the ones a frame did not use are dropped: the sky, the two core
/// glows and up to 14 arms fit, with room for a theme change.
const RADIAL_KEEP: usize = 32;

/// A radial gradient of one colour, which GPUI has no fill for: its alpha runs linearly from
/// `inner` at the centre to `outer` at `end` (`1.0` is the middle of a side) and stays there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Radial {
    pub(super) color: Color,
    pub(super) inner: f32,
    pub(super) outer: f32,
    pub(super) end: f32,
}

impl Radial {
    /// CSS `radial-gradient(ellipse at center, transparent, edge)`, whose ellipse reaches the
    /// corners. Over the view's base colour it is the gradient from that colour to `edge`.
    pub(super) fn sky(edge: Color) -> Self {
        Self {
            color: edge,
            inner: 0.0,
            outer: edge.a,
            end: std::f32::consts::SQRT_2,
        }
    }

    /// A glow of `color`, strongest at the centre and gone at the rim.
    pub(super) fn glow(color: Color) -> Self {
        Self {
            color,
            inner: color.a,
            outer: 0.0,
            end: 1.0,
        }
    }

    fn alpha_at(&self, distance: f32) -> f32 {
        self.inner + (self.outer - self.inner) * (distance / self.end).min(1.0)
    }

    /// The gradient as a PAM file, the plainest format GPUI decodes with straight alpha. A
    /// border of one texel continues the gradient (see [`paint_radial`]).
    pub(super) fn pam(&self) -> Vec<u8> {
        let side = RADIAL_TEXELS + 2;
        let mut bytes = format!(
            "P7\nWIDTH {side}\nHEIGHT {side}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
        )
        .into_bytes();
        bytes.reserve(side * side * 4);
        let from_centre = |texel: usize| (texel as f32 - 0.5) * 2.0 / RADIAL_TEXELS as f32 - 1.0;
        for row in 0..side {
            for column in 0..side {
                let alpha = self.alpha_at(from_centre(column).hypot(from_centre(row)));
                bytes.extend([
                    self.color.r,
                    self.color.g,
                    self.color.b,
                    (alpha * 255.0).round() as u8,
                ]);
            }
        }
        bytes
    }
}

struct RadialImage {
    radial: Radial,
    /// `None` when it could not be made, so it is not tried again every frame.
    image: Option<Arc<RenderImage>>,
    used: bool,
}

/// The images of the gradients on screen, so a frame only paints sprites.
#[derive(Default)]
struct RadialImages(Vec<RadialImage>);

impl RadialImages {
    fn image(&mut self, radial: Radial, cx: &gpui::App) -> Option<Arc<RenderImage>> {
        if let Some(kept) = self.0.iter_mut().find(|kept| kept.radial == radial) {
            kept.used = true;
            return kept.image.clone();
        }
        let image = Image::from_bytes(ImageFormat::Pnm, radial.pam())
            .to_image_data(cx.svg_renderer())
            .inspect_err(|problem| eprintln!("graph gradient: {problem:#}"))
            .ok();
        self.0.push(RadialImage {
            radial,
            image: image.clone(),
            used: true,
        });
        image
    }

    /// Ends a frame and takes out the images to remove from the GPU: those it did not use, once
    /// there are more than [`RADIAL_KEEP`].
    fn end_frame(&mut self) -> Vec<Arc<RenderImage>> {
        let mut dropped = Vec::new();
        if self.0.len() > RADIAL_KEEP {
            self.0.retain(|kept| {
                if !kept.used {
                    dropped.extend(kept.image.clone());
                }
                kept.used
            });
        }
        for kept in &mut self.0 {
            kept.used = false;
        }
        dropped
    }
}

/// Paints `radial` stretched over `area`. The image's border falls outside `area`, so the GPU's
/// linear filter never reads a neighbour in the sprite atlas at the edges.
fn paint_radial(radial: Radial, area: Bounds<Pixels>, window: &mut Window, cx: &gpui::App) {
    let Some(image) = RADIALS.with_borrow_mut(|images| images.image(radial, cx)) else {
        return;
    };
    let texel = size(
        px(f32::from(area.size.width) / RADIAL_TEXELS as f32),
        px(f32::from(area.size.height) / RADIAL_TEXELS as f32),
    );
    let image_bounds = Bounds {
        origin: area.origin - point(texel.width, texel.height),
        size: area.size + size(texel.width * 2.0, texel.height * 2.0),
    };
    let _ = window.paint_image(area, image_bounds, Corners::default(), image, 0, false);
}

/// Stars in the sky.
const STARS: usize = 370;
/// Coverage times alpha below which a star's edge pixel would not change the screen.
const STAR_MIN_ALPHA: f32 = 0.002;

/// A star: its place as a share of the view, its side in pixels and its alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Star {
    pub(super) at: Vec2,
    pub(super) side: f32,
    pub(super) alpha: f32,
}

/// The mockup's `random(seed)` (`graph.js`), so the stars are where it has them.
fn mockup_random(seed: usize) -> f32 {
    let n = ((seed as f64 + 4.0) * 43.12).sin() * 15236.24;
    (n - n.floor()) as f32
}

pub(super) fn stars() -> &'static [Star] {
    static SKY: std::sync::OnceLock<Vec<Star>> = std::sync::OnceLock::new();
    SKY.get_or_init(|| {
        (0..STARS)
            .map(|i| Star {
                at: [mockup_random(i + 30), mockup_random(i + 600)],
                side: if i % 7 == 0 { 1.6 } else { 1.0 },
                alpha: 0.07 + 0.29 * mockup_random(1000 + i),
            })
            .collect()
    })
}

/// The pixels `start..end` touches, as `(first, count, coverage)` runs: a part of a pixel, the
/// whole ones, a part of a pixel.
pub(super) fn pixel_runs(start: f32, end: f32) -> impl Iterator<Item = (f32, f32, f32)> {
    let (first, last) = (start.floor(), end.floor());
    let runs = if first == last {
        [(first, 1.0, end - start), (0.0, 0.0, 0.0), (0.0, 0.0, 0.0)]
    } else {
        [
            (first, 1.0, first + 1.0 - start),
            (first + 1.0, last - first - 1.0, 1.0),
            (last, 1.0, end - last),
        ]
    };
    runs.into_iter()
        .filter(|&(_, count, coverage)| count > 0.0 && coverage > 0.0)
}

/// Paints the stars anti-aliased, as a browser's canvas does. GPUI snaps quads to whole pixels,
/// which would make a 1.6 pixel star one or two pixels wide by chance, so each star is split
/// into the pixels it covers.
fn paint_stars(color: Color, bounds: Bounds<Pixels>, window: &mut Window) {
    let scale = window.scale_factor();
    let left = (f32::from(bounds.origin.x) * scale).round();
    let top = (f32::from(bounds.origin.y) * scale).round();
    let width = f32::from(bounds.size.width) * scale;
    let height = f32::from(bounds.size.height) * scale;
    let color = hsla(color);
    window.paint_layer(|window| {
        for star in stars() {
            let side = star.side * scale;
            let (x, y) = (star.at[0] * width, star.at[1] * height);
            for (row, rows, cover_y) in pixel_runs(y, y + side) {
                for (column, columns, cover_x) in pixel_runs(x, x + side) {
                    let alpha = star.alpha * cover_x * cover_y;
                    if alpha < STAR_MIN_ALPHA {
                        continue;
                    }
                    let area = Bounds {
                        origin: point(px((left + column) / scale), px((top + row) / scale)),
                        size: size(px(columns / scale), px(rows / scale)),
                    };
                    window.paint_quad(fill(area, color.opacity(alpha)));
                }
            }
        }
    });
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

/// Shaped label lines kept across frames. GPUI's cache keeps only the last frame's; this keeps
/// labels on screen or returning soon, so pan/zoom (snapped to `LABEL_SIZE_STEP`) shapes little.
#[derive(Default)]
pub(super) struct LabelLines {
    frame: u64,
    pub(super) lines: std::collections::HashMap<LabelKey, (gpui::ShapedLine, u64)>,
    pub(super) hits: u64,
    pub(super) misses: u64,
    /// Lines kept before old ones are dropped; 0 means [`LABEL_LINES_KEEP`].
    pub(super) keep: usize,
}

/// Lines kept before old ones drop, until a label limit is set: four frames at the Max limit.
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
    static RADIALS: std::cell::RefCell<RadialImages> = std::cell::RefCell::default();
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
