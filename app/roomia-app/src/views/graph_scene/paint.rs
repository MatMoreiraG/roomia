use super::shape_labels::Callouts;
use super::*;

pub(in crate::views) fn disc(origin: Point<Pixels>, center: Vec2, radius: f32) -> Bounds<Pixels> {
    Bounds {
        origin: origin + point(px(center[0] - radius), px(center[1] - radius)),
        size: size(px(radius * 2.0), px(radius * 2.0)),
    }
}

fn paint_planes(layer: &flight::PlaneLayer, origin: Point<Pixels>, window: &mut Window) {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let moving;
    let pace = f64::from(super::super::memory_graph::graph_pace());
    let planes = if pace > 0.0 {
        let ms = START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000. * pace;
        moving = layer.routes.planes(&layer.camera, Some(ms));
        &moving
    } else {
        &layer.resting
    };
    if planes.is_empty() {
        return;
    }
    let mut path = PathBuilder::fill();
    for plane in planes {
        let [x, y] = plane.point.screen();
        let (sin, cos) = plane.heading.sin_cos();
        let at =
            |u: f32, v: f32| origin + point(px(x + u * cos - v * sin), px(y + u * sin + v * cos));
        path.move_to(at(5., 0.));
        path.line_to(at(-4., 3.));
        path.line_to(at(-2., 0.));
        path.line_to(at(-4., -3.));
        path.close();
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, hsla(layer.color));
    }
}

/// GPUI snaps quad bounds to device pixels. For tiny discs that can erase the dot
/// or double its width. Use the mean chord of the circle within each pixel row,
/// then split only the two partial columns off the solid run.
fn disc_runs([x, y]: Vec2, radius: f32, mut emit: impl FnMut(f32, f32, f32, f32)) {
    let top = y - radius;
    let bottom = y + radius;
    // Integral of sqrt(r² - h²), measured from the centre.
    let quarter = std::f32::consts::FRAC_PI_4 * radius * radius;
    let mut area = -quarter;
    for row in top.floor() as i32..bottom.ceil() as i32 {
        let row = row as f32;
        let end = (row + 1.).min(bottom);
        let height = end - row.max(top);
        let next = if end == bottom {
            quarter
        } else {
            let h = (end - y).clamp(-radius, radius);
            0.5 * (h * (radius * radius - h * h).sqrt() + radius * radius * (h / radius).asin())
        };
        let half = ((next - area) / height).clamp(0., radius);
        area = next;
        for (column, width, coverage) in pixel_runs(x - half, x + half) {
            emit(column, row, width, coverage * height);
        }
    }
}

#[cfg(test)]
#[test]
fn tiny_discs_keep_their_area_between_pixels() {
    for radius in [0.2, 0.65, 0.95, 1.5] {
        for at in [[0., 0.], [0.5, 0.5], [12.3, 7.9]] {
            let mut area = 0.;
            disc_runs(at, radius, |_, _, width, coverage| {
                assert!((0.0..=1.0).contains(&coverage));
                area += width * coverage;
            });
            assert!((area - std::f32::consts::PI * radius * radius).abs() < 1e-4);
        }
    }
}

fn paint_shape_dots(nodes: &[NodeDraw], origin: Point<Pixels>, window: &mut Window) {
    let scale = window.scale_factor();
    let pixel = px(1. / scale);
    window.paint_layer(|window| {
        for node in nodes {
            let radius = node.radius * scale;
            let color = hsla(node.fill);
            if radius > 1.5 {
                window.paint_quad(
                    fill(disc(origin, node.at, node.radius), color).corner_radii(px(node.radius)),
                );
                continue;
            }
            let centre = [
                (f32::from(origin.x) + node.at[0]) * scale,
                (f32::from(origin.y) + node.at[1]) * scale,
            ];
            disc_runs(centre, radius, |x, y, width, coverage| {
                if node.fill.a * coverage >= STAR_MIN_ALPHA {
                    let area = Bounds::new(
                        point(px(x / scale), px(y / scale)),
                        size(px(width / scale), pixel),
                    );
                    window.paint_quad(fill(area, color.opacity(coverage)));
                }
            });
        }
    });
}

