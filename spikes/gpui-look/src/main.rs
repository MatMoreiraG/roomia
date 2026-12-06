//! Morphy look spike round 2: static shell matching v5.html in GPUI.
use gpui::{
    prelude::*, relative, App, Bounds, BoxShadow, Context, Font, FontFallbacks, FontWeight,
    HighlightStyle, LineCap, LineJoin, PathBuilder, PathStyle, SharedString, StrokeOptions,
    StyledText, Window, WindowBounds, WindowOptions, canvas, div, fill, font, hsla,
    linear_color_stop, linear_gradient, point, px, rgb, rgba, size, Hsla, Pixels, Rgba,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

// Palette from brief-v4.md / v5.html :root
const BASE: u32 = 0x121315;
const SIDE: u32 = 0x17181b;
const BAR: u32 = 0x151619;
const RAISED: u32 = 0x25262a;
const HOVER: u32 = 0x2f3035;
const TEXT: u32 = 0xf3f3f1;
const MUTED: u32 = 0xa4a6aa;
const FAINT: u32 = 0x8b8e94;
const GOOD: u32 = 0x3cc46b;
const BAD: u32 = 0xec835a;
const WARN: u32 = 0xe0a84a;
const ACCENT: u32 = 0x3446f0;
const ACCENT_2: u32 = 0x7d89f7;
const ACCENT_3: u32 = 0xc3caff;
const CARD_BASE: u32 = 0x17181a;
const GRAPH_BG: u32 = 0x111214;
/// Claude moss green from v5.html roomia tint `108,152,112`
const TINT_R: u8 = 108;
const TINT_G: u8 = 152;
const TINT_B: u8 = 112;

const SIDEBAR_W: f32 = 244.;
const TAB_H: f32 = 40.;
const ZONE_H: f32 = 128.;
const DOT_STEP: f32 = 18.;
const CARD_RADIUS: f32 = 11.;
const PANE_RADIUS: f32 = 11.;
const RAIL_W: f32 = 30.;

struct Room {
    name: &'static str,
    running: bool,
    working: u32,
    placed: bool,
}

const ROOMS: &[Room] = &[
    Room {
        name: "roomia",
        running: true,
        working: 1,
        placed: true,
    },
    Room {
        name: "web-shop",
        running: true,
        working: 1,
        placed: false,
    },
    Room {
        name: "mobile-app",
        running: false,
        working: 0,
        placed: false,
    },
    Room {
        name: "dotfiles",
        running: true,
        working: 2,
        placed: false,
    },
    Room {
        name: "old-experiments",
        running: false,
        working: 0,
        placed: false,
    },
    Room {
        name: "bench-work",
        running: false,
        working: 0,
        placed: false,
    },
];

#[derive(Clone, Copy)]
struct QuotaRow {
    account: &'static str,
    h5: u32,
    week: u32,
}

const QUOTA: &[QuotaRow] = &[
    QuotaRow {
        account: "claude-a",
        h5: 62,
        week: 41,
    },
    QuotaRow {
        account: "claude-b",
        h5: 18,
        week: 55,
    },
    QuotaRow {
        account: "openai",
        h5: 81,
        week: 30,
    },
];

#[derive(Clone, Copy)]
struct QueueRow {
    id: &'static str,
    what: &'static str,
    who: &'static str,
    status: &'static str,
}

const QUEUE: &[QueueRow] = &[
    QueueRow {
        id: "#412",
        what: "sandbox-tmp",
        who: "codex",
        status: "testing",
    },
    QueueRow {
        id: "#415",
        what: "model-reason",
        who: "claude3",
        status: "queued",
    },
    QueueRow {
        id: "#409",
        what: "docs-handoff",
        who: "opencode",
        status: "parked",
    },
];

const BOARD: &[QueueRow] = &[
    QueueRow {
        id: "",
        what: "Private /tmp in isolated checkouts",
        who: "codex",
        status: "testing",
    },
    QueueRow {
        id: "",
        what: "App mockup v4",
        who: "claude3",
        status: "doing",
    },
    QueueRow {
        id: "",
        what: "Container matrix rerun",
        who: "opencode",
        status: "queued",
    },
    QueueRow {
        id: "",
        what: "Unread-jobs guard",
        who: "claude2",
        status: "done",
    },
];

#[derive(Clone, Copy)]
struct Chair {
    name: &'static str,
    model: &'static str,
    state: &'static str,
    time: Option<&'static str>,
    tint: (u8, u8, u8),
}

const CHAIRS: &[Chair] = &[
    Chair {
        name: "codex",
        model: "gpt-6.2-astra",
        state: "working",
        time: Some("02:14"),
        tint: (92, 158, 150),
    },
    Chair {
        name: "claude3",
        model: "opus",
        state: "done",
        time: None,
        tint: (186, 150, 108),
    },
    Chair {
        name: "opencode",
        model: "deepseek",
        state: "queued",
        time: None,
        tint: (150, 130, 184),
    },
    Chair {
        name: "copilot",
        model: "gpt-6.1",
        state: "idle",
        time: None,
        tint: (184, 112, 140),
    },
    Chair {
        name: "local",
        model: "qwen-14b",
        state: "off",
        time: None,
        tint: (140, 142, 148),
    },
];

#[derive(Clone, Copy)]
struct GraphNode {
    x: f32,
    y: f32,
    r: f32,
    color: u32,
}

#[derive(Clone, Copy)]
struct GraphEdge {
    a: usize,
    b: usize,
}

struct GraphData {
    nodes: Vec<GraphNode>,
    edges: Vec<GraphEdge>,
}

fn line() -> Hsla {
    rgba(0xf3f3f11a).into()
}

fn line_soft() -> Hsla {
    rgba(0xf3f3f10f).into()
}

fn tint_rgba(a: f32) -> Rgba {
    Rgba {
        r: TINT_R as f32 / 255.,
        g: TINT_G as f32 / 255.,
        b: TINT_B as f32 / 255.,
        a,
    }
}

fn tint_hsla(a: f32) -> Hsla {
    tint_rgba(a).into()
}

fn rgb_tint(r: u8, g: u8, b: u8, a: f32) -> Hsla {
    Rgba {
        r: r as f32 / 255.,
        g: g as f32 / 255.,
        b: b as f32 / 255.,
        a,
    }
    .into()
}

fn pick_ui_font(cx: &App) -> Font {
    let names = cx.text_system().all_font_names();
    let lower: Vec<(String, String)> = names
        .iter()
        .map(|n| (n.clone(), n.to_ascii_lowercase()))
        .collect();
    let has = |needle: &str| lower.iter().any(|(_, l)| l == needle);
    let family = if has("inter tight") {
        "Inter Tight"
    } else if has("inter") {
        "Inter"
    } else if has("noto sans") {
        "Noto Sans"
    } else if has("liberation sans") {
        "Liberation Sans"
    } else {
        "sans-serif"
    };
    let mut fallbacks = Vec::new();
    for want in [
        "Inter Tight",
        "Inter",
        "Noto Sans",
        "Liberation Sans",
        "DejaVu Sans",
    ] {
        if want != family && has(&want.to_ascii_lowercase()) {
            fallbacks.push(want.to_string());
        }
    }
    let mut f = font(family);
    if !fallbacks.is_empty() {
        f.fallbacks = Some(FontFallbacks(Arc::new(fallbacks)));
    }
    f
}

fn pick_mono_font(cx: &App) -> Font {
    let names = cx.text_system().all_font_names();
    let lower: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let has = |needle: &str| lower.iter().any(|l| l == needle || l.starts_with(needle));
    let family = if has("jetbrains mono") {
        names
            .iter()
            .find(|n| n.to_ascii_lowercase().starts_with("jetbrains mono") && !n.contains("Nerd"))
            .map(|s| s.as_str())
            .unwrap_or("JetBrains Mono")
    } else if has("noto sans mono") {
        "Noto Sans Mono"
    } else if has("liberation mono") {
        "Liberation Mono"
    } else if has("adwaita mono") {
        "Adwaita Mono"
    } else {
        "monospace"
    };
    font(family)
}

fn stroke_round(width: f32) -> PathBuilder {
    PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        miter_limit: 4.,
    }))
}

