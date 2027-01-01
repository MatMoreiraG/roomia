//! Small drawing pieces shared by the views: colour conversion, fonts, icons, the tinted card,
//! pills and dots. Every colour, size and font comes from the theme.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub mod chat;
pub mod chat_activity;
pub mod chat_links;
pub mod chat_prose;
pub mod composer;

use gpui::{
    Animation, AnimationExt, AnyElement, AnyView, App, AppContext, BoxShadow, Context,
    DispatchPhase, Div, Font, FontFallbacks, FontFeatures, FontWeight, HitboxBehavior, Hsla,
    IntoElement, LineCap, LineJoin, MouseButton, MouseDownEvent, MouseUpEvent, ParentElement,
    PathBuilder, PathStyle, Pixels, Point, Render, Rgba, SharedString, StrokeOptions, Styled,
    Window, WindowBackgroundAppearance, canvas, div, fill, font, linear_color_stop,
    linear_gradient, point, prelude::FluentBuilder, px, relative,
};

use crate::state::agent_icon::{AgentIcon, ChairGlyph};
use crate::theme::{Color, Theme};

pub fn hsla(color: Color) -> Hsla {
    Rgba {
        r: f32::from(color.r) / 255.0,
        g: f32::from(color.g) / 255.0,
        b: f32::from(color.b) / 255.0,
        a: color.a,
    }
    .into()
}

/// Disables contextual alternates and ligatures so ids such as `3x141` keep a literal `x`.
pub fn no_ligatures() -> FontFeatures {
    FontFeatures::new(vec![
        (gpui::FontFeatureTag::expect_valid(*b"calt"), 0),
        (gpui::FontFeatureTag::expect_valid(*b"liga"), 0),
        (gpui::FontFeatureTag::expect_valid(*b"clig"), 0),
    ])
}

/// The interface, reading and monospace fonts, resolved against the installed families.
#[derive(Clone)]
pub struct Fonts {
    pub ui: Font,
    pub read: Font,
    pub mono: Font,
    pub ui_family: String,
}

