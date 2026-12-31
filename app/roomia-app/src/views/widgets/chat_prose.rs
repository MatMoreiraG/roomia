//! Chat message prose: the spans of `state::chat_format` drawn as one wrapped text block. Inline
//! code and fenced code use the monospace font on a tinted background; markers are dimmed.
//! The mouse selects text, and Ctrl/Cmd+C copies the selection as its original text (markers,
//! backticks and fence lines included). Colours, sizes and fonts come from the theme.
#![allow(dead_code)]

use std::{ops::Range, sync::Arc, time::Instant};

use gpui::{
    App, Context, FocusHandle, FontStyle, FontWeight, HighlightStyle, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Render, RenderOnce, SharedString, Styled, StyledText, TextLayout,
    Window, canvas, div, point, prelude::FluentBuilder, px,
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
    layout: TextLayout,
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
            layout: TextLayout::default(),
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
        match self.layout.index_for_position(position) {
            Ok(index) | Err(index) => index,
        }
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
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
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

/// GPUI shapes one size per block. Keep its advances for selection and wrapping
/// and draw smaller code glyphs on the same baseline, inside their original cells.
fn inline_code(
    layout: TextLayout,
    ranges: Vec<(Range<usize>, Hsla)>,
    height: Pixels,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            let origin = layout.bounds().origin;
            let mut top = origin.y;
            let mut start = 0;
            let mut spans = ranges.iter().peekable();
            for line in layout.line_layouts() {
                let text = &line.unwrapped_layout;
                let baseline = (height + text.ascent - text.descent) * 0.5;
                let mut wraps = line.wrap_boundaries.iter().peekable();
                let mut left = origin.x;
                for (run_ix, run) in text.runs.iter().enumerate() {
                    for (glyph_ix, glyph) in run.glyphs.iter().enumerate() {
                        if wraps
                            .next_if(|b| b.run_ix == run_ix && b.glyph_ix == glyph_ix)
                            .is_some()
                        {
                            top += height;
                            left = origin.x - glyph.position.x;
                        }
                        let index = start + glyph.index;
                        while spans.next_if(|(span, _)| span.end <= index).is_some() {}
                        let Some((span, color)) = spans.peek() else {
                            return;
                        };
                        // GPUI paints colour emoji independently of the text colour.
                        if glyph.is_emoji || index < span.start {
                            continue;
                        }
                        let at = point(
                            left + glyph.position.x + text.font_size * 0.035,
                            top + baseline + glyph.position.y,
                        );
                        let _ = window.paint_glyph(
                            at,
                            run.font_id,
                            glyph.id,
                            text.font_size * 0.88,
                            *color,
                        );
                    }
                }
                start += text.len + 1;
                top += height;
            }
        },
    )
    .absolute()
    .inset_0()
}

impl Render for ChatProse {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let mono = self.fonts.mono.family.clone();

        let mut highlights = Vec::new();
        let mut families = Vec::new();
        for run in &self.runs {
            let range = run.display.clone();
            match run.kind {
                SpanKind::Strong { .. } => highlights.push((
                    range,
                    HighlightStyle {
                        font_weight: Some(FontWeight::BOLD),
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
                    families.push((range.clone(), mono.clone()));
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
                    families.push((range.clone(), mono.clone()));
                    highlights.push((
                        range,
                        HighlightStyle {
                            background_color: Some(hsla(c.raised)),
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
        let mut highlights = merge_highlights(highlights);
        let mut code = Vec::new();
        let mut inline = self
            .runs
            .iter()
            .filter(|run| matches!(run.kind, SpanKind::InlineCode { .. }))
            .peekable();
        for (range, style) in &mut highlights {
            while inline
                .next_if(|run| run.display.end <= range.start)
                .is_some()
            {}
            if inline
                .peek()
                .is_some_and(|run| run.display.start <= range.start)
            {
                code.push((range.clone(), style.color.unwrap_or_else(|| hsla(c.cyan))));
                style.fade_out = Some(1.);
            } else if let Some(color) = style.color
                && color.a < 1.
            {
                // Highlight colours blend with the inherited text. Fade the
                // resulting glyph as well during the first part of the ink wave.
                style.fade_out = Some(1. - color.a);
            }
        }

        let text = StyledText::new(self.display.clone())
            .with_highlights(highlights)
            .with_font_family_overrides(families);
        // Mouse positions are resolved against the layout of the last paint.
        self.layout = text.layout().clone();

        div()
            .track_focus(&self.focus_handle)
            .w_full()
            .min_w_0()
            .font(self.fonts.ui.clone())
            .text_size(px(theme.sizes.text))
            .line_height(px(theme.chat.line_height))
            .text_color(hsla(c.text))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(text)
            .when(!code.is_empty(), |el| {
                el.child(inline_code(
                    self.layout.clone(),
                    code,
                    px(theme.chat.line_height),
                ))
            })
            .when(wave.is_some(), |el| el.child(motion::frames()))
    }
}

#[cfg(test)]
mod tests {
    use super::{build, merge_highlights};
    use gpui::HighlightStyle;

    #[test]
    fn text_after_a_fenced_block_starts_on_its_own_line() {
        assert_eq!(build("```\na\n```\nb").0.as_ref(), "a\nb");
        assert_eq!(build("```\na\n```\n").0.as_ref(), "a");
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