fn paint_stroke(window: &mut Window, builder: PathBuilder, color: Hsla) {
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Plus,
    Minus,
    Side,
    Chat,
    Jobs,
    Board,
    Memory,
    Back,
    Fwd,
    LayTop,
    LayBottom,
    LaySplit,
    Chev,
    Folder,
    History,
    Edit,
    Close,
    Lock,
    Send,
    Undo,
    Redo,
    Fit,
    Expand,
}

fn draw_icon(window: &mut Window, origin: gpui::Point<Pixels>, icon: Icon, color: Hsla, s: f32) {
    let o = |x: f32, y: f32| origin + point(px(x * s / 14.), px(y * s / 14.));
    let mut p = stroke_round(1.3 * s / 14.);
    match icon {
        Icon::Plus => {
            p.move_to(o(7., 3.));
            p.line_to(o(7., 11.));
            p.move_to(o(3., 7.));
            p.line_to(o(11., 7.));
        }
        Icon::Minus => {
            p.move_to(o(3., 7.));
            p.line_to(o(11., 7.));
        }
        Icon::Side => {
            p.move_to(o(1.8, 4.5));
            p.line_to(o(1.8, 11.5));
            p.line_to(o(12.2, 11.5));
            p.line_to(o(12.2, 4.5));
            p.line_to(o(1.8, 4.5));
            p.move_to(o(5.3, 2.5));
            p.line_to(o(5.3, 11.5));
            // top of rect
            p.move_to(o(1.8, 2.5));
            p.line_to(o(12.2, 2.5));
            p.line_to(o(12.2, 4.5));
        }
        Icon::Chat => {
            p.move_to(o(2., 4.5));
            p.line_to(o(2., 10.5));
            p.line_to(o(12., 10.5));
            p.line_to(o(12., 4.5));
            p.line_to(o(2., 4.5));
            p.move_to(o(2., 2.5));
            p.line_to(o(12., 2.5));
            p.move_to(o(4.5, 10.5));
            p.line_to(o(4., 12.5));
            p.line_to(o(6.5, 10.5));
            p.move_to(o(4.8, 5.5));
            p.line_to(o(9.2, 5.5));
            p.move_to(o(4.8, 7.7));
            p.line_to(o(7.4, 7.7));
        }
        Icon::Jobs => {
            p.move_to(o(2.5, 4.));
            p.line_to(o(11.5, 4.));
            p.move_to(o(2.5, 7.));
            p.line_to(o(11.5, 7.));
            p.move_to(o(2.5, 10.));
            p.line_to(o(8.5, 10.));
        }
        Icon::Board => {
            p.move_to(o(2., 3.5));
            p.line_to(o(2., 11.5));
            p.line_to(o(6., 11.5));
            p.line_to(o(6., 3.5));
            p.line_to(o(2., 3.5));
            p.move_to(o(8., 3.5));
            p.line_to(o(8., 8.5));
            p.line_to(o(12., 8.5));
            p.line_to(o(12., 3.5));
            p.line_to(o(8., 3.5));
        }
        Icon::Memory => {
            // three dots + links approximated as strokes
            p.move_to(o(4., 4.5));
            p.line_to(o(4.1, 4.5));
            p.move_to(o(10., 5.));
            p.line_to(o(10.1, 5.));
            p.move_to(o(6.5, 10.));
            p.line_to(o(6.6, 10.));
            p.move_to(o(5.5, 4.6));
            p.line_to(o(8.5, 4.8));
            p.move_to(o(4.6, 6.));
            p.line_to(o(5.9, 8.6));
            p.move_to(o(9.3, 6.3));
            p.line_to(o(7.3, 8.7));
            // filled dots via quads below
        }
        Icon::Back => {
            p.move_to(o(11., 7.));
            p.line_to(o(3., 7.));
            p.move_to(o(6.5, 3.5));
            p.line_to(o(3., 7.));
            p.line_to(o(6.5, 10.5));
        }
        Icon::Fwd => {
            p.move_to(o(3., 7.));
            p.line_to(o(11., 7.));
            p.move_to(o(7.5, 3.5));
            p.line_to(o(11., 7.));
            p.line_to(o(7.5, 10.5));
        }
        Icon::LayTop => {
            p.move_to(o(2., 2.));
            p.line_to(o(12., 2.));
            p.line_to(o(12., 12.));
            p.line_to(o(2., 12.));
            p.line_to(o(2., 2.));
            p.move_to(o(2., 5.5));
            p.line_to(o(12., 5.5));
        }
        Icon::LayBottom => {
            p.move_to(o(2., 2.));
            p.line_to(o(12., 2.));
            p.line_to(o(12., 12.));
            p.line_to(o(2., 12.));
            p.line_to(o(2., 2.));
            p.move_to(o(2., 8.5));
            p.line_to(o(12., 8.5));
        }
        Icon::LaySplit => {
            p.move_to(o(2., 2.));
            p.line_to(o(12., 2.));
            p.line_to(o(12., 12.));
            p.line_to(o(2., 12.));
            p.line_to(o(2., 2.));
            p.move_to(o(2., 4.8));
            p.line_to(o(12., 4.8));
            p.move_to(o(2., 9.2));
            p.line_to(o(12., 9.2));
        }
        Icon::Chev => {
            p.move_to(o(4.5, 6.));
            p.line_to(o(7., 8.5));
            p.line_to(o(9.5, 6.));
        }
        Icon::Folder => {
            p.move_to(o(1.8, 4.2));
            p.line_to(o(1.8, 10.8));
            p.line_to(o(12.2, 10.8));
            p.line_to(o(12.2, 5.5));
            p.line_to(o(6.8, 5.5));
            p.line_to(o(5.5, 4.2));
            p.line_to(o(2.8, 4.2));
            p.line_to(o(1.8, 4.2));
        }
        Icon::History => {
            p.move_to(o(2.5, 7.));
            p.arc_to(point(px(4.5 * s / 14.), px(4.5 * s / 14.)), px(0.), true, true, o(3.8, 3.8));
            p.move_to(o(2.5, 2.5));
            p.line_to(o(2.5, 4.5));
            p.line_to(o(4.5, 4.5));
            p.move_to(o(7., 4.8));
            p.line_to(o(7., 7.));
            p.line_to(o(8.6, 8.));
        }
        Icon::Edit => {
            p.move_to(o(9.3, 2.7));
            p.line_to(o(11.3, 4.7));
            p.line_to(o(5., 11.));
            p.line_to(o(3., 11.));
            p.line_to(o(3., 9.));
            p.line_to(o(9.3, 2.7));
        }
        Icon::Close => {
            p.move_to(o(4., 4.));
            p.line_to(o(10., 10.));
            p.move_to(o(10., 4.));
            p.line_to(o(4., 10.));
        }
        Icon::Lock => {
            p.move_to(o(3.5, 7.5));
            p.line_to(o(3.5, 11.5));
            p.line_to(o(10.5, 11.5));
            p.line_to(o(10.5, 7.5));
            p.line_to(o(3.5, 7.5));
            p.move_to(o(5., 6.5));
            p.line_to(o(5., 5.));
            p.arc_to(point(px(2. * s / 14.), px(2. * s / 14.)), px(0.), false, true, o(9., 5.));
            p.line_to(o(9., 6.5));
        }
        Icon::Send => {
            p.move_to(o(7., 11.5));
            p.line_to(o(7., 3.));
            p.move_to(o(3.5, 6.5));
            p.line_to(o(7., 3.));
            p.line_to(o(10.5, 6.5));
        }
        Icon::Undo => {
            p.move_to(o(4., 5.5));
            p.line_to(o(8.5, 5.5));
            p.arc_to(point(px(2.8 * s / 14.), px(2.8 * s / 14.)), px(0.), false, true, o(8.5, 11.1));
            p.line_to(o(6., 11.1));
            p.move_to(o(6., 3.));
            p.line_to(o(3.5, 5.5));
            p.line_to(o(6., 8.));
        }
        Icon::Redo => {
            p.move_to(o(10., 5.5));
            p.line_to(o(5.5, 5.5));
            p.arc_to(point(px(2.8 * s / 14.), px(2.8 * s / 14.)), px(0.), false, false, o(5.5, 11.1));
            p.line_to(o(8., 11.1));
            p.move_to(o(8., 3.));
            p.line_to(o(10.5, 5.5));
            p.line_to(o(8., 8.));
        }
        Icon::Fit => {
            p.move_to(o(2.5, 5.));
            p.line_to(o(2.5, 2.5));
            p.line_to(o(5., 2.5));
            p.move_to(o(9., 2.5));
            p.line_to(o(11.5, 2.5));
            p.line_to(o(11.5, 5.));
            p.move_to(o(11.5, 9.));
            p.line_to(o(11.5, 11.5));
            p.line_to(o(9., 11.5));
            p.move_to(o(5., 11.5));
            p.line_to(o(2.5, 11.5));
            p.line_to(o(2.5, 9.));
        }
        Icon::Expand => {
            p.move_to(o(8., 2.5));
            p.line_to(o(11.5, 2.5));
            p.line_to(o(11.5, 6.));
            p.move_to(o(6., 11.5));
            p.line_to(o(2.5, 11.5));
            p.line_to(o(2.5, 8.));
            p.move_to(o(11.5, 2.5));
            p.line_to(o(8., 6.));
            p.move_to(o(2.5, 11.5));
            p.line_to(o(6., 8.));
        }
    }
    paint_stroke(window, p, color);
    if matches!(icon, Icon::Memory) {
        for (cx, cy) in [(4., 4.5), (10., 5.), (6.5, 10.)] {
            window.paint_quad(
                fill(
                    Bounds {
                        origin: o(cx - 1.5, cy - 1.5),
                        size: size(px(3. * s / 14.), px(3. * s / 14.)),
                    },
                    color,
                )
                .corner_radii(px(1.5 * s / 14.)),
            );
        }
    }
}

