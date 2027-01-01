//! Chat message prose: the spans of `state::chat_format` drawn as one wrapped text block. Inline
//! code and fenced code use the monospace font on a tinted background; markers are dimmed.
//! The mouse selects text, and Ctrl/Cmd+C copies the selection as its original text (markers,
//! backticks and fence lines included). Colours, sizes and fonts come from the theme.
#![allow(dead_code)]

use std::{cell::RefCell, ops::DerefMut, rc::Rc, sync::Arc, time::Instant};

use gpui::{
    App, AvailableSpace, Bounds, Context, Element, ElementId, FocusHandle, Font, FontStyle,
    FontWeight, GlobalElementId, HighlightStyle, InspectorElementId, InteractiveElement,
    IntoElement, KeyDownEvent, LayoutId, LineLayout, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, RenderOnce, ShapedLine, SharedString, Size,
    Style, Styled, TextAlign, Window, div, point, prelude::FluentBuilder, px,
};

use super::{Fonts, hsla};
use crate::{
    state::chat_format::{SpanKind, parse},
    theme::Theme,
    views::motion,
};

/// One block of prose. `key` must be unique on screen: the selection lives under it for as long
/// as the block is drawn.
#[derive(IntoElement)]
pub struct Prose {
    pub key: SharedString,
    pub text: String,
    pub theme: Arc<Theme>,
    pub fonts: Fonts,
    /// When the message arrived, to draw its words in with Prism's ink wave.
    pub wave: Option<Instant>,
}

/// The ink wave: how long one word takes, the delay from a word to the next and its cap, in ms.
const WORD_MS: f32 = 360.0;
const WORD_STEP_MS: f32 = 16.0;
const WORD_DELAY_CAP_MS: f32 = 560.0;

impl RenderOnce for Prose {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            key,
            text,
            theme,
            fonts,
            wave,
        } = self;
        let prose = window.use_keyed_state(key, cx, |_, cx| {
            ChatProse::new(&text, theme.clone(), fonts.clone(), cx)
        });
        prose.update(cx, |prose, cx| {
            // The block outlives a change of theme or font.
            prose.theme = theme;
            prose.fonts = fonts;
            prose.wave = wave;
            prose.set_text(&text, cx);
        });
        prose
    }
}

/// One parsed span as drawn: where its shown text sits in the display string, and where that
/// text starts in the original input. Shown text is a contiguous slice of the input, so the
/// mapping between the two is a plain offset.
struct Run {
    display: std::ops::Range<usize>,
    raw_start: usize,
    kind: SpanKind,
}

pub struct ChatProse {
    source: String,
    display: SharedString,
    runs: Vec<Run>,
    theme: Arc<Theme>,
    fonts: Fonts,
    wave: Option<Instant>,
    /// Selection anchor and head, in display byte offsets.
    anchor: Option<usize>,
    head: Option<usize>,
    dragging: bool,
    layout: Rc<RefCell<Layout>>,
    focus_handle: FocusHandle,
}

impl ChatProse {
    pub fn new(text: &str, theme: Arc<Theme>, fonts: Fonts, cx: &mut Context<Self>) -> Self {
        let (display, runs) = build(text);
        Self {
            source: text.to_owned(),
            display,
            runs,
            theme,
            fonts,
            wave: None,
            anchor: None,
            head: None,
            dragging: false,
            layout: Default::default(),
            focus_handle: cx.focus_handle(),
        }
    }