impl Fonts {
    pub fn resolve(theme: &Theme, cx: &App) -> Self {
        let installed = cx.text_system().all_font_names();
        let pick = |wanted: &[String]| -> Font {
            let mut available = wanted.iter().filter_map(|family| {
                if family.eq_ignore_ascii_case("system-ui") {
                    return Some(Font::default().family.to_string());
                }
                installed
                    .iter()
                    .find(|name| name.eq_ignore_ascii_case(family))
                    .cloned()
            });
            let family = available.next().or_else(|| wanted.first().cloned());
            let mut chosen = family.map_or_else(Font::default, font);
            chosen.weight = FontWeight(theme.sizes.text_weight);
            let rest: Vec<_> = available
                .filter(|name| name.as_str() != &*chosen.family)
                .collect();
            if !rest.is_empty() {
                chosen.fallbacks = Some(FontFallbacks(Arc::new(rest)));
            }
            chosen
        };
        let ui = pick(&theme.fonts.ui);
        Self {
            ui_family: ui.family.to_string(),
            ui,
            read: pick(&theme.fonts.read),
            mono: pick(&theme.fonts.mono),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Icon {
    Side,
    Chat,
    Jobs,
    Memory,
    Code,
    File,
    Folder,
    Plus,
    Close,
    Gear,
    Lock,
    Plug,
    Person,
    Token,
    Book,
    Stop,
    Down,
    Hand,
    Check,
}

fn draw_icon(window: &mut Window, origin: Point<Pixels>, icon: Icon, color: Hsla, s: f32) {
    // design.js uses a 24-unit viewBox for every interface icon.
    let scale = s / 24.;
    let delta = |x: f32, y: f32| point(px(x * scale), px(y * scale));
    let o = |x, y| origin + delta(x, y);
    let width = 1.7 * scale;
    let mut p = round_stroke(width);
    let poly = |p: &mut PathBuilder, points: &[(f32, f32)]| {
        p.move_to(o(points[0].0, points[0].1));
        for &(x, y) in &points[1..] {
            p.line_to(o(x, y));
        }
    };
    let ellipse = |p: &mut PathBuilder, x: f32, y: f32, rx: f32, ry: f32| {
        p.move_to(o(x + rx, y));
        p.arc_to(delta(rx, ry), px(0.), true, true, o(x - rx, y));
        p.arc_to(delta(rx, ry), px(0.), true, true, o(x + rx, y));
    };
    match icon {
        Icon::Side => {
            poly(&mut p, &[(3., 4.), (21., 4.), (21., 20.), (3., 20.)]);
            p.close();
            poly(&mut p, &[(9., 4.), (9., 20.)]);
        }
        Icon::Chat => {
            poly(&mut p, &[(6., 4.), (18., 4.)]);
            p.curve_to(o(21., 7.), o(21., 4.));
            p.line_to(o(21., 16.));
            p.curve_to(o(18., 18.), o(21., 18.));
            p.line_to(o(9., 18.));
            p.line_to(o(4., 21.));
            p.line_to(o(4., 7.));
            p.curve_to(o(6., 4.), o(4., 4.));
            p.close();
            poly(&mut p, &[(8., 9.), (17., 9.)]);
            poly(&mut p, &[(8., 13.), (13., 13.)]);
        }
        Icon::Jobs => {
            for (y, end) in [(6., 21.), (12., 18.), (18., 16.)] {
                poly(&mut p, &[(9., y), (end, y)]);
                poly(&mut p, &[(3., y), (4., y)]);
            }
        }
        Icon::Memory => {
            for (x, y) in [(6., 5.), (18., 8.), (11., 18.)] {
                ellipse(&mut p, x, y, 3., 3.);
            }
            poly(&mut p, &[(9., 6.), (15., 7.)]);
            poly(&mut p, &[(7., 8.), (10., 15.)]);
            poly(&mut p, &[(13., 16.), (17., 11.)]);
        }
        Icon::Code => {
            poly(&mut p, &[(7., 7.), (2., 12.), (7., 17.)]);
            poly(&mut p, &[(17., 7.), (22., 12.), (17., 17.)]);
            poly(&mut p, &[(13., 4.), (11., 20.)]);
        }
        Icon::File => {
            poly(
                &mut p,
                &[(5., 3.), (14., 3.), (19., 8.), (19., 21.), (5., 21.)],
            );
            p.close();
            poly(&mut p, &[(14., 3.), (14., 9.), (19., 9.)]);
        }
        Icon::Folder => {
            poly(
                &mut p,
                &[
                    (3., 5.),
                    (10., 5.),
                    (12., 7.),
                    (21., 7.),
                    (21., 19.),
                    (3., 19.),
                ],
            );
            p.close();
        }
        Icon::Plus => {
            poly(&mut p, &[(12., 5.), (12., 19.)]);
            poly(&mut p, &[(5., 12.), (19., 12.)]);
        }
        Icon::Close => {
            poly(&mut p, &[(6., 6.), (18., 18.)]);
            poly(&mut p, &[(6., 18.), (18., 6.)]);
        }
        Icon::Gear => {
            poly(
                &mut p,
                &[
                    (10., 3.),
                    (14., 3.),
                    (14.7, 5.2),
                    (16.9, 6.5),
                    (19.2, 6.1),
                    (21.2, 9.7),
                    (19.6, 11.6),
                    (19.6, 13.4),
                    (21.2, 15.3),
                    (19.2, 18.9),
                    (16.8, 18.4),
                    (14.7, 19.6),
                    (14., 22.),
                    (10., 22.),
                    (9.3, 19.6),
                    (7.2, 18.4),
                    (4.8, 18.9),
                    (2.8, 15.3),
                    (4.4, 13.4),
                    (4.4, 11.6),
                    (2.8, 9.7),
                    (4.8, 6.1),
                    (7.1, 6.5),
                    (9.3, 5.2),
                ],
            );
            p.close();
            ellipse(&mut p, 12., 12.5, 3.4, 3.4);
        }
        Icon::Lock => {
            poly(&mut p, &[(5., 10.), (19., 10.), (19., 21.), (5., 21.)]);
            p.close();
            poly(&mut p, &[(8., 10.), (8., 7.)]);
            p.arc_to(delta(4., 4.), px(0.), true, true, o(16., 7.));
            p.line_to(o(16., 10.));
            poly(&mut p, &[(12., 15.), (12., 16.)]);
        }
        Icon::Plug => {
            for x in [9., 15.] {
                poly(&mut p, &[(x, 3.), (x, 8.)]);
            }
            poly(&mut p, &[(5., 8.), (19., 8.)]);
            poly(&mut p, &[(17., 8.), (17., 12.)]);
            p.arc_to(delta(5., 5.), px(0.), false, true, o(7., 12.));
            p.line_to(o(7., 8.));
            poly(&mut p, &[(12., 17.), (12., 21.)]);
        }
        Icon::Person => {
            ellipse(&mut p, 12., 7., 4., 4.);
            p.move_to(o(4., 21.));
            p.arc_to(delta(8., 7.), px(0.), false, true, o(20., 21.));
        }
        Icon::Token => {
            ellipse(&mut p, 12., 7., 9., 4.);
            poly(&mut p, &[(3., 7.), (3., 17.)]);
            p.cubic_bezier_to(o(21., 17.), o(3., 22.), o(21., 22.));
            p.line_to(o(21., 7.));
            p.move_to(o(3., 12.));
            p.cubic_bezier_to(o(21., 12.), o(3., 17.), o(21., 17.));
        }
        Icon::Book => {
            p.move_to(o(12., 6.));
            p.curve_to(o(2., 5.), o(8., 3.));
            p.line_to(o(2., 19.));
            p.curve_to(o(12., 20.), o(8., 17.));
            p.curve_to(o(22., 19.), o(16., 17.));
            p.line_to(o(22., 5.));
            p.curve_to(o(12., 6.), o(16., 3.));
            p.line_to(o(12., 20.));
        }
        Icon::Stop => {
            poly(&mut p, &[(6., 6.), (18., 6.), (18., 18.), (6., 18.)]);
            p.close();
        }
        Icon::Down => poly(&mut p, &[(6., 9.), (12., 15.), (18., 9.)]),
        Icon::Check => poly(&mut p, &[(4., 12.), (9., 17.), (20., 6.)]),
        Icon::Hand => {
            let radius = |r| delta(r, r);
            p.move_to(o(6., 13.));
            p.line_to(o(6., 5.));
            p.arc_to(radius(1.5), px(0.), false, true, o(9., 5.));
            p.line_to(o(9., 11.));
            p.line_to(o(9., 3.));
            p.arc_to(radius(1.5), px(0.), false, true, o(12., 3.));
            p.line_to(o(12., 11.));
            p.line_to(o(12., 4.));
            p.arc_to(radius(1.5), px(0.), false, true, o(15., 4.));
            p.line_to(o(15., 11.));
            p.line_to(o(15., 6.));
            p.arc_to(radius(1.5), px(0.), false, true, o(18., 6.));
            p.line_to(o(18., 14.));
            p.arc_to(radius(7.), px(0.), false, true, o(6., 19.));
            p.line_to(o(2., 13.));
            p.cubic_bezier_to(o(4., 11.), o(1., 11.), o(3., 10.));
            p.line_to(o(6., 13.));
        }
    }
    if let Ok(path) = p.build() {
        window.paint_path(path, color);
    }
}

fn round_stroke(width: f32) -> PathBuilder {
    PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        miter_limit: 4.,
    }))
}