fn icon_el(icon: Icon, size_px: f32, color: Hsla) -> impl IntoElement {
    canvas(
        move |_, _, _| (),
        move |bounds, _, window, _cx| {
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
    .size(px(size_px.max(14.)))
    .flex_none()
}

fn icon_btn(icon: Icon, box_size: f32) -> impl IntoElement {
    div()
        .size(px(box_size))
        .rounded(px(6.))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .text_color(rgb(FAINT))
        .child(icon_el(icon, 14., rgb(FAINT).into()))
}

/// Build ~30-note vault graph for roomia (seed 11), matching v5.html layout idea.
fn build_roomia_graph() -> GraphData {
    const TYPE_COLOR: [u32; 5] = [0x7d89f7, 0xc3caff, 0x3cc46b, 0x6fb7c0, 0xe0a84a];
    // index, fixed, jobs, agents, decisions
    let mut seed: u64 = 11 * 7919 + 13;
    let mut rnd = || {
        seed = seed.wrapping_mul(16807) % 2147483647;
        seed as f32 / 2147483647.
    };
    struct N {
        x: f32,
        y: f32,
        vx: f32,
        vy: f32,
        r: f32,
        ty: usize,
    }
    let mut nodes: Vec<N> = Vec::new();
    let mut edges: Vec<(usize, usize)> = Vec::new();
    let add = |nodes: &mut Vec<N>, ty: usize, rad: f32, rnd: &mut dyn FnMut() -> f32| {
        nodes.push(N {
            x: rnd() * 2. - 1.,
            y: rnd() * 2. - 1.,
            vx: 0.,
            vy: 0.,
            r: rad,
            ty,
        });
        nodes.len() - 1
    };
    let idx = add(&mut nodes, 0, 5.5, &mut rnd);
    let fixed: Vec<_> = (0..3).map(|_| add(&mut nodes, 1, 4.2, &mut rnd)).collect();
    for &f in &fixed {
        edges.push((f, idx));
    }
    let agents: Vec<_> = (0..6).map(|_| add(&mut nodes, 3, 3.2, &mut rnd)).collect();
    for &a in &agents {
        let pick = [idx, fixed[1], fixed[2]][(rnd() * 3.) as usize % 3];
        edges.push((a, pick));
    }
    let decs: Vec<_> = (0..6).map(|_| add(&mut nodes, 4, 2.8, &mut rnd)).collect();
    for (i, &d) in decs.iter().enumerate() {
        let pool = {
            let mut p = vec![idx, fixed[0], fixed[1]];
            p.extend(decs.iter().take(i).copied());
            p
        };
        let pick = pool[(rnd() * pool.len() as f32) as usize % pool.len()];
        edges.push((d, pick));
    }
    while nodes.len() < 30 {
        let j = add(&mut nodes, 2, 2.2, &mut rnd);
        let a = agents[(rnd() * agents.len() as f32) as usize % agents.len()];
        edges.push((j, a));
        if rnd() < 0.35 {
            let d = decs[(rnd() * decs.len() as f32) as usize % decs.len()];
            edges.push((j, d));
        }
    }
    let rest = 0.18 + rnd() * 0.14;
    for _ in 0..420 {
        for i in 0..nodes.len() {
            for k in (i + 1)..nodes.len() {
                let dx = nodes[i].x - nodes[k].x;
                let dy = nodes[i].y - nodes[k].y;
                let d = (dx * dx + dy * dy).sqrt().max(0.02);
                let f = (0.002 / (d * d)).min(0.05);
                nodes[i].vx += dx / d * f;
                nodes[i].vy += dy / d * f;
                nodes[k].vx -= dx / d * f;
                nodes[k].vy -= dy / d * f;
            }
        }
        for &(i, k) in &edges {
            let dx = nodes[k].x - nodes[i].x;
            let dy = nodes[k].y - nodes[i].y;
            let d = (dx * dx + dy * dy).sqrt().max(0.001);
            let f = (d - rest) * 0.05;
            nodes[i].vx += dx / d * f;
            nodes[i].vy += dy / d * f;
            nodes[k].vx -= dx / d * f;
            nodes[k].vy -= dy / d * f;
        }
        for n in &mut nodes {
            n.vx -= n.x * 0.01;
            n.vy -= n.y * 0.01;
            n.x += n.vx;
            n.y += n.vy;
            n.vx *= 0.6;
            n.vy *= 0.6;
        }
    }
    GraphData {
        nodes: nodes
            .into_iter()
            .map(|n| GraphNode {
                x: n.x,
                y: n.y,
                r: n.r,
                color: TYPE_COLOR[n.ty],
            })
            .collect(),
        edges: edges
            .into_iter()
            .map(|(a, b)| GraphEdge { a, b })
            .collect(),
    }
}

struct AppView {
    ui_font: Font,
    mono_font: Font,
    graph: Arc<GraphData>,
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let graph = self.graph.clone();
        let mono = self.mono_font.clone();
        div()
            .flex()
            .size_full()
            .bg(rgb(BASE))
            .font(self.ui_font.clone())
            .text_size(px(13.))
            .text_color(rgb(TEXT))
            .child(sidebar(graph, mono.clone()))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .min_h_0()
                    .child(tabbar())
                    .child(leader_view(mono)),
            )
    }
}