    /// Replaces the message text (for example while it streams). Clears any selection.
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text == self.source {
            return;
        }
        let (display, runs) = build(text);
        self.source = text.to_owned();
        self.display = display;
        self.runs = runs;
        self.anchor = None;
        self.head = None;
        self.dragging = false;
        cx.notify();
    }

    /// The original text under the current selection, or `None` when nothing is selected.
    pub fn selected_source(&self) -> Option<&str> {
        let (start, end) = self.selection()?;
        self.source
            .get(self.raw_offset(start)..self.raw_offset(end))
    }

    fn selection(&self) -> Option<(usize, usize)> {
        let (a, b) = (self.anchor?, self.head?);
        (a != b).then(|| (a.min(b), a.max(b)))
    }

    /// Maps a display offset to the matching offset in the original input.
    fn raw_offset(&self, display: usize) -> usize {
        for run in &self.runs {
            if display < run.display.end {
                let within = display.saturating_sub(run.display.start);
                return run.raw_start + within;
            }
        }
        self.source.len()
    }

    fn index_at(&self, position: gpui::Point<gpui::Pixels>) -> usize {
        self.layout.borrow().index_at(position)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let index = self.index_at(event.position);
        self.anchor = Some(index);
        self.head = Some(index);
        self.dragging = true;
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.dragging {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            // The button was released outside the block: finish the drag here.
            self.dragging = false;
            return;
        }
        let index = self.index_at(event.position);
        if self.head != Some(index) {
            self.head = Some(index);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.dragging {
            self.dragging = false;
            cx.notify();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mods = &event.keystroke.modifiers;
        if (mods.control || mods.platform)
            && event.keystroke.key == "c"
            && let Some(text) = self.selected_source()
        {
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                gpui::ClipboardItem::new_string(text.to_owned()),
            );
            cx.stop_propagation();
        }
    }
}

/// Splits `text` into the shown string and one run per parsed span.
fn build(text: &str) -> (SharedString, Vec<Run>) {
    let mut display = String::with_capacity(text.len());
    let mut runs = Vec::new();
    for span in parse(text) {
        let inner = match &span.kind {
            SpanKind::Strong { inner }
            | SpanKind::Emphasis { inner }
            | SpanKind::InlineCode { inner } => inner.clone(),
            SpanKind::FencedCode { body, .. } => body.clone(),
            SpanKind::Prose
            | SpanKind::HeadingMarker { .. }
            | SpanKind::ListMarker
            | SpanKind::QuoteMarker => 0..span.raw.len(),
        };
        let start = display.len();
        display.push_str(span.display_text());
        // The closing fence line takes its line break with it; keep the text after it apart.
        let breaks = matches!(span.kind, SpanKind::FencedCode { closed: true, .. })
            && span.raw.ends_with('\n')
            && span.range.end < text.len();
        runs.push(Run {
            display: start..display.len(),
            raw_start: span.range.start + inner.start,
            kind: span.kind,
        });
        if breaks {
            let start = display.len();
            display.push('\n');
            runs.push(Run {
                display: start..display.len(),
                raw_start: span.range.end - 1,
                kind: SpanKind::Prose,
            });
        }
    }
    (SharedString::from(display), runs)
}

/// The display range of each h1 to h4 line, from its marker to the line break.
fn heading_lines(display: &str, runs: &[Run]) -> Vec<std::ops::Range<usize>> {
    runs.iter()
        .filter(|run| matches!(run.kind, SpanKind::HeadingMarker { level: 1..=4 }))
        .map(|run| {
            let after = run.display.end;
            let end = display[after..]
                .find('\n')
                .map_or(display.len(), |at| after + at);
            run.display.start..end
        })
        .collect()
}

/// Splits overlapping highlights at their boundaries, sorts them, and merges their styles.
/// Later entries win on conflicting attributes, so selection backgrounds cover code tints.
fn merge_highlights(
    highlights: Vec<(std::ops::Range<usize>, HighlightStyle)>,
) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    let mut boundaries: Vec<usize> = highlights
        .iter()
        .flat_map(|(range, _)| [range.start, range.end])
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut merged = Vec::new();
    for pair in boundaries.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let mut style = HighlightStyle::default();
        let mut covered = false;
        for (range, later) in &highlights {
            if range.start <= start && end <= range.end {
                style.font_weight = later.font_weight.or(style.font_weight);
                style.font_style = later.font_style.or(style.font_style);
                style.background_color = later.background_color.or(style.background_color);
                style.color = later.color.or(style.color);
                covered = true;
            }
        }
        if covered {
            merged.push((start..end, style));
        }
    }
    merged
}