fn draw_agent_icon(
    window: &mut Window,
    origin: Point<Pixels>,
    icon: AgentIcon,
    color: Hsla,
    s: f32,
) {
    let o = |x: f32, y: f32| origin + point(px(x * s / 14.), px(y * s / 14.));
    let mut path = round_stroke(1.4 * s / 14.);
    let poly = |path: &mut PathBuilder, points: &[(f32, f32)]| {
        path.move_to(o(points[0].0, points[0].1));
        for &(x, y) in &points[1..] {
            path.line_to(o(x, y));
        }
    };
    match icon {
        AgentIcon::Claude => poly(
            &mut path,
            &[
                (7., 1.),
                (8.5, 5.5),
                (13., 7.),
                (8.5, 8.5),
                (7., 13.),
                (5.5, 8.5),
                (1., 7.),
                (5.5, 5.5),
                (7., 1.),
            ],
        ),
        // Provider marks use design.js mark()'s own fills and stroke width.
        AgentIcon::ClaudeAi | AgentIcon::GeminiAi | AgentIcon::Codex => {
            let scale = s / 24.;
            let center = origin + point(px(s / 2.), px(s / 2.));
            path = if icon == AgentIcon::Codex {
                round_stroke(1.65 * scale)
            } else {
                // Overlapping spokes share a solid center in the SVG.
                PathBuilder::fill().with_style(PathStyle::Fill(gpui::FillOptions {
                    fill_rule: gpui::FillRule::NonZero,
                }))
            };
            let copies = match icon {
                AgentIcon::ClaudeAi => 12,
                AgentIcon::Codex => 6,
                _ => 1,
            };
            for i in 0..copies {
                let angle = i as f32 * std::f32::consts::TAU / copies as f32;
                let (sin, cos) = angle.sin_cos();
                let at = |x: f32, y: f32| {
                    let (x, y) = ((x - 12.) * scale, (y - 12.) * scale);
                    center + point(px(x * cos - y * sin), px(x * sin + y * cos))
                };
                match icon {
                    AgentIcon::ClaudeAi => {
                        let top = if i % 2 == 0 { 0. } else { 2. };
                        path.move_to(at(10.9, 12.));
                        path.line_to(at(10.5, top));
                        path.line_to(at(13., top));
                        path.line_to(at(13.1, 12.));
                        path.close();
                    }
                    AgentIcon::Codex => {
                        let r = px(5.1 * scale);
                        path.move_to(at(8., 14.3));
                        path.line_to(at(8., 6.9));
                        path.arc_to(point(r, r), px(0.), false, true, at(17.6, 4.8));
                        path.move_to(at(8., 9.7));
                        path.line_to(at(15., 5.7));
                    }
                    _ => {
                        path.move_to(at(12., 0.));
                        path.curve_to(at(24., 12.), at(14., 10.));
                        path.curve_to(at(12., 24.), at(14., 14.));
                        path.curve_to(at(0., 12.), at(10., 14.));
                        path.curve_to(at(12., 0.), at(10., 10.));
                        path.close();
                    }
                }
            }
        }
        AgentIcon::Agy => {
            poly(
                &mut path,
                &[
                    (7., 1.),
                    (8., 5.5),
                    (13., 7.),
                    (8., 8.),
                    (7., 13.),
                    (6., 8.),
                    (1., 7.),
                    (6., 5.5),
                    (7., 1.),
                ],
            );
            poly(&mut path, &[(11., 1.), (11., 4.)]);
            poly(&mut path, &[(9.5, 2.5), (12.5, 2.5)]);
        }
        AgentIcon::OpenCode => {
            let unit = s / 24.;
            let rect = |x: f32, y: f32, w: f32, h: f32| gpui::Bounds {
                origin: origin + point(px(x * unit), px(y * unit)),
                size: gpui::size(px(w * unit), px(h * unit)),
            };
            for edge in [
                rect(3., 2., 18., 4.),
                rect(3., 18., 18., 4.),
                rect(3., 6., 4., 12.),
                rect(17., 6., 4., 12.),
            ] {
                window.paint_quad(fill(edge, color));
            }
            window.paint_quad(fill(rect(7., 10., 10., 8.), color.opacity(0.5)));
            return;
        }
        AgentIcon::Copilot => {
            poly(
                &mut path,
                &[
                    (2., 4.),
                    (4., 2.),
                    (10., 2.),
                    (12., 4.),
                    (12., 10.),
                    (10., 12.),
                    (4., 12.),
                    (2., 10.),
                    (2., 4.),
                ],
            );
            poly(&mut path, &[(4., 6.), (5., 5.)]);
            poly(&mut path, &[(9., 5.), (10., 6.)]);
            poly(&mut path, &[(5., 9.), (9., 9.)]);
        }
        AgentIcon::Cursor => poly(
            &mut path,
            &[
                (3., 1.),
                (11., 8.),
                (7.5, 8.5),
                (9., 12.),
                (7., 13.),
                (5.5, 9.5),
                (3., 12.),
                (3., 1.),
            ],
        ),
        AgentIcon::Devin => {
            poly(
                &mut path,
                &[
                    (4., 2.),
                    (7., 2.),
                    (10., 3.5),
                    (12., 7.),
                    (10., 10.5),
                    (7., 12.),
                    (4., 12.),
                    (4., 2.),
                ],
            );
            poly(&mut path, &[(2., 2.), (2., 12.)]);
        }
        AgentIcon::Local => {
            poly(
                &mut path,
                &[(2., 2.), (12., 2.), (12., 9.), (2., 9.), (2., 2.)],
            );
            poly(&mut path, &[(7., 9.), (7., 12.)]);
            poly(&mut path, &[(4., 12.), (10., 12.)]);
        }
        AgentIcon::Generic => poly(
            &mut path,
            &[
                (7., 1.),
                (9., 5.),
                (13., 7.),
                (9., 9.),
                (7., 13.),
                (5., 9.),
                (1., 7.),
                (5., 5.),
                (7., 1.),
            ],
        ),
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

pub fn icon(icon: Icon, size_px: f32, color: Color) -> impl IntoElement {
    let color = hsla(color);
    canvas(
        move |_, _, _| (),
        move |bounds, _, window, _| {
            let pad = (f32::from(bounds.size.width) - size_px).max(0.) * 0.5;
            draw_icon(
                window,
                bounds.origin + point(px(pad), px(pad)),
                icon,
                color,
                size_px,
            );
        },
    )
    .size(px(size_px))
    .flex_none()
}

pub fn agent_icon(icon: AgentIcon, size_px: f32, color: Color) -> impl IntoElement {
    let color = hsla(color);
    canvas(
        move |_, _, _| (),
        move |bounds, _, window, _| {
            let pad = (f32::from(bounds.size.width) - size_px).max(0.) * 0.5;
            draw_agent_icon(
                window,
                bounds.origin + point(px(pad), px(pad)),
                icon,
                color,
                size_px,
            );
        },
    )
    .size(px(size_px))
    .flex_none()
}

/// A chair's icon slot, `size_px` square like [`agent_icon`]: a small filled dot for a free chair.
pub fn chair_glyph(theme: &Theme, glyph: ChairGlyph, size_px: f32, color: Color) -> AnyElement {
    match glyph {
        ChairGlyph::Agent(icon) => agent_icon(icon, size_px, color).into_any_element(),
        ChairGlyph::Free => div()
            .size(px(size_px))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .size(px(theme.sizes.tint_dot))
                    .rounded_full()
                    .bg(hsla(color)),
            )
            .into_any_element(),
    }
}

pub fn tint_dot(theme: &Theme, tint: Color, filled: bool) -> Div {
    let d = theme.sizes.tint_dot;
    div()
        .size(px(d))
        .rounded_full()
        .flex_none()
        .when(filled, |el| {
            el.bg(hsla(tint)).shadow(vec![
                BoxShadow::new(px(0.), px(0.), hsla(tint.alpha(theme.opacity.dot_glow)))
                    .blur_radius(px(d - 1.)),
            ])
        })
        .when(!filled, |el| el.border_1().border_color(hsla(tint)))
}

/// A three-stop wash: GPUI gradients take two stops, so the card is split at the middle stop.
fn wash(tint: Color, stops: [f32; 3], middle: f32) -> Div {
    div()
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .child(div().flex_none().h(relative(middle)).bg(linear_gradient(
            180.,
            linear_color_stop(hsla(tint.alpha(stops[0])), 0.),
            linear_color_stop(hsla(tint.alpha(stops[1])), 1.),
        )))
        .child(div().flex_1().bg(linear_gradient(
            180.,
            linear_color_stop(hsla(tint.alpha(stops[1])), 0.),
            linear_color_stop(hsla(tint.alpha(stops[2])), 1.),
        )))
}

pub fn card(theme: &Theme, tint: Color, head: impl IntoElement, body: impl IntoElement) -> Div {
    card_shell(theme, tint, head).child(
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .px(px(theme.sizes.pad))
            .py(px(theme.sizes.card_body_pad_y()))
            .child(body),
    )
}

/// The tinted card shell, with a header row and optional body added by the caller.
fn card_shell(theme: &Theme, tint: Color, head: impl IntoElement) -> Div {
    let style = &theme.card;
    card_frame(theme, tint).child(
        div()
            .relative()
            .h(px(theme.sizes.card_head_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(theme.sizes.pad_small))
            .px(px(theme.sizes.pad))
            .bg(hsla(tint.alpha(style.head)))
            .border_b(px(theme.sizes.card_border_width))
            .border_color(hsla(tint.alpha(style.head_border)))
            .text_size(px(theme.sizes.text))
            .child(head),
    )
}

/// The card's border, background, wash and shadow.
fn card_frame(theme: &Theme, tint: Color) -> Div {
    let style = &theme.card;
    div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .relative()
        .flex()
        .flex_col()
        .rounded(px(theme.radii.card))
        .overflow_hidden()
        .border(px(theme.sizes.card_border_width))
        .border_color(hsla(tint.alpha(style.border)))
        .bg(hsla(theme.colors.card_base))
        .when(super::motion::shadow(), |el| {
            let mut shadows = Vec::with_capacity(2);
            if super::motion::glow() {
                shadows.push(
                    BoxShadow::new(px(0.), px(0.), hsla(tint.alpha(style.glow)))
                        .blur_radius(px(style.glow_blur)),
                );
            }
            shadows.push(
                BoxShadow::new(px(0.), px(style.shadow_offset), hsla(theme.colors.shadow))
                    .blur_radius(px(style.shadow_blur)),
            );
            el.shadow(shadows)
        })
        .child(wash(tint, style.wash, style.wash_middle))
}

/// A card head: bold title, and meta text pushed to the right.
pub fn card_head(
    theme: &Theme,
    title: impl Into<SharedString>,
    meta: impl Into<SharedString>,
) -> Div {
    div()
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(theme.sizes.pad_small))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(theme.sizes.text))
                .child(title.into()),
        )
        .child(div().flex_1())
        .child(
            div()
                .text_color(hsla(theme.colors.faint))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(meta.into()),
        )
}