fn sidebar(graph: Arc<GraphData>, mono: Font) -> impl IntoElement {
    div()
        .w(px(SIDEBAR_W))
        .h_full()
        .flex()
        .flex_col()
        .flex_none()
        .bg(rgb(SIDE))
        .border_r_1()
        .border_color(line())
        .child(
            div()
                .h(px(TAB_H))
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .pl_3()
                .pr_2()
                .child(
                    div()
                        .size(px(16.))
                        .rounded(px(5.))
                        .bg(rgb(ACCENT))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(px(6.)).rounded(px(2.)).bg(rgb(ACCENT_3))),
                )
                .child(
                    div()
                        .flex_1()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("roomia"),
                )
                .child(icon_btn(Icon::Plus, 24.))
                .child(icon_btn(Icon::Side, 24.)),
        )
        .child(
            div()
                .flex()
                .justify_between()
                .px_4()
                .pt_2()
                .pb_1()
                .text_size(px(11.))
                .text_color(rgb(FAINT))
                .child("Rooms")
                .child({
                    let running = ROOMS.iter().filter(|r| r.running).count();
                    format!("{running} of {} running", ROOMS.len())
                }),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap_0()
                .px_2()
                .py_1()
                .children(ROOMS.iter().map(|r| room_row(r, mono.clone()))),
        )
        .child(
            div()
                .flex_none()
                .px_4()
                .pb_2()
                .pt_2()
                .text_size(px(11.))
                .text_color(rgb(FAINT))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap_1()
                        .child(
                            div()
                                .mt(px(3.))
                                .w(px(3.))
                                .h(px(9.))
                                .rounded(px(2.))
                                .flex_none()
                                .bg(rgb(ACCENT_2)),
                        )
                        .child(
                            "marks rooms placed in the leader area. Drag a room there to add a pane, or double-click it.",
                        ),
                ),
        )
        .child(memory_block(graph, mono))
}