/// GPUI's system face is a virtual family, absent from the installed names.
fn reading_font(theme: &Theme, cx: &App) -> Font {
    let mut installed = None;
    for family in &theme.fonts.read {
        if matches!(family.as_str(), "system-ui" | "sans-serif") {
            return Font::default();
        }
        if installed
            .get_or_insert_with(|| cx.text_system().all_font_names())
            .iter()
            .any(|name| name.eq_ignore_ascii_case(family))
        {
            return gpui::font(family.clone());
        }
    }
    Font::default()
}

/// Never change a cached system layout. Add tracking once per shaped
/// cluster, keeping combining glyphs at their offsets within the cluster.
fn track(line: &mut ShapedLine, spacing: Pixels) {
    let mut layout = LineLayout {
        font_size: line.font_size,
        width: line.width(),
        ascent: line.ascent,
        descent: line.descent,
        runs: line.runs.clone(),
        len: line.len(),
    };
    let mut previous = None;
    let mut shift = px(0.);
    for run in &mut layout.runs {
        let mut glyphs = std::mem::take(&mut run.glyphs).into_vec();
        for glyph in &mut glyphs {
            if previous.is_some_and(|index| index != glyph.index) {
                shift += spacing;
            }
            previous = Some(glyph.index);
            glyph.position.x += shift;
        }
        run.glyphs = gpui::ShapedGlyphs::from_vec(glyphs);
    }
    if previous.is_some() {
        layout.width += shift + spacing;
    }
    *line.deref_mut() = Arc::new(layout);
}

struct Segment {
    start: usize,
    line: ShapedLine,
    height: Pixels,
    newline: bool,
}

struct Fragment {
    start: usize,
    x: Pixels,
    line: ShapedLine,
}

struct Row {
    start: usize,
    top: Pixels,
    height: Pixels,
    width: Pixels,
    fragments: Vec<Fragment>,
}

#[derive(Default)]
struct Layout {
    origin: Point<Pixels>,
    rows: Vec<Row>,
    size: Size<Pixels>,
}

impl Layout {
    fn index_at(&self, position: Point<Pixels>) -> usize {
        let pos = position - self.origin;
        let Some(row) = self.rows.iter().rev().find(|r| pos.y >= r.top) else {
            return 0;
        };
        let Some(piece) = row
            .fragments
            .iter()
            .rev()
            .find(|f| pos.x >= f.x || pos.y >= self.size.height)
        else {
            return row.start;
        };
        if pos.y >= self.size.height {
            return piece.start + piece.line.len();
        }
        piece.start + piece.line.closest_index_for_x(pos.x - piece.x)
    }

    fn new_row(&mut self, start: usize, height: Pixels) {
        self.rows.push(Row {
            start,
            top: self.size.height,
            height,
            width: px(0.),
            fragments: vec![],
        });
        self.size.height += height;
    }

    fn push(&mut self, start: usize, line: ShapedLine) {
        let row = self.rows.last_mut().unwrap();
        let width = line.width();
        row.fragments.push(Fragment {
            start,
            x: row.width,
            line,
        });
        row.width += width;
        self.size.width = self.size.width.max(row.width);
    }