pub fn pill(theme: &Theme, text: impl Into<SharedString>, color: Color, background: Color) -> Div {
    div()
        .flex_none()
        .px(px(theme.sizes.pad_small * 0.875))
        .rounded(px(theme.radii.pill))
        .text_size(px(theme.sizes.text_small))
        .line_height(px(theme.sizes.text_small + theme.sizes.icon_gap))
        .text_color(hsla(color))
        .bg(hsla(background))
        .child(text.into())
}

/// The ring of a control focused from the keyboard. It is drawn inside the edge: CSS also
/// puts 1px of its 2px outline outside, which an inset shadow cannot.
pub fn focus_ring(theme: &Theme) -> BoxShadow {
    BoxShadow::new(px(0.), px(0.), hsla(theme.colors.accent_2))
        .spread_radius(px(2.))
        .inset()
}

// A 2px outline offset by -1px straddles the edge. Keep focus_ring for
// callers that can only supply a single, fully inset shadow.
fn focus_outline(theme: &Theme) -> Vec<BoxShadow> {
    let edge = BoxShadow::new(px(0.), px(0.), hsla(theme.colors.accent_2)).spread_radius(px(1.));
    vec![edge.clone().inset(), edge]
}

/// Where one control's hover fade stands.
#[derive(Default)]
struct HoverFade {
    hovered: bool,
    pressed: bool,
    from: f32,
    since: Option<Instant>,
}