fn room_row(room: &Room, mono: Font) -> impl IntoElement {
    let name = room.name;
    let running = room.running;
    let working = room.working;
    let placed = room.placed;
    div()
        .relative()
        .h(px(28.))
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .pl_3()
        .rounded(px(7.))
        .when(placed, |el| el.bg(rgb(RAISED)))
        .text_color(if running { rgb(TEXT) } else { rgb(FAINT) })
        .child(
            div()
                .absolute()
                .left(px(3.))
                .top(px(8.))
                .w(px(3.))
                .h(px(12.))
                .rounded(px(2.))
                .bg(if placed {
                    rgb(ACCENT_2)
                } else {
                    rgba(0x00000000)
                }),
        )
        .child(
            div()
                .size(px(6.))
                .rounded_full()
                .flex_none()
                .when(running, |el| {
                    el.bg(rgb(GOOD)).shadow(vec![BoxShadow::new(
                        px(0.),
                        px(0.),
                        hsla(140. / 360., 0.55, 0.50, 0.5),
                    )
                    .blur_radius(px(6.))])
                })
                .when(!running, |el| {
                    el.border_1().border_color(rgb(FAINT)).bg(rgba(0x00000000))
                }),
        )
        .child(
            div()
                .flex_1()
                .overflow_hidden()
                .when(running, |el| el.font_weight(FontWeight::SEMIBOLD))
                .when(!running, |el| el.opacity(0.75))
                .child(name),
        )
        .when(running, move |el| {
            el.child(
                div()
                    .font(mono)
                    .text_size(px(11.))
                    .text_color(rgb(FAINT))
                    .child(format!("{working} working")),
            )
        })
}

fn memory_block(graph: Arc<GraphData>, mono: Font) -> impl IntoElement {
    div()
        .flex_none()
        .border_t_1()
        .border_color(line())
        .px_2()
        .pt_2()
        .pb_3()
        .child(
            div()
                .h(px(24.))
                .flex()
                .items_center()
                .gap_1()
                .px_1()
                .pb_1()
                .text_size(px(12.))
                .text_color(rgb(MUTED))
                .child("Memory")
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT))
                        .child("roomia"),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .font(mono)
                        .text_size(px(11.))
                        .text_color(rgb(FAINT))
                        .child(format!("{} notes", graph.nodes.len())),
                ),
        )
        .child(
            div()
                .relative()
                .h(px(150.))
                .rounded(px(10.))
                .bg(rgb(GRAPH_BG))
                .border_1()
                .border_color(line())
                .overflow_hidden()
                .child(graph_canvas(graph))
                .child(
                    div()
                        .absolute()
                        .top(px(5.))
                        .right(px(5.))
                        .child(icon_btn(Icon::Expand, 22.)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_x_2()
                .gap_y_1()
                .pt_2()
                .px_1()
                .text_size(px(11.))
                .text_color(rgb(FAINT))
                .children(
                    [
                        ("index", 0x7d89f7u32),
                        ("fixed", 0xc3caff),
                        ("jobs", 0x3cc46b),
                        ("agents", 0x6fb7c0),
                        ("decisions", 0xe0a84a),
                    ]
                    .into_iter()
                    .map(|(label, c)| {
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().size(px(6.)).rounded_full().bg(rgb(c)))
                            .child(label)
                    }),
                ),
        )
}

fn graph_canvas(graph: Arc<GraphData>) -> impl IntoElement {
    canvas(
        move |_, _, _| (),
        move |bounds, _, window, _cx| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            let pad = 12.;
            let xs: Vec<f32> = graph.nodes.iter().map(|n| n.x).collect();
            let ys: Vec<f32> = graph.nodes.iter().map(|n| n.y).collect();
            let min_x = xs.iter().cloned().fold(f32::INFINITY, f32::min);
            let max_x = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            let min_y = ys.iter().cloned().fold(f32::INFINITY, f32::min);
            let max_y = ys.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            let sx = (w - 2. * pad) / (max_x - min_x).max(0.01);
            let sy = (h - 2. * pad) / (max_y - min_y).max(0.01);
            let s = sx.min(sy);
            let ox = (w - (max_x - min_x) * s) / 2.;
            let oy = (h - (max_y - min_y) * s) / 2.;
            let px_of = |n: &GraphNode| {
                (
                    bounds.origin.x + px(ox + (n.x - min_x) * s),
                    bounds.origin.y + px(oy + (n.y - min_y) * s),
                )
            };
            let edge_color: Hsla = rgba(0xf3f3f121).into();
            for e in &graph.edges {
                let (x1, y1) = px_of(&graph.nodes[e.a]);
                let (x2, y2) = px_of(&graph.nodes[e.b]);
                let mut p = stroke_round(0.6);
                p.move_to(point(x1, y1));
                p.line_to(point(x2, y2));
                paint_stroke(window, p, edge_color);
            }
            for n in &graph.nodes {
                let (cx, cy) = px_of(n);
                let r = n.r;
                window.paint_quad(
                    fill(
                        Bounds {
                            origin: point(cx - px(r), cy - px(r)),
                            size: size(px(r * 2.), px(r * 2.)),
                        },
                        rgb(n.color),
                    )
                    .corner_radii(px(r)),
                );
            }
        },
    )
    .size_full()
}

fn tabbar() -> impl IntoElement {
    div()
        .h(px(TAB_H))
        .flex_none()
        .flex()
        .items_center()
        .gap_1()
        .pl_2()
        .pr_2()
        .bg(rgb(BAR))
        .border_b_1()
        .border_color(line())
        .child(tab("Leader", Icon::Chat, true, None))
        .child(tab("Jobs", Icon::Jobs, false, Some("3")))
        .child(tab("Board", Icon::Board, false, None))
        .child(tab("Memory", Icon::Memory, false, None))
        .child(icon_btn(Icon::Plus, 24.))
        .child(
            div()
                .flex()
                .gap_1()
                .px_2()
                .ml_1()
                .border_l_1()
                .border_color(line())
                .child(icon_btn(Icon::Back, 24.))
                .child(icon_btn(Icon::Fwd, 24.)),
        )
        .child(div().flex_1())
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(FAINT))
                .mr_2()
                .child("Operations"),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .p(px(2.))
                .rounded(px(8.))
                .border_1()
                .border_color(line())
                .children(
                    [
                        (Icon::LayTop, "Top", false),
                        (Icon::LayBottom, "Bottom", false),
                        (Icon::LaySplit, "Split", true),
                    ]
                    .into_iter()
                    .map(|(ic, label, on)| {
                        div()
                            .h(px(22.))
                            .px_2()
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.))
                            .when(on, |el| el.bg(rgb(RAISED)).text_color(rgb(TEXT)))
                            .when(!on, |el| el.text_color(rgb(FAINT)))
                            .child(icon_el(
                                ic,
                                12.,
                                if on {
                                    rgb(ACCENT_2).into()
                                } else {
                                    rgb(FAINT).into()
                                },
                            ))
                            .child(label)
                    }),
                ),
        )
}