    fn wrap(segments: &[Segment], limit: Pixels) -> Self {
        let mut layout = Self::default();
        for segment in segments {
            let Segment {
                start,
                line,
                height,
                newline,
            } = segment;
            if *newline || layout.rows.is_empty() {
                layout.new_row(*start, *height);
            }
            if line.len() == 0 {
                continue;
            }
            let row = layout.rows.last_mut().unwrap();
            if row.fragments.is_empty() {
                layout.size.height += *height - row.height;
                row.height = *height;
            }
            let used = row.width;
            if used + line.width() <= limit {
                layout.push(*start, line.clone());
                continue;
            }
            // Split only at cluster boundaries. Prefer a word break, but
            // wrap long paths and code even if they contain no whitespace.
            let mut cursor = line.cursor();
            let mut from = 0;
            let mut left = -used;
            let mut word = None;
            let mut previous = 0;
            let mut previous_x = px(0.);
            for (index, x) in line
                .runs
                .iter()
                .flat_map(|r| &r.glyphs)
                .map(|g| (g.index, g.position.x))
                .chain([(line.len(), line.width())])
            {
                if index <= previous {
                    continue;
                }
                if x - left > limit {
                    let (cut, at) = word.take().unwrap_or((previous, previous_x));
                    if cut > from || left < px(0.) {
                        if cut > from {
                            layout.push(*start + from, cursor.take_until(cut));
                        }
                        layout.new_row(*start + cut, *height);
                        from = cut;
                        left = at;
                    }
                }
                if line.text[previous..index].ends_with(char::is_whitespace) {
                    word = Some((index, x));
                }
                previous = index;
                previous_x = x;
            }
            if from < line.len() {
                layout.push(*start + from, cursor.take_until(line.len()));
            }
        }
        layout
    }
}

/// The measured fragments are also used for painting and pointer hits.
struct ReadingText {
    segments: Rc<[Segment]>,
    layout: Rc<RefCell<Layout>>,
}

impl Element for ReadingText {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, ()) {
        let layout = self.layout.clone();
        let segments = self.segments.clone();
        let id = window.request_measured_layout(Style::default(), move |known, available, _, _| {
            let limit = known.width.unwrap_or(match available.width {
                AvailableSpace::Definite(w) => w,
                _ => px(f32::MAX),
            });
            let measured = Layout::wrap(&segments, limit);
            let dimensions = measured.size;
            *layout.borrow_mut() = measured;
            dimensions
        });
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
        // A flex layout may probe several widths before committing to one.
        let mut layout = self.layout.borrow_mut();
        if layout.size.width > bounds.size.width + px(0.5) {
            *layout = Layout::wrap(&self.segments, bounds.size.width);
        }
        layout.origin = bounds.origin;
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.layout.borrow();
        for row in &layout.rows {
            for piece in &row.fragments {
                let origin = layout.origin + point(piece.x, row.top);
                let _ = piece.line.paint_background(
                    origin,
                    row.height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
                let _ = piece
                    .line
                    .paint(origin, row.height, TextAlign::Left, None, window, cx);
            }
        }
    }
}

impl Render for ChatProse {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let mut reading = reading_font(&theme, cx);
        reading.features = super::no_ligatures();