impl HoverFade {
    /// The strength of the hover fill at `now`, and whether it has stopped changing. The curve
    /// is CSS `ease`, the default of `transition`.
    fn at(&self, now: Instant, beat: Duration) -> (f32, bool) {
        let target = if self.hovered { 1.0 } else { 0.0 };
        let Some(since) = self.since.filter(|_| !beat.is_zero()) else {
            return (target, true);
        };
        let t = now.duration_since(since).as_secs_f32() / beat.as_secs_f32();
        if t >= 1.0 {
            return (target, true);
        }
        let eased = super::motion::cubic_bezier(0.25, 0.1, 0.25, 1.0, t);
        (self.from + (target - self.from) * eased, false)
    }

    fn turn(&mut self, hovered: bool, now: Instant, beat: Duration) {
        if hovered != self.hovered {
            self.from = self.at(now, beat).0;
            self.since = Some(now);
            self.hovered = hovered;
        }
    }
}

/// The background fill that fades in under a hovered control. It goes in as the first child of a
/// `relative` element with an id, whose hover style redraws it when the pointer comes and goes.
fn hover_fill(theme: &Theme, radius: f32, tint: Color) -> impl IntoElement {
    let color = hsla(tint);
    let beat = Duration::from_millis(theme.motion.beat_ms);
    canvas(
        |bounds, window, cx| {
            let state = window.use_keyed_state("hover-fill", cx, |_, _| HoverFade::default());
            (window.insert_hitbox(bounds, HitboxBehavior::Normal), state)
        },
        move |bounds, (hitbox, state), window, cx| {
            let beat = if super::motion::moving() {
                beat
            } else {
                Duration::ZERO
            };
            let hovered = hitbox.is_hovered(window);
            let now = Instant::now();
            let (strength, settled, pressed) = state.update(cx, |fade, _| {
                fade.turn(hovered, now, beat);
                let (strength, settled) = fade.at(now, beat);
                (strength, settled, fade.pressed)
            });
            // While pressed the control's own `active` background shows alone.
            if !pressed && strength > 0.0 {
                window.paint_quad(fill(bounds, color.opacity(strength)).corner_radii(px(radius)));
            }
            if !settled {
                window.request_animation_frame();
            }
            let down = state.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                {
                    down.update(cx, |fade, _| fade.pressed = true);
                }
            });
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture {
                    state.update(cx, |fade, _| fade.pressed = false);
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

/// The states of a plain button: fading hover fill, ink text, pressed and keyboard focus.
/// Call it before the element gets children, and give the element no other `hover`.
pub fn pressable(element: gpui::Stateful<Div>, theme: &Theme, radius: f32) -> gpui::Stateful<Div> {
    use gpui::{InteractiveElement, StatefulInteractiveElement};
    let c = &theme.colors;
    element
        .relative()
        .cursor_pointer()
        .hover(|style| style.text_color(hsla(c.ink)))
        .active(|style| style.bg(hsla(c.hover)))
        .focus_visible(|style| {
            style
                .text_color(hsla(c.ink))
                .bg(hsla(c.quiet))
                .shadow(focus_outline(theme))
        })
        .child(hover_fill(theme, radius, c.quiet))
}

/// A disabled button: dimmed, with no pressed look. GPUI has no `help` cursor, so the arrow.
pub fn disabled(element: gpui::Stateful<Div>, theme: &Theme, primary: bool) -> gpui::Stateful<Div> {
    use gpui::StatefulInteractiveElement;
    // The fade canvas yields to the active style on mouse-down. Keep
    // the hover color there too so pressing a disabled action has no effect.
    let pressed = if primary {
        theme.colors.accent.brightness(1.12)
    } else {
        theme.colors.quiet
    };
    element
        .opacity(theme.opacity.disabled)
        .cursor_default()
        .active(|style| style.bg(hsla(pressed)))
}

fn button_base(theme: &Theme, id: impl Into<gpui::ElementId>) -> gpui::Stateful<Div> {
    use gpui::InteractiveElement;
    let s = &theme.sizes;
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(s.pad_small))
        .px(px(s.button_pad_x))
        .py(px(s.button_pad_y))
        .whitespace_nowrap()
        .rounded(px(theme.radii.button))
        .text_size(px(s.text))
        .line_height(px(s.text * s.line_height))
        .text_color(hsla(theme.colors.muted))
}

/// A borderless action with the standard button padding.
pub fn quiet_button(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<Div> {
    pressable(button_base(theme, id), theme, theme.radii.button).child(label.into())
}

/// Shared raised treatment for boxed buttons and fields.
pub fn boxed<E: Styled>(element: E, theme: &Theme) -> E {
    element
        .bg(hsla(theme.colors.raised))
        .border_1()
        .border_color(hsla(theme.colors.line))
        .rounded(px(theme.radii.input))
        .px(px(10.))
        .py(px(theme.sizes.button_pad_y))
}

/// A primary or boxed text action.
pub fn button(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    primary: bool,
) -> gpui::Stateful<Div> {
    use gpui::{InteractiveElement, StatefulInteractiveElement};
    let c = &theme.colors;
    let base = button_base(theme, id);
    let control = if primary {
        base.relative()
            .cursor_pointer()
            .bg(hsla(c.accent))
            .text_color(hsla(c.button_text))
            .font_weight(FontWeight::SEMIBOLD)
            .hover(|style| style.text_color(hsla(c.button_text)))
            .active(|style| style.bg(hsla(c.hover)))
            .focus_visible(|style| style.shadow(focus_outline(theme)))
            .child(hover_fill(
                theme,
                theme.radii.button,
                c.accent.brightness(1.12),
            ))
    } else {
        pressable(boxed(base, theme), theme, theme.radii.input)
    };
    control.child(label.into())
}

/// Compact boolean control. The caller supplies the label and activation handler.
pub fn checkbox(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    checked: bool,
    enabled: bool,
) -> gpui::Stateful<Div> {
    use gpui::{InteractiveElement, StatefulInteractiveElement};
    let c = &theme.colors;
    let edge = theme.sizes.icon_small + 2.;
    let control = div()
        .id(id)
        .role(gpui::Role::CheckBox)
        .aria_toggled(if checked {
            gpui::Toggled::True
        } else {
            gpui::Toggled::False
        })
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(edge))
        .rounded(px(theme.radii.input * 0.25))
        .border_1()
        .border_color(hsla(if checked { c.accent_2 } else { c.strong }))
        .bg(hsla(if checked { c.accent_2 } else { c.raised }))
        .when(checked, |el| {
            el.child(icon(Icon::Check, theme.sizes.icon_small, c.base))
        });
    if enabled {
        control
            .cursor_pointer()
            .hover(|style| {
                style.border_color(hsla(c.accent_2)).bg(hsla(if checked {
                    c.accent_2.brightness(1.12)
                } else {
                    c.quiet
                }))
            })
            .active(|style| style.bg(hsla(c.hover)))
            .focus_visible(|style| style.shadow(focus_outline(theme)))
    } else {
        control.opacity(theme.opacity.disabled).cursor_default()
    }
}

/// An on/off switch: a pill track with a knob, the accent when on.
pub fn toggle(theme: &Theme, id: impl Into<gpui::ElementId>, on: bool) -> gpui::Stateful<Div> {
    toggle_enabled(theme, id, on, true)
}

/// A [`toggle`] that can be disabled: faded, with a plain cursor and no hover change.
/// GPUI takes one hover style per element, so it is chosen here and not added by the caller.
pub fn toggle_enabled(
    theme: &Theme,
    id: impl Into<gpui::ElementId>,
    on: bool,
    enabled: bool,
) -> gpui::Stateful<Div> {
    use gpui::{InteractiveElement, StatefulInteractiveElement};
    let c = &theme.colors;
    let s = &theme.sizes;
    let height = s.button * 0.75;
    let knob = height - 2.0 * s.tiny;
    let border = if on { c.accent_2 } else { c.line };
    div()
        .id(id)
        .flex_none()
        .w(px(height * 1.8))
        .h(px(height))
        .p(px(s.tiny))
        .flex()
        .items_center()
        .when(on, |el| el.justify_end())
        .rounded(px(height * 0.5))
        .map(|el| {
            if enabled {
                el.cursor_pointer()
            } else {
                el.cursor_default().opacity(theme.opacity.disabled)
            }
        })
        .bg(hsla(if on { c.accent } else { c.raised }))
        .border_1()
        .border_color(hsla(border))
        .when(enabled, |el| {
            el.hover(|style| style.border_color(hsla(c.accent_2)))
                .active(|style| style.bg(hsla(c.hover)))
                .focus_visible(|style| style.shadow(focus_outline(theme)))
        })
        .child(div().size(px(knob - 2.0)).rounded_full().bg(hsla(if on {
            c.text
        } else {
            c.muted
        })))
}

/// Faint text for an empty or not yet wired area.
pub fn note(theme: &Theme, text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(theme.sizes.text_label))
        .text_color(hsla(theme.colors.faint))
        .py(px(theme.sizes.pad_small))
        .child(text.into())
}