fn tab(
    label: &'static str,
    icon: Icon,
    active: bool,
    badge: Option<&'static str>,
) -> impl IntoElement {
    div()
        .h(px(28.))
        .px_2()
        .rounded(px(7.))
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(12.))
        .when(active, |el| el.bg(rgb(RAISED)).text_color(rgb(TEXT)))
        .when(!active, |el| el.text_color(rgb(FAINT)))
        .child(icon_el(
            icon,
            12.,
            if active {
                rgb(TEXT).into()
            } else {
                rgb(FAINT).into()
            },
        ))
        .child(label)
        .when_some(badge, |el, b| {
            el.child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(FAINT))
                    .child(b),
            )
        })
}

fn leader_view(mono: Font) -> impl IntoElement {
    div()
        .flex_1()
        .min_h_0()
        .relative()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .bg(rgb(BASE))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _cx| {
                    let origin = bounds.origin;
                    let w = f32::from(bounds.size.width);
                    let h = f32::from(bounds.size.height);
                    let color: Hsla = rgba(0xf3f3f10e).into();
                    let mut y = DOT_STEP * 0.5;
                    while y < h {
                        let mut x = DOT_STEP * 0.5;
                        while x < w {
                            window.paint_quad(
                                fill(
                                    Bounds {
                                        origin: origin + point(px(x), px(y)),
                                        size: size(px(1.2), px(1.2)),
                                    },
                                    color,
                                )
                                .corner_radii(px(0.6)),
                            );
                            x += DOT_STEP;
                        }
                        y += DOT_STEP;
                    }
                },
            )
            .absolute()
            .size_full(),
        )
        // Split mode: queue + board on top
        .child(zone_top(mono.clone()))
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .flex()
                .gap_2()
                .p_2()
                .rounded(px(14.))
                .border_1()
                .border_color(line_soft())
                .bg(rgba(0x12131559))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .child(leader_pane(mono.clone())),
                )
                .child(canvas_rail()),
        )
        // Split mode: chairs + quota on bottom
        .child(zone_bottom(mono))
}

fn zone_top(mono: Font) -> impl IntoElement {
    div()
        .h(px(ZONE_H))
        .flex_none()
        .flex()
        .gap_3()
        .child(queue_card(mono.clone()))
        .child(board_card(mono))
}

fn zone_bottom(mono: Font) -> impl IntoElement {
    div()
        .h(px(ZONE_H))
        .flex_none()
        .flex()
        .gap_3()
        .child(chairs_card())
        .child(quota_card(mono))
}

/// v5's card background is a three-stop wash over a solid base. GPUI
/// gradients take two stops, so split the card into two stacked quads at the
/// middle stop and give each its own two-stop gradient. This reproduces the
/// piecewise-linear stops (0 / 55 / 100%) instead of adding a bright patch.
fn card_wash(stops: [f32; 3], mid_frac: f32) -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_none()
                .h(relative(mid_frac))
                .bg(linear_gradient(
                    180.,
                    linear_color_stop(tint_hsla(stops[0]), 0.),
                    linear_color_stop(tint_hsla(stops[1]), 1.),
                )),
        )
        .child(
            div()
                .flex_1()
                .bg(linear_gradient(
                    180.,
                    linear_color_stop(tint_hsla(stops[1]), 0.),
                    linear_color_stop(tint_hsla(stops[2]), 1.),
                )),
        )
}

fn tinted_card_shell(
    wide: bool,
    head: impl IntoElement,
    body: impl IntoElement,
) -> impl IntoElement {
    // Three-stop wash: solid base + two-stop gradient + mid layered wash (third stop).
    div()
        .flex_1()
        .when(wide, |el| el.flex_grow(1.7))
        .min_w_0()
        .min_h_0()
        .relative()
        .flex()
        .flex_col()
        .rounded(px(CARD_RADIUS))
        .overflow_hidden()
        .border_1()
        .border_color(tint_hsla(0.24))
        .bg(rgb(CARD_BASE))
        .shadow(vec![
            BoxShadow::new(px(0.), px(0.), tint_hsla(0.15)).blur_radius(px(22.)),
            BoxShadow::new(px(0.), px(8.), hsla(0., 0., 0., 0.30)).blur_radius(px(24.)),
        ])
        // v5: rgba(tint,.10) 0%, rgba(tint,.04) 55%, rgba(tint,.025) 100%
        .child(card_wash([0.10, 0.04, 0.025], 0.55))
        .child(
            div()
                .relative()
                .h(px(28.))
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .bg(tint_hsla(0.08))
                .border_b_1()
                .border_color(tint_hsla(0.16))
                .text_size(px(11.))
                .child(head),
        )
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .px_3()
                .pt_1()
                .pb_1()
                .child(body),
        )
}

fn pill(status: &'static str) -> impl IntoElement {
    let (fg, bg) = match status {
        "testing" => (rgb(ACCENT_3), rgba(0x3446f03d)),
        "queued" => (rgb(MUTED), rgb(HOVER).into()),
        "parked" => (rgb(BAD), rgba(0xec835a24)),
        "doing" => (rgb(WARN), rgba(0xe0a84a21)),
        "done" => (rgb(GOOD), rgba(0x3cc46b1f)),
        _ => (rgb(MUTED), rgb(HOVER).into()),
    };
    div()
        .text_size(px(11.))
        .px_2()
        .rounded(px(9.))
        .line_height(px(17.))
        .flex_none()
        .text_color(fg)
        .bg(bg)
        .child(status)
}

fn queue_card(mono: Font) -> impl IntoElement {
    tinted_card_shell(
        false,
        div()
            .flex()
            .flex_1()
            .items_center()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.))
                    .child("Merge queue"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_color(rgb(FAINT))
                    .child("roomia · main"),
            ),
        div()
            .flex()
            .flex_col()
            .children(QUEUE.iter().enumerate().map(|(i, row)| {
                let mono = mono.clone();
                div()
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .when(i > 0, |el| el.border_t_1().border_color(line_soft()))
                    .child(
                        div()
                            .font(mono)
                            .text_size(px(11.))
                            .text_color(rgb(FAINT))
                            .flex_none()
                            .child(row.id),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(row.what)
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgb(FAINT))
                                            .child(row.who),
                                    ),
                            ),
                    )
                    .child(pill(row.status))
            })),
    )
}

fn board_card(mono: Font) -> impl IntoElement {
    let _ = mono;
    tinted_card_shell(
        false,
        div()
            .flex()
            .flex_1()
            .items_center()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.))
                    .child("Board"),
            )
            .child(div().flex_1())
            .child(div().text_color(rgb(FAINT)).child("roomia · now")),
        div()
            .flex()
            .flex_col()
            .children(BOARD.iter().enumerate().map(|(i, row)| {
                div()
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .when(i > 0, |el| el.border_t_1().border_color(line_soft()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(row.what)
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgb(FAINT))
                                            .child(row.who),
                                    ),
                            ),
                    )
                    .child(pill(row.status))
            })),
    )
}

