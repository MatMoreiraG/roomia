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

/// A point for [`Window::paint_points`] from logical window pixels. GPUI does not snap it to the
/// pixel grid, so a tiny dot keeps its size and moves by less than a pixel.
pub(in crate::views) fn point_sprite(
    [x, y]: Vec2,
    radius: f32,
    color: gpui::Hsla,
    shape: PointShape,
    scale: f32,
) -> PointSprite {
    PointSprite {
        center: point(px(x).scale(scale), px(y).scale(scale)),
        radius: px(radius).scale(scale),
        color,
        shape,
    }
}

/// Paints a radial glow of `color`, strongest at the centre and gone at `radius`.
pub(in crate::views) fn paint_glow(
    color: Color,
    origin: Point<Pixels>,
    center: Vec2,
    radius: f32,
    window: &mut Window,
) {
    let fade = radial_gradient(
        point(0.5, 0.5),
        size(0.5, 0.5),
        [
            linear_color_stop(hsla(color), 0.),
            linear_color_stop(hsla(color.alpha(0.)), 1.),
        ],
    );
    // The rounded corners keep the gradient's dithering inside the disc.
    window.paint_quad(fill(disc(origin, center, radius), fade).corner_radii(px(radius)));
}

/// CSS `radial-gradient(ellipse at center, transparent, edge)`, whose ellipse reaches the
/// corners. Over the view's base colour it is the gradient from that colour to `edge`.
fn sky_gradient(edge: Color) -> gpui::Background {
    use std::f32::consts::FRAC_1_SQRT_2;
    radial_gradient(
        point(0.5, 0.5),
        size(FRAC_1_SQRT_2, FRAC_1_SQRT_2),
        [
            linear_color_stop(hsla(edge.alpha(0.)), 0.),
            linear_color_stop(hsla(edge), 1.),
        ],
    )
}

fn paint_shape_dots(nodes: &[NodeDraw], origin: Point<Pixels>, window: &mut Window) {
    let scale = window.scale_factor();
    let [left, top] = [f32::from(origin.x), f32::from(origin.y)];
    let dots: Vec<PointSprite> = nodes
        .iter()
        .map(|node| {
            point_sprite(
                [left + node.at[0], top + node.at[1]],
                node.radius,
                hsla(node.fill),
                PointShape::Circle,
                scale,
            )
        })
        .collect();
    window.paint_points(&dots);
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
            window.paint_quad(fill(bounds, sky_gradient(sky.edge)));
            paint_stars(sky.star, bounds, window);
        }
        for glow in &scene.core_glows {
            paint_glow(glow.color, origin, glow.at, glow.radius, window);
        }
        // One layer, so the many overlapping glows stay one draw call.
        if !scene.arm_glows.is_empty() {
            window.paint_layer(|window| {
                for glow in &scene.arm_glows {
                    paint_glow(glow.color, origin, glow.at, glow.radius, window);
                }
            });
        }
        if scene.sky.is_some() {
            paint_shape_dots(&scene.decorative, origin, window);
            if !scene.halos.is_empty() {
                window.paint_layer(|window| {
                    for halo in &scene.halos {
                        paint_glow(halo.color, origin, halo.at, halo.radius, window);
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
                paint_glow(tint.alpha(0.6), origin, label.at, glow, window);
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
}

/// Stars in the sky.
const STARS: usize = 370;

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

/// Paints the stars as the mockup's canvas does: squares from their top left corner, which is
/// measured from the view's origin on a whole device pixel.
fn paint_stars(color: Color, bounds: Bounds<Pixels>, window: &mut Window) {
    window.paint_points(&star_sprites(color, bounds, window.scale_factor()));
}

pub(super) fn star_sprites(color: Color, bounds: Bounds<Pixels>, scale: f32) -> Vec<PointSprite> {
    let left = (f32::from(bounds.origin.x) * scale).round() / scale;
    let top = (f32::from(bounds.origin.y) * scale).round() / scale;
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    let color = hsla(color);
    stars()
        .iter()
        .map(|star| {
            let half = star.side / 2.0;
            point_sprite(
                [
                    left + star.at[0] * width + half,
                    top + star.at[1] * height + half,
                ],
                half,
                color.opacity(star.alpha),
                PointShape::Square,
                scale,
            )
        })
        .collect()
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