/// A small hover label, such as a room's full path.
pub struct Tip {
    text: SharedString,
    theme: Arc<Theme>,
    font: Font,
    max_width: Option<f32>,
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        div()
            .px(px(theme.sizes.pad_small * 0.75))
            .py(px(theme.sizes.pad_small * 0.25))
            .rounded(px(theme.radii.button))
            .bg(hsla(theme.colors.raised))
            .border_1()
            .border_color(hsla(theme.colors.line))
            .font(self.font.clone())
            .text_size(px(theme.sizes.text_small))
            .text_color(hsla(theme.colors.text))
            .when_some(self.max_width, |el, width| el.max_w(px(width)))
            .child(self.text.clone())
    }
}

pub fn tip(
    text: SharedString,
    theme: Arc<Theme>,
    font: Font,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    tooltip(text, theme, font, None)
}

pub fn wrapped_tip(
    text: SharedString,
    theme: Arc<Theme>,
    font: Font,
    max_width: f32,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    tooltip(text, theme, font, Some(max_width))
}

fn tooltip(
    text: SharedString,
    theme: Arc<Theme>,
    font: Font,
    max_width: Option<f32>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_, cx| {
        let (text, theme, font) = (text.clone(), theme.clone(), font.clone());
        cx.new(|_| Tip {
            text,
            theme,
            font,
            max_width,
        })
        .into()
    }
}