fn chairs_card() -> impl IntoElement {
    tinted_card_shell(
        true,
        div()
            .flex()
            .flex_1()
            .items_center()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.))
                    .child("Chairs"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_color(rgb(FAINT))
                    .child("roomia · 5 chairs · 1 working"),
            ),
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .pt_1()
            .children(CHAIRS.iter().map(|c| chair_tile(c))),
    )
}

fn chair_tile(c: &Chair) -> impl IntoElement {
    let off = c.state == "off";
    let (tr, tg, tb) = c.tint;
    let st_color = match c.state {
        "working" => rgb(ACCENT_2),
        "done" => rgb(GOOD),
        "queued" => rgb(WARN),
        _ => rgb(FAINT),
    };
    let time = c.time;
    let state = c.state;
    div()
        .relative()
        .w(px(148.))
        .h(px(38.))
        .px_2()
        .py_1()
        .rounded(px(8.))
        .overflow_hidden()
        .bg(rgb_tint(tr, tg, tb, 0.08))
        .border_1()
        .border_color(rgb_tint(tr, tg, tb, 0.22))
        .text_size(px(12.))
        .when(off, |el| el.opacity(0.5))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .size(px(7.))
                        .rounded_full()
                        .flex_none()
                        .bg(rgb_tint(tr, tg, tb, 1.))
                        .shadow(vec![BoxShadow::new(
                            px(0.),
                            px(0.),
                            rgb_tint(tr, tg, tb, 0.6),
                        )
                        .blur_radius(px(6.))]),
                )
                .child(c.name)
                .child(div().flex_1())
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(st_color)
                        .child(if let Some(t) = time {
                            format!("{state} {t}")
                        } else {
                            state.to_string()
                        }),
                ),
        )
        .child(
            div()
                .pl_3()
                .text_size(px(10.))
                .text_color(rgb(FAINT))
                .child(c.model),
        )
        .when(c.state == "working", |el| {
            el.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(2.))
                    .child(div().w(px(40.)).h_full().bg(rgb(ACCENT_2))),
            )
        })
}

fn quota_card(mono: Font) -> impl IntoElement {
    tinted_card_shell(
        false,
        div()
            .flex()
            .flex_1()
            .items_center()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.))
                    .child("Quota"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_color(rgb(FAINT))
                    .child("3 accounts · 5 h / week"),
            ),
        div()
            .flex()
            .flex_col()
            .children(QUOTA.iter().enumerate().map(|(i, q)| {
                let mono = mono.clone();
                div()
                    .h(px(29.))
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_size(px(12.))
                    .when(i > 0, |el| el.border_t_1().border_color(line_soft()))
                    .child(div().w(px(62.)).flex_none().child(q.account))
                    .child(bar_cell("5h", q.h5, mono.clone()))
                    .child(bar_cell("wk", q.week, mono))
            })),
    )
}

fn bar_cell(label: &'static str, pct: u32, mono: Font) -> impl IntoElement {
    let warn = pct > 75;
    div()
        .flex_1()
        .flex()
        .items_center()
        .gap_1()
        .font(mono)
        .text_size(px(11.))
        .text_color(rgb(FAINT))
        .min_w_0()
        .child(label)
        .child(
            div()
                .flex_1()
                .h(px(4.))
                .rounded(px(2.))
                .bg(rgb(HOVER))
                .overflow_hidden()
                .min_w(px(20.))
                .child(
                    div()
                        .h_full()
                        .w(relative(pct as f32 / 100.))
                        .rounded(px(2.))
                        .bg(if warn { rgb(WARN) } else { rgb(ACCENT_2) }),
                ),
        )
        .child(format!("{pct}%"))
}

fn canvas_rail() -> impl IntoElement {
    div()
        .w(px(RAIL_W))
        .flex_none()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(icon_btn(Icon::Plus, 24.))
        .child(icon_btn(Icon::Minus, 24.))
        .child(
            div()
                .w(px(16.))
                .h(px(1.))
                .my_1()
                .bg(line()),
        )
        .child(icon_btn(Icon::Undo, 24.))
        .child(
            div()
                .size(px(24.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .opacity(0.35)
                .child(icon_el(Icon::Redo, 14., rgb(FAINT).into())),
        )
        .child(icon_btn(Icon::Fit, 24.))
        .child(div().flex_1())
        .child(
            div()
                .w(px(30.))
                .h(px(40.))
                .p(px(3.))
                .rounded(px(6.))
                .border_1()
                .border_color(line())
                .bg(rgb(GRAPH_BG))
                .child(
                    div()
                        .size_full()
                        .rounded(px(1.5))
                        .bg(rgb(ACCENT_2)),
                ),
        )
        .child(
            div()
                .mt_1()
                .text_size(px(10.))
                .text_color(rgb(FAINT))
                .child("100%"),
        )
}

fn leader_pane(mono: Font) -> impl IntoElement {
    // Pane wash: solid base + two-stop gradient + mid layer for the third stop.
    div()
        .size_full()
        .relative()
        .flex()
        .flex_col()
        .rounded(px(PANE_RADIUS))
        .overflow_hidden()
        .border_1()
        .border_color(tint_hsla(0.62))
        .bg(rgb(CARD_BASE))
        .shadow(vec![
            BoxShadow::new(px(0.), px(0.), tint_hsla(0.25)).blur_radius(px(28.)),
            BoxShadow::new(px(0.), px(10.), hsla(0., 0., 0., 0.35)).blur_radius(px(30.)),
        ])
        // v5 pane: rgba(tint,.13) 0%, rgba(tint,.06) 45%, rgba(tint,.03) 100%
        .child(card_wash([0.13, 0.06, 0.03], 0.45))
        .child(pane_header())
        .child(pane_chat(mono.clone()))
        .child(composer(mono))
}

fn pane_header() -> impl IntoElement {
    div()
        .relative()
        .h(px(30.))
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .pl_3()
        .pr_1()
        .bg(tint_hsla(0.16))
        .border_b_1()
        .border_color(tint_hsla(0.22))
        .text_size(px(11.))
        .child(
            div()
                .size(px(7.))
                .rounded_full()
                .flex_none()
                .bg(tint_hsla(1.))
                .shadow(vec![
                    BoxShadow::new(px(0.), px(0.), tint_hsla(0.6)).blur_radius(px(6.)),
                ]),
        )
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(12.))
                .child("roomia"),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_color(rgb(MUTED))
                .font_weight(FontWeight::MEDIUM)
                .child("claude2")
                .child(icon_el(Icon::Chev, 10., rgb(MUTED).into())),
        )
        .child(div().flex_1())
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_color(rgb(FAINT))
                .mr_1()
                .child(icon_el(Icon::Folder, 12., rgb(FAINT).into()))
                .child("the project folder"),
        )
        .child(icon_btn(Icon::History, 22.))
        .child(icon_btn(Icon::Edit, 22.))
        .child(icon_btn(Icon::Close, 22.))
}