/// Paints a scene with GPUI's GPU primitives: shadows for halos, glows and depth, analytic
/// anti-aliased fill paths for the links, rounded quads for the nodes, shaped text for labels.
pub(in crate::views) fn paint_scene(
    scene: &Rc<Scene>,
    callouts: Option<&Callouts>,
    frost: &Frost,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let origin = bounds.origin;
    window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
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
        if scene.sky.is_some() {
            paint_shape_dots(&scene.decorative, origin, window);
            if !scene.halos.is_empty() {
                window.paint_layer(|window| {
                    for halo in &scene.halos {
                        paint_radial(
                            Radial::glow(halo.color),
                            disc(origin, halo.at, halo.radius),
                            window,
                            cx,
                        );
                    }
                });
            }
            paint_shape_dots(&scene.nodes, origin, window);
        }
        // Links first, so a continent fill fades them and its border, the dots and the
        // names stay readable on top.
        let paths = scene.paths_at(origin);
        for (batch, path) in scene.edges.iter().zip(&paths.edges) {
            if let Some(path) = path {
                window.paint_path(path.clone(), hsla(batch.color));
            }
        }
        if let Some(layer) = &scene.planes {
            paint_planes(layer, origin, window);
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
        if scene.sky.is_none() {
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
        }
        if let Some(calls) = callouts {
            let card = frost.card.get().map(|b| {
                [
                    f32::from(b.origin.x - origin.x),
                    f32::from(b.bottom() - origin.y),
                ]
            });
            let info = frost.info.get().map(|b| {
                [
                    f32::from(b.origin.x - origin.x),
                    f32::from(b.origin.y - origin.y),
                    f32::from(b.right() - origin.x),
                    f32::from(b.bottom() - origin.y),
                ]
            });
            let mut hits = calls.hits.borrow_mut();
            hits.clear();
            for (label, &(target, tint)) in scene.labels.iter().zip(&calls.targets) {
                let line = label_line(label, true, window);
                let width = f32::from(line.width()) + 16.;
                let Some(rect @ [left, top, right, _]) =
                    calls.place(label.at, label.bold, width, &hits, card, info)
                else {
                    continue;
                };
                hits.push((rect, target));
                let (glow, radius) = if label.bold { (25., 4.2) } else { (16., 3.) };
                paint_radial(
                    Radial::glow(tint.alpha(0.6)),
                    disc(origin, label.at, glow),
                    window,
                    cx,
                );
                window.paint_quad(
                    fill(disc(origin, label.at, radius), hsla(tint)).corner_radii(px(radius)),
                );
                let dir = calls.direction(label.at[0]);
                let end = if dir > 0. { left } else { right };
                let pos = |x, y| origin + point(px(x), px(y));
                let mut leader = PathBuilder::stroke(px(1.));
                leader.move_to(pos(label.at[0], label.at[1]));
                leader.line_to(pos(end - dir * 9., top + 12.));
                leader.line_to(pos(end, top + 12.));
                if let Ok(path) = leader.build() {
                    window.paint_path(path, hsla(tint.alpha(0.79)));
                }
                if let Some(bg) = label.backing {
                    window.paint_quad(
                        fill(
                            Bounds::new(pos(left, top), size(px(width), px(24.))),
                            hsla(bg),
                        )
                        .corner_radii(px(5.))
                        .border_widths(px(1.))
                        .border_color(hsla(tint.alpha(0.52))),
                    );
                }
                let _ = line.paint(
                    pos(left + 8., top),
                    px(24.),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            for (slot, area) in [frost.card.get(), frost.hint.get()].into_iter().enumerate() {
                frost.paint(slot, scene, bounds, area, window, cx);
            }
        } else {
            for label in scene.labels.iter().chain(&scene.region_labels) {
                paint_label(label, origin, window, cx);
            }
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
        let image = Image::from_bytes(ImageFormat::PNM, radial.pam())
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
    type StarQuads = ((Bounds<Pixels>, f32, Color), Vec<gpui::PaintQuad>);
    thread_local! {
        static CACHE: RefCell<Option<StarQuads>> = const { RefCell::new(None) };
    }
    CACHE.with_borrow_mut(|cache| {
        let key = (bounds, scale, color);
        if cache.as_ref().is_none_or(|(old, _)| *old != key) {
            *cache = Some((key, star_quads(color, bounds, scale)));
        }
        if let Some((_, quads)) = cache {
            window.paint_layer(|window| {
                for quad in quads.iter() {
                    window.paint_quad(quad.clone());
                }
            });
        }
    });
}

fn star_quads(color: Color, bounds: Bounds<Pixels>, scale: f32) -> Vec<gpui::PaintQuad> {
    let mut quads = Vec::new();
    let left = (f32::from(bounds.origin.x) * scale).round();
    let top = (f32::from(bounds.origin.y) * scale).round();
    let width = f32::from(bounds.size.width) * scale;
    let height = f32::from(bounds.size.height) * scale;
    let color = hsla(color);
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
                quads.push(fill(area, color.opacity(alpha)));
            }
        }
    }
    quads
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

fn label_line(label: &LabelDraw, callout: bool, window: &mut Window) -> gpui::ShapedLine {
    let style = window.text_style();
    let mut font = style.font();
    if label.bold {
        font.weight = FontWeight::SEMIBOLD;
    } else if callout {
        font.weight = FontWeight::MEDIUM;
    }
    let key = LabelKey {
        text: label.text.clone(),
        font,
        size: label.size.to_bits(),
        color: (label.color.rgb_u32(), label.color.a.to_bits()),
    };
    LABEL_LINES.with_borrow_mut(|lines| {
        lines.line(key, |key| {
            let mut run = style.to_run(key.text.len());
            run.font = key.font.clone();
            run.color = hsla(label.color);
            window
                .text_system()
                .shape_line(key.text.clone(), px(label.size), &[run], None)
        })
    })
}

fn paint_label(label: &LabelDraw, origin: Point<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let line = label_line(label, false, window);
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

/// GPUI cannot read back the compositor. Rasterize only the glass footprint and
/// a three-sigma apron at 6px per sample, then convolve at sigma 12px. The
/// translucent panel above this sprite supplies the tint and border.
#[derive(Default)]
pub(in crate::views) struct FrostCache(RefCell<[Option<FrostImage>; 2]>);
struct FrostImage {
    scene: std::rc::Weak<Scene>,
    area: Bounds<Pixels>,
    image: Arc<RenderImage>,
}
pub(in crate::views) struct Frost {
    pub cache: Rc<FrostCache>,
    pub card: std::cell::Cell<Option<Bounds<Pixels>>>,
    pub hint: std::cell::Cell<Option<Bounds<Pixels>>>,
    /// The section information's measured bounds, which labels keep clear of. No glass.
    pub info: std::cell::Cell<Option<Bounds<Pixels>>>,
    pub base: Color,
}

impl FrostCache {
    pub(in crate::views) fn release_images(&self, cx: &mut gpui::App) {
        LABEL_LINES.with_borrow_mut(|cache| cache.lines = Default::default());
        for radial in RADIALS.take().0 {
            if let Some(image) = radial.image {
                cx.drop_image(image, None);
            }
        }
        for frost in self.0.take().into_iter().flatten() {
            cx.drop_image(frost.image, None);
        }
    }
}

impl Frost {
    fn paint(
        &self,
        slot: usize,
        scene: &Rc<Scene>,
        view: Bounds<Pixels>,
        area: Option<Bounds<Pixels>>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        let entry = &mut self.cache.0.borrow_mut()[slot];
        let local = area.map(|a| Bounds::new(a.origin - view.origin, a.size));
        if let (Some(cached), Some(bounds)) = (&entry, area)
            && Some(cached.area) == local
            && std::ptr::eq(cached.scene.as_ptr(), Rc::as_ptr(scene))
        {
            let _ = window.paint_image(
                bounds,
                bounds,
                Corners::all(px(9.)),
                cached.image.clone(),
                0,
                false,
            );
            return;
        }
        if let Some(old) = entry.take() {
            cx.drop_image(old.image, Some(window));
        }
        let (Some(area), Some(local)) = (area, local) else {
            return;
        };
        const STEP: f32 = 6.;
        const PAD: usize = 6;
        let w = (f32::from(area.size.width) / STEP).ceil() as usize + 2 * PAD;
        let h = (f32::from(area.size.height) / STEP).ceil() as usize + 2 * PAD;
        if w <= 2 * PAD || h <= 2 * PAD {
            return;
        }
        let x0 = f32::from(area.origin.x - view.origin.x) - STEP * PAD as f32;
        let y0 = f32::from(area.origin.y - view.origin.y) - STEP * PAD as f32;
        let mut grid = vec![self.base; w * h];
        let vw = f32::from(view.size.width);
        let vh = f32::from(view.size.height);
        if let Some(sky) = &scene.sky {
            for (i, cell) in grid.iter_mut().enumerate() {
                let x = x0 + (i % w) as f32 * STEP;
                let y = y0 + (i / w) as f32 * STEP;
                *cell = sky.edge.alpha(1.).mix(
                    self.base,
                    sky.edge.a
                        * ((x / vw - 0.5).hypot(y / vh - 0.5) * std::f32::consts::SQRT_2).min(1.),
                );
            }
        }
        for halo in scene
            .core_glows
            .iter()
            .chain(&scene.arm_glows)
            .chain(scene.sky.iter().flat_map(|_| &scene.halos))
        {
            let [x, y] = halo.at;
            let r = halo.radius;
            let cols = (((x - r - x0) / STEP) as usize)..w.min(((x + r - x0) / STEP) as usize + 1);
            for row in ((y - r - y0) / STEP) as usize..h.min(((y + r - y0) / STEP) as usize + 1) {
                for col in cols.clone() {
                    let d = (x0 + col as f32 * STEP - x).hypot(y0 + row as f32 * STEP - y);
                    let cell = &mut grid[row * w + col];
                    *cell = halo
                        .color
                        .alpha(1.)
                        .mix(*cell, halo.color.a * (1. - d / r).max(0.));
                }
            }
        }
        let mut splat = |[x, y]: Vec2, color: Color, coverage: f32| {
            let col = ((x - x0) / STEP).floor() as isize;
            let row = ((y - y0) / STEP).floor() as isize;
            if col >= 0 && row >= 0 && col < w as isize && row < h as isize {
                let cell = &mut grid[row as usize * w + col as usize];
                *cell = color.alpha(1.).mix(*cell, (coverage * color.a).min(1.));
            }
        };
        if let Some(sky) = &scene.sky {
            for star in stars() {
                splat(
                    [star.at[0] * vw, star.at[1] * vh],
                    sky.star.alpha(star.alpha),
                    (star.side / STEP).powi(2),
                );
            }
        }
        for batch in &scene.edges {
            for edge in &batch.edges {
                let [x, y] = edge.from;
                let [u, v] = edge.to;
                if x.max(u) < x0
                    || y.max(v) < y0
                    || x.min(u) > x0 + w as f32 * STEP
                    || y.min(v) > y0 + h as f32 * STEP
                {
                    continue;
                }
                let n = ((u - x).hypot(v - y) / STEP).ceil().max(1.) as usize;
                for i in 0..n {
                    let t = i as f32 / n as f32;
                    splat(
                        [x + (u - x) * t, y + (v - y) * t],
                        batch.color,
                        edge.start_width / STEP,
                    );
                }
            }
        }
        for node in scene.decorative.iter().chain(&scene.nodes) {
            splat(
                node.at,
                node.fill,
                std::f32::consts::PI * (node.radius / STEP).powi(2),
            );
        }
        // Normalized 13-tap Gaussian, separable in x and y.
        let weights = [
            0.199676, 0.176213, 0.121109, 0.064825, 0.027023, 0.008773, 0.002218,
        ];
        let blur = |src: &[Color], i: usize, stride: usize| {
            let mut rgb = [0f32; 3];
            for j in 0..=2 * PAD {
                let c = src[i + j * stride - PAD * stride];
                let a = weights[j.abs_diff(PAD)];
                rgb[0] += a * c.r as f32;
                rgb[1] += a * c.g as f32;
                rgb[2] += a * c.b as f32;
            }
            Color {
                r: rgb[0].round() as u8,
                g: rgb[1].round() as u8,
                b: rgb[2].round() as u8,
                a: 1.,
            }
        };
        let mut rows = grid.clone();
        for y in 0..h {
            for x in PAD..w - PAD {
                rows[y * w + x] = blur(&grid, y * w + x, 1);
            }
        }
        let mut bytes = format!("P6\n{} {}\n255\n", w - 2 * PAD, h - 2 * PAD).into_bytes();
        for y in PAD..h - PAD {
            for x in PAD..w - PAD {
                let c = blur(&rows, y * w + x, w);
                bytes.extend([c.r, c.g, c.b]);
            }
        }
        if let Ok(image) =
            Image::from_bytes(ImageFormat::PNM, bytes).to_image_data(cx.svg_renderer())
        {
            let _ = window.paint_image(area, area, Corners::all(px(9.)), image.clone(), 0, false);
            *entry = Some(FrostImage {
                scene: Rc::downgrade(scene),
                area: local,
                image,
            });
        }
    }
}