        let mut highlights = Vec::new();
        for run in &self.runs {
            let range = run.display.clone();
            match run.kind {
                SpanKind::Strong { .. } => highlights.push((
                    range,
                    HighlightStyle {
                        font_weight: Some(FontWeight::SEMIBOLD),
                        ..Default::default()
                    },
                )),
                SpanKind::Emphasis { .. } => highlights.push((
                    range,
                    HighlightStyle {
                        font_style: Some(FontStyle::Italic),
                        ..Default::default()
                    },
                )),
                SpanKind::InlineCode { .. } => {
                    highlights.push((
                        range,
                        HighlightStyle {
                            background_color: Some(hsla(c.quiet)),
                            color: Some(hsla(c.cyan)),
                            ..Default::default()
                        },
                    ));
                }
                SpanKind::FencedCode { .. } => {
                    highlights.push((
                        range,
                        HighlightStyle {
                            background_color: Some(hsla(c.quiet)),
                            ..Default::default()
                        },
                    ));
                }
                SpanKind::HeadingMarker { .. } | SpanKind::ListMarker | SpanKind::QuoteMarker => {
                    highlights.push((
                        range,
                        HighlightStyle {
                            color: Some(hsla(c.faint)),
                            ..Default::default()
                        },
                    ))
                }
                SpanKind::Prose => {}
            }
        }
        let headings = heading_lines(&self.display, &self.runs);
        highlights.extend(headings.iter().map(|range| {
            let style = HighlightStyle {
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            };
            (range.clone(), style)
        }));
        // Words go from a clear cyan through purple to the text colour, one after another.
        let wave = self
            .wave
            .filter(|at| motion::since(*at) < WORD_DELAY_CAP_MS + WORD_MS);
        if let Some(at) = wave {
            let words = self
                .display
                .split_whitespace()
                .scan(0, |from, word| {
                    let start = *from + self.display[*from..].find(word)?;
                    *from = start + word.len();
                    Some(start..*from)
                })
                .enumerate();
            for (i, range) in words {
                let delay = (i as f32 * WORD_STEP_MS).min(WORD_DELAY_CAP_MS);
                let t = motion::eased(at, delay, WORD_MS, motion::EASE_OUT);
                let color = if t < 0.45 {
                    c.purple.mix(c.cyan, t / 0.45).alpha(t / 0.45)
                } else {
                    c.text.mix(c.purple, (t - 0.45) / 0.55)
                };
                highlights.push((
                    range,
                    HighlightStyle {
                        color: Some(hsla(color)),
                        ..Default::default()
                    },
                ));
            }
        }
        if let Some((start, end)) = self.selection() {
            highlights.push((
                start..end,
                HighlightStyle {
                    background_color: Some(hsla(c.accent.alpha(theme.opacity.pill_soft))),
                    ..Default::default()
                },
            ));
        }
        let highlights = merge_highlights(highlights);
        let mut segments = Vec::new();
        let mut base = window.text_style();
        base.color = hsla(c.text);
        base.font_weight = FontWeight(theme.sizes.text_weight);
        base.font_style = FontStyle::Normal;
        for run in &self.runs {
            let size = theme.sizes.text;
            let (font, em, height) = match run.kind {
                SpanKind::InlineCode { .. } => {
                    (&self.fonts.mono, size * 0.88, theme.chat.line_height)
                }
                SpanKind::FencedCode { .. } => {
                    (&self.fonts.mono, size * 13. / 16., size * 13. / 16. * 1.75)
                }
                _ => (&reading, size, theme.chat.line_height),
            };
            let code = matches!(
                run.kind,
                SpanKind::InlineCode { .. } | SpanKind::FencedCode { .. }
            );
            let mut start = run.display.start;
            for part in self.display[run.display.clone()].split('\n') {
                let end = start + part.len();
                // Headings take the interface font: the reading font may have no bold face.
                // One run can hold a heading line and the text after it, so pick per line.
                let heading = headings.iter().any(|h| h.start <= start && end <= h.end);
                let face = if heading && !code {
                    &self.fonts.ui
                } else {
                    font
                };
                base.font_family = face.family.clone();
                base.font_features = face.features.clone();
                base.font_fallbacks = face.fallbacks.clone();
                let mut runs = Vec::new();
                let mut offset = start;
                let first = highlights.partition_point(|(r, _)| r.end <= start);
                for (range, style) in &highlights[first..] {
                    if range.start >= end {
                        break;
                    }
                    if offset < range.start {
                        runs.push(base.to_run(range.start - offset));
                    }
                    let mut style = *style;
                    if let Some(color) = style.color
                        && color.a < 1.
                    {
                        style.fade_out = Some(1. - color.a);
                    }
                    offset = range.end.min(end);
                    runs.push(
                        base.clone()
                            .highlight(style)
                            .to_run(offset - range.start.max(start)),
                    );
                }
                if offset < end {
                    runs.push(base.to_run(end - offset));
                }
                let mut line = if part.is_empty() {
                    ShapedLine::default()
                } else {
                    window.text_system().shape_line(
                        SharedString::from(part.to_owned()),
                        px(em),
                        &runs,
                        None,
                    )
                };
                track(&mut line, px(em * 0.01));
                segments.push(Segment {
                    start,
                    line,
                    height: px(height),
                    newline: start > run.display.start,
                });
                start = end + 1;
            }
        }
        let text = ReadingText {
            segments: segments.into(),
            layout: self.layout.clone(),
        };