fn pane_chat(mono: Font) -> impl IntoElement {
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .px_4()
        .pt_3()
        .pb_2()
        .child(
            div()
                .max_w(px(680.))
                .mx_auto()
                .flex()
                .flex_col()
                .gap_2()
                .child(user_bubble(
                    "The merge queue has been stuck on the sandbox branch since this morning. Find out why, keep quota low.",
                ))
                .child(tool_block(
                    mono.clone(),
                    &[
                        ("read", "vault/decisions/merge-queue.md"),
                        ("queue_status", "main"),
                    ],
                ))
                .child(assistant_msg(&mono))
                .child(tool_block(
                    mono.clone(),
                    &[
                        ("call_agent", "codex gpt-6.2-astra high"),
                        ("call_agent", "claude3 opus medium"),
                        ("job_wait", "3 jobs"),
                    ],
                ))
                .child(user_bubble("Fine. Tell me when it lands."))
                .child(
                    div().child(
                        "Will do. claude3 already approved the diff with one nit; codex is rerunning the Fedora container.",
                    ),
                )
                .child(working_line(mono)),
        )
}

fn user_bubble(text: &'static str) -> impl IntoElement {
    div()
        .self_end()
        .max_w(relative(0.78))
        .px_3()
        .py_1()
        .rounded(px(10.))
        .bg(tint_hsla(0.26))
        .border_1()
        .border_color(tint_hsla(0.38))
        .child(text)
}

fn tool_block(mono: Font, tools: &[(&'static str, &'static str)]) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_0()
        .pl_1()
        .children(tools.iter().map(|(name, arg)| {
            let mono = mono.clone();
            div()
                .font(mono)
                .text_size(px(11.))
                .text_color(rgb(FAINT))
                .flex()
                .gap_2()
                .overflow_hidden()
                .child(
                    div()
                        .text_color(rgb(MUTED))
                        .child("›"),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .overflow_hidden()
                        .child(*name)
                        .child(
                            div()
                                .text_color(rgb(MUTED))
                                .overflow_hidden()
                                .child(*arg),
                        ),
                )
        }))
}

fn assistant_msg(mono: &Font) -> impl IntoElement {
    // Bold on "#412 sandbox-tmp" (0..16) and mono on the "/tmp" path (108..112).
    let text = "#412 sandbox-tmp was parked twice: the bubblewrap tests fail on Fedora because the checkout shares the host /tmp. Splitting it across three chairs.";
    let bold = HighlightStyle {
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    StyledText::new(text)
        .with_highlights([(0..16, bold)])
        .with_font_family_overrides([(108..112, mono.family.clone())])
}

fn working_line(mono: Font) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .child(
            // Static spinner ring (no animation required for look spike).
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _cx| {
                    let o = bounds.origin;
                    let mut ring = stroke_round(1.5);
                    ring.move_to(o + point(px(5.5), px(0.75)));
                    ring.arc_to(
                        point(px(4.75), px(4.75)),
                        px(0.),
                        true,
                        true,
                        o + point(px(5.5), px(10.25)),
                    );
                    paint_stroke(window, ring, rgba(0xf3f3f126).into());
                    let mut tip = stroke_round(1.5);
                    tip.move_to(o + point(px(5.5), px(0.75)));
                    tip.arc_to(
                        point(px(4.75), px(4.75)),
                        px(0.),
                        false,
                        true,
                        o + point(px(10.25), px(5.5)),
                    );
                    paint_stroke(window, tip, rgb(ACCENT_2).into());
                },
            )
            .size(px(11.))
            .flex_none(),
        )
        .child("Working")
        .child(
            div()
                .font(mono)
                .text_color(rgb(FAINT))
                .child("02:14"),
        )
}

fn composer(mono: Font) -> impl IntoElement {
    let _ = mono;
    div()
        .relative()
        .flex_none()
        .mx_2()
        .mb_2()
        .mt_1()
        .px_3()
        .pt_2()
        .pb_1()
        .rounded(px(10.))
        .border_1()
        .border_color(rgba(0xf3f3f11c))
        .bg(tint_hsla(0.06))
        .child(
            div()
                .h(px(38.))
                .text_color(rgb(FAINT))
                .child("Ask claude2..."),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(icon_btn(Icon::Plus, 22.))
                .child(
                    div()
                        .h(px(22.))
                        .px_1()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.))
                        .text_color(rgb(MUTED))
                        .child("sonnet · medium")
                        .child(icon_el(Icon::Chev, 10., rgb(MUTED).into())),
                )
                .child(icon_btn(Icon::Lock, 22.))
                .child(div().flex_1())
                .child(
                    div()
                        .size(px(24.))
                        .rounded_full()
                        .ml_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(rgb(HOVER))
                        .child(icon_el(Icon::Send, 13., rgb(FAINT).into())),
                ),
        )
}

fn main() {
    let start = Instant::now();
    let mut exit = None;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--exit-after-ms" => {
                exit = Some(Duration::from_millis(
                    args.next().unwrap().parse().expect("milliseconds"),
                ))
            }
            _ => panic!("unknown argument {flag}"),
        }
    }

    gpui_platform::application().run(move |cx| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
        let ui_font = pick_ui_font(cx);
        let mono_font = pick_mono_font(cx);
        eprintln!("UI_FONT={}", ui_font.family);

        let graph = Arc::new(build_roomia_graph());

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(SharedString::from("roomia look spike")),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|cx| {
                    if let Some(delay) = exit {
                        cx.spawn(async move |_this, cx| {
                            loop {
                                cx.background_executor()
                                    .timer(Duration::from_millis(50))
                                    .await;
                                if start.elapsed() >= delay {
                                    cx.update(|cx| cx.quit());
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                    AppView {
                        ui_font,
                        mono_font,
                        graph,
                    }
                })
            },
        )
        .expect("open GPUI window");
        cx.activate(true);
    });
}