/// The shade under a floating surface, unless shadows are off.
pub fn card_shadow<E: Styled + FluentBuilder>(element: E, theme: &Theme) -> E {
    element.when(super::motion::shadow(), |el| {
        el.shadow(vec![surface_shadow(theme)])
    })
}

fn surface_shadow(theme: &Theme) -> BoxShadow {
    BoxShadow::new(
        px(0.),
        px(theme.card.shade_offset),
        hsla(theme.colors.scrim),
    )
    // GPUI takes the Gaussian's sigma, half of a CSS blur radius.
    .blur_radius(px(theme.card.shade_blur / 2.0))
}

/// The motion gate always takes precedence over the preview style.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Effect {
    Off,
    Calm,
    Kinetic,
    Orbit,
    Prism,
}

pub(super) fn effect() -> Effect {
    if !super::motion::moving() {
        return Effect::Off;
    }
    static STYLE: std::sync::OnceLock<Effect> = std::sync::OnceLock::new();
    *STYLE.get_or_init(|| match std::env::var("ROOMIA_MOTION_STYLE").as_deref() {
        Ok("Calm") => Effect::Calm,
        Ok("Orbit") => Effect::Orbit,
        Ok("Prism") => Effect::Prism,
        Ok("Off") => Effect::Off,
        _ => Effect::Kinetic,
    })
}

pub(super) fn enter(el: Div, id: impl Into<gpui::ElementId>, theme: &Theme) -> AnyElement {
    if effect() == Effect::Off || theme.motion.beat_ms == 0 {
        return el.into_any_element();
    }
    el.with_animation(
        id,
        Animation::new(Duration::from_millis(theme.motion.beat_ms))
            .with_easing(|t| super::motion::bezier(super::motion::EASE, t)),
        |el, t| el.relative().top(px(5. * (1. - t))).opacity(t),
    )
    .into_any_element()
}

// Menus use priority 1. GPUI sorts each deferred draw round separately.
pub(super) const DIALOG_PRIORITY: usize = 2;

/// For windows that receive the complete dialog, keep its containing block window-sized.
pub(super) fn dialog_layer(theme: &Theme, id: &'static str, overlay: impl IntoElement) -> Div {
    div().absolute().inset_0().overflow_hidden().child(
        gpui::deferred(enter(div().size_full().child(overlay), id, theme))
            .with_priority(DIALOG_PRIORITY),
    )
}

pub(super) fn diff_number(theme: &Theme, index: usize) -> Div {
    div()
        .w(px(36.))
        .whitespace_nowrap()
        .flex_none()
        .pr(px(14.))
        .text_right()
        .text_color(hsla(theme.colors.faint))
        .child((index + 1).to_string())
}

/// The card of a dialog drawn over the window.
pub fn modal_card(theme: &Theme, width: f32) -> Div {
    floating_surface(theme)
        .overflow_hidden()
        .w(px(width))
        .p(px(20.))
        .gap(px(theme.sizes.pad_small))
        .text_size(px(theme.sizes.text_label))
}

fn floating_surface(theme: &Theme) -> Div {
    let c = &theme.colors;
    div()
        .flex()
        .flex_col()
        .rounded(px(theme.radii.dialog))
        .border_1()
        .border_color(hsla(c.strong))
        .bg(hsla(c.raised))
        .map(|el| card_shadow(el, theme))
        .text_color(hsla(c.text))
}

/// Keep the scrim and its input barrier stationary while the card enters.
pub struct ModalBackdrop<'a> {
    surface: gpui::Stateful<Div>,
    theme: &'a Theme,
}

impl Styled for ModalBackdrop<'_> {
    fn style(&mut self) -> &mut gpui::StyleRefinement {
        self.surface.style()
    }
}

impl gpui::InteractiveElement for ModalBackdrop<'_> {
    fn interactivity(&mut self) -> &mut gpui::Interactivity {
        self.surface.interactivity()
    }
}

impl gpui::StatefulInteractiveElement for ModalBackdrop<'_> {}

impl ModalBackdrop<'_> {
    pub fn child(self, card: impl IntoElement) -> gpui::Stateful<Div> {
        let slot = div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(card);
        self.surface.child(enter(slot, "modal-enter", self.theme))
    }
}

pub fn modal_backdrop(theme: &Theme, id: impl Into<gpui::ElementId>) -> ModalBackdrop<'_> {
    use gpui::InteractiveElement;
    // A 3px backdrop blur requires a GPUI backdrop texture sampling pass.
    ModalBackdrop {
        theme,
        surface: div()
            .id(id)
            .absolute()
            .inset_0()
            .flex()
            .overflow_hidden()
            .occlude()
            .bg(hsla(theme.colors.scrim)),
    }
}

#[cfg(test)]
mod modal_tests {
    use super::*;

    #[test]
    fn dialog_and_backdrop_contain_overflow() {
        let theme = Theme::default();
        let mut card = modal_card(&theme, 420.);
        let mut backdrop = modal_backdrop(&theme, "test-dialog");
        for style in [card.style(), backdrop.style()] {
            assert_eq!(style.overflow.x, Some(gpui::Overflow::Hidden));
            assert_eq!(style.overflow.y, Some(gpui::Overflow::Hidden));
        }
        assert_eq!(card.style().corner_radii.top_left, Some(px(20.).into()));
    }