        div()
            .track_focus(&self.focus_handle)
            .w_full()
            .min_w_0()
            .font(reading)
            .text_size(px(theme.sizes.text))
            .line_height(px(theme.chat.line_height))
            .text_color(hsla(c.text))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(text)
            .when(wave.is_some(), |el| el.child(motion::frames()))
    }
}

#[cfg(test)]
mod tests {
    use super::{Layout, Segment, build, heading_lines, merge_highlights, track};
    use gpui::{
        FontId, GlyphId, HighlightStyle, LineLayout, ShapedGlyph, ShapedLine, ShapedRun, point, px,
    };
    use std::{ops::DerefMut, sync::Arc};

    #[test]
    fn tracking_wraps_and_selects_at_utf8_cluster_boundaries() {
        let mut line = ShapedLine::default();
        line.text = "éab".into();
        let glyphs = [(0, 0.), (0, 1.), (2, 8.), (3, 16.)]
            .into_iter()
            .map(|(index, x)| ShapedGlyph {
                id: GlyphId(0),
                position: point(px(x), px(0.)),
                index,
                is_emoji: false,
            })
            .collect();
        *line.deref_mut() = Arc::new(LineLayout {
            width: px(24.),
            len: 4,
            runs: vec![ShapedRun {
                font_id: FontId(0),
                glyphs,
            }],
            ..Default::default()
        });
        let original = line.clone();
        track(&mut line, px(0.5));
        assert_eq!(original.width(), px(24.));
        assert_eq!(line.runs[0].glyphs[1].position.x, px(1.));
        assert_eq!(line.runs[0].glyphs[2].position.x, px(8.5));
        assert_eq!(line.width(), px(25.5));
        let layout = Layout::wrap(
            &[Segment {
                start: 0,
                line,
                height: px(24.),
                newline: false,
            }],
            px(24.),
        );
        assert_eq!(layout.size.height, px(48.));
        assert_eq!(layout.index_at(point(px(8.5), px(2.))), 2);
        assert_eq!(layout.index_at(point(px(0.), px(26.))), 3);
        assert_eq!(layout.index_at(point(px(15.), px(26.))), 4);
    }

    #[test]
    fn text_after_a_fenced_block_starts_on_its_own_line() {
        assert_eq!(build("```\na\n```\nb").0.as_ref(), "a\nb");
        assert_eq!(build("```\na\n```\n").0.as_ref(), "a");
    }

    #[test]
    fn a_heading_covers_its_own_line_only() {
        let (display, runs) = build("## Start **now**\nbody\n##### small\n# End");
        let lines: Vec<_> = heading_lines(&display, &runs)
            .into_iter()
            .map(|range| &display[range])
            .collect();
        assert_eq!(lines, ["## Start now", "# End"]);
    }

    #[test]
    fn selection_highlight_splits_and_merges_overlapping_ranges() {
        let bold = HighlightStyle {
            font_weight: Some(gpui::FontWeight::BOLD),
            ..Default::default()
        };
        let background = Some(gpui::hsla(0., 0., 0., 1.));
        let selection = HighlightStyle {
            background_color: background,
            ..Default::default()
        };
        let merged = merge_highlights(vec![(0..5, bold), (2..4, selection)]);
        let ranges: Vec<_> = merged.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(ranges, vec![0..2, 2..4, 4..5]);
        assert_eq!(merged[0].1.font_weight, Some(gpui::FontWeight::BOLD));
        assert_eq!(merged[1].1.font_weight, Some(gpui::FontWeight::BOLD));
        assert_eq!(merged[1].1.background_color, background);
        assert_eq!(merged[2].1.font_weight, Some(gpui::FontWeight::BOLD));
    }
}