    #[test]
    fn dialog_shadow_uses_scrim_and_css_blur_units() {
        let mut theme = Theme::default();
        let shadow = surface_shadow(&theme);
        assert_eq!(shadow.color, hsla(theme.colors.scrim));
        assert!((shadow.color.a - 0.34).abs() < 0.001);
        assert_eq!(shadow.offset, point(px(0.), px(12.)));
        assert_eq!(shadow.blur_radius, px(18.));
        theme.card.shade_blur = 24.;
        assert_eq!(surface_shadow(&theme).blur_radius, px(12.));
    }
}

fn modal_bar(theme: &Theme) -> Div {
    div()
        .flex_none()
        .mx(px(-20.))
        .px(px(17.))
        .py(px(12.))
        .bg(hsla(theme.colors.raised))
        .border_color(hsla(theme.colors.line))
}

pub fn modal_title(theme: &Theme, title: impl IntoElement) -> Div {
    modal_bar(theme)
        .mt(px(-20.))
        .rounded_t(px(theme.radii.dialog - 1.))
        .border_b_1()
        .text_size(px(theme.sizes.text_title))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(hsla(theme.colors.ink))
        .child(title)
}

/// The row of buttons at the bottom of a dialog.
pub fn modal_buttons(theme: &Theme) -> Div {
    modal_bar(theme)
        .mb(px(-20.))
        .rounded_b(px(theme.radii.dialog - 1.))
        .border_t_1()
        .flex()
        .flex_wrap()
        .justify_end()
        .gap(px(theme.sizes.pad_small))
}

/// The triangle before a section that opens and closes.
pub fn disclosure(theme: &Theme, expanded: bool) -> Div {
    div()
        .flex_none()
        .text_color(hsla(theme.colors.muted))
        .child(if expanded { "▾" } else { "▸" })
}

/// Sets the window's background when the wanted transparency differs from `applied`.
pub fn apply_appearance(
    window: &mut Window,
    applied: &mut Option<WindowBackgroundAppearance>,
    transparent: bool,
) {
    let appearance = if transparent {
        WindowBackgroundAppearance::Transparent
    } else {
        WindowBackgroundAppearance::Opaque
    };
    if *applied != Some(appearance) {
        window.set_background_appearance(appearance);
        *applied = Some(appearance);
    }
}

/// The surface of a floating menu; the caller places it.
pub struct MenuSurface<'a>(&'a Theme);

pub fn menu_surface(theme: &Theme) -> MenuSurface<'_> {
    MenuSurface(theme)
}

impl MenuSurface<'_> {
    pub fn id(self, id: impl Into<gpui::ElementId>) -> MenuCard {
        use gpui::InteractiveElement;
        let theme = self.0;
        let c = &theme.colors;
        let surface = floating_surface(theme)
            .p(px(5.))
            .min_w(px(178.))
            .max_w(px(420.))
            .text_size(px(13.))
            .id(id);
        MenuCard {
            surface,
            raised: c.raised,
            count: 0,
        }
    }
}

fn menu_item(item: impl IntoElement, index: usize, raised: Color) -> AnyElement {
    use super::motion::{EASE_OUT, bezier};
    let style = effect();
    if style == Effect::Off {
        return item.into_any_element();
    }
    let calm = style == Effect::Calm;
    let delay = if calm { 0 } else { 34 * index as u64 };
    let duration = if calm { 135 } else { 315 };
    let total = duration + delay;
    div()
        .relative()
        .flex_none()
        .flex()
        .flex_col()
        .child(item)
        .with_animation(
            ("menu-arrive", index),
            Animation::new(Duration::from_millis(total)),
            move |el, t| {
                let t = bezier(
                    EASE_OUT,
                    (t * total as f32 - delay as f32) / duration as f32,
                );
                let remaining = 1. - t;
                match style {
                    Effect::Calm => el.opacity(0.66 + 0.34 * t),
                    Effect::Prism => el.opacity(t).left(px(20. * remaining)),
                    // Approximate the projected face by clipping its height about the centre.
                    Effect::Orbit => {
                        let cover = 0.5 * (1. - (88_f32.to_radians() * remaining).cos());
                        let mask = || {
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .h(relative(cover))
                                .bg(hsla(raised))
                        };
                        el.opacity(t).when(cover > 0., |el| {
                            el.child(mask().top_0()).child(mask().bottom_0())
                        })
                    }
                    _ => el.opacity(t).top(px(-15. * remaining)),
                }
            },
        )
        .into_any_element()
}

/// Wrap each child as it is appended so loops and iterator-built menus stagger alike.
#[derive(gpui::IntoElement)]
pub struct MenuCard {
    surface: gpui::Stateful<Div>,
    count: usize,
    raised: Color,
}

impl Styled for MenuCard {
    fn style(&mut self) -> &mut gpui::StyleRefinement {
        self.surface.style()
    }
}

impl gpui::InteractiveElement for MenuCard {
    fn interactivity(&mut self) -> &mut gpui::Interactivity {
        self.surface.interactivity()
    }
}
impl gpui::StatefulInteractiveElement for MenuCard {}

impl ParentElement for MenuCard {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        for item in elements {
            self.surface
                .extend([menu_item(item, self.count, self.raised)]);
            self.count += 1;
        }
    }
}
impl gpui::RenderOnce for MenuCard {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.surface
    }
}

/// The card a dropdown's list is drawn in, under its button (the button's parent is `relative`).
pub fn menu_card(theme: &Theme, id: impl Into<gpui::ElementId>) -> MenuCard {
    use gpui::{InteractiveElement, StatefulInteractiveElement};
    let s = &theme.sizes;
    menu_surface(theme)
        .id(id)
        .absolute()
        .top(relative(1.))
        .left_0()
        .right_0()
        .mt(px(s.tiny))
        .max_h(px(s.top_menu_max_height))
        .overflow_y_scroll()
        .occlude()
}
