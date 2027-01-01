use super::*;

pub(super) fn linked_inline(
    text: &str,
    row_id: usize,
    links: Option<&Backlinks>,
    notes: &[MemoryNote],
    theme: &crate::theme::Theme,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let c = &theme.colors;
    let mut parts = Vec::new();
    let mut remaining = text;
    let mut link_index = 0usize;
    while let Some(start) = remaining.find("[[") {
        if start > 0 {
            parts.push(
                div()
                    .child(remaining[..start].to_owned())
                    .into_any_element(),
            );
        }
        let after = &remaining[start + 2..];
        let Some(end) = after.find("]]") else {
            parts.push(
                div()
                    .child(remaining[start..].to_owned())
                    .into_any_element(),
            );
            remaining = "";
            break;
        };
        let target = &after[..end];
        let display = target
            .split_once('|')
            .map(|(_, label)| label)
            .unwrap_or_else(|| target.split('#').next().unwrap_or(target));
        let resolved = links
            .and_then(|links| links.resolve(target))
            .and_then(|index| notes.get(index));
        if let Some(resolved) = resolved {
            let path = resolved.path.clone();
            let id = link_index;
            link_index += 1;
            parts.push(
                div()
                    .id(SharedString::from(format!(
                        "memory-bulletin-link-{row_id}-{id}-{path}"
                    )))
                    .cursor_pointer()
                    .text_color(hsla(c.accent_2))
                    .hover(|style| style.text_color(hsla(c.text)))
                    .child(display.to_owned())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.memory.open_link(&path);
                        this.memory_input = super::MemoryInput::None;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        } else {
            parts.push(
                div()
                    .text_color(hsla(c.faint))
                    .child(display.to_owned())
                    .into_any_element(),
            );
        }
        remaining = &after[end + 2..];
    }
    if !remaining.is_empty() {
        parts.push(div().child(remaining.to_owned()).into_any_element());
    }
    div().flex().flex_wrap().children(parts).into_any_element()
}

/// What a note's text is drawn with.
pub(super) struct Reader<'a> {
    pub(super) links: &'a Backlinks,
    pub(super) notes: &'a [MemoryNote],
    pub(super) theme: &'a crate::theme::Theme,
    pub(super) mono: &'a Font,
    /// The interface font, which draws headings: the reading font may have no bold face.
    pub(super) ui: &'a Font,
    /// Whether a code span naming a file and line opens it in the Project tab.
    pub(super) code_links: bool,
}

/// Where a link in a note's text goes.
pub(super) enum LinkTo {
    Note(String),
    Code { path: String, line: u32 },
}

pub(super) fn linked_body(
    blocks: &[Block],
    reader: &Reader,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let Reader {
        theme, mono, ui, ..
    } = *reader;
    let s = &theme.sizes;
    let c = &theme.colors;
    let body_size = s.text + 2.0;
    let heading_color = hsla(c.ink);
    let blocks = blocks.iter().enumerate().map(|(index, block)| {
        let text = |spans: &[Span], item, cx: &mut Context<RoomiaApp>| {
            note_spans(spans, (index, item), reader, cx)
        };
        let element = match block {
            Block::Heading { level, spans } => {
                let size = heading_size(*level);
                div()
                    // Before the weight: a font brings its own.
                    .font(ui.clone())
                    .text_size(px(size))
                    .line_height(px(size * 1.42))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(heading_color)
                    .child(text(spans, 0, cx))
            }
            Block::Lead(spans) | Block::Paragraph(spans) => div().child(text(spans, 0, cx)),
            Block::Bullets(items) | Block::Numbered { items, .. } => {
                let start = match block {
                    Block::Numbered { start, .. } => Some(*start),
                    _ => None,
                };
                let marker_width = start.map_or(body_size * 0.75, |start| {
                    let last = start.saturating_add(items.len().saturating_sub(1) as u64);
                    body_size * (1.0 + last.checked_ilog10().unwrap_or(0) as f32 * 0.65)
                });
                div()
                    .flex()
                    .flex_col()
                    .children(items.iter().enumerate().map(|(item, spans)| {
                        let marker = start.map_or_else(
                            || "•".into(),
                            |start| format!("{}.", start.saturating_add(item as u64)),
                        );
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .gap(px(s.small))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(marker_width))
                                    .whitespace_nowrap()
                                    .text_right()
                                    .text_color(hsla(c.muted))
                                    .child(marker),
                            )
                            .child(div().flex_1().min_w_0().child(text(spans, item, cx)))
                    }))
            }
            Block::Code(code) => div()
                .p(px(s.pad_small))
                .rounded(px(theme.radii.row))
                .bg(hsla(c.raised))
                .font(mono.clone())
                .text_size(px(body_size - 1.0))
                .child(code.clone()),
        };
        let space = if index == 0 {
            0.0
        } else if let Block::Heading { level, .. } = block {
            if *level == 1 { 20.0 } else { 24.0 }
        } else if matches!(blocks[index - 1], Block::Heading { .. }) {
            8.0
        } else {
            18.0
        };
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .pt(px(space))
            .child(element.w_full().min_w_0())
    });
    // A definite width gives GPUI a wrap constraint, including for long uninterrupted tokens.
    div()
        .w_full()
        .min_w_0()
        .max_w(px(body_size * 64.0))
        .flex_none()
        .flex()
        .flex_col()
        .whitespace_normal()
        .text_left()
        .text_size(px(body_size))
        .line_height(px(body_size * 1.8))
        .text_color(hsla(c.text))
        .children(blocks)
        .into_any_element()
}

/// The 24, 17 and 15px heading scale.
fn heading_size(level: u8) -> f32 {
    match level {
        1 => 24.0,
        2 => 17.0,
        _ => 15.0,
    }
}

fn note_spans(
    spans: &[Span],
    (block, item): (usize, usize),
    reader: &Reader,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let Reader {
        links, notes, mono, ..
    } = *reader;
    let c = &reader.theme.colors;
    let mut text = String::new();
    let mut highlights = Vec::new();
    let mut fonts = Vec::new();
    let mut ranges = Vec::new();
    let mut targets = Vec::new();
    for span in spans {
        let start = text.len();
        match span {
            Span::Text(plain) => text.push_str(plain),
            Span::Code(code) => {
                text.push_str(code);
                let range = start..text.len();
                fonts.push((range.clone(), mono.family.clone()));
                let place = code_place(code).filter(|_| reader.code_links);
                if let Some((path, line)) = place {
                    ranges.push(range.clone());
                    targets.push(LinkTo::Code {
                        path: path.to_owned(),
                        line,
                    });
                }
                highlights.push((
                    range,
                    HighlightStyle {
                        color: place.map(|_| hsla(c.accent_2)),
                        background_color: Some(hsla(c.hover)),
                        ..Default::default()
                    },
                ));
            }
            Span::Wikilink { target, label } => {
                text.push_str(label);
                let range = start..text.len();
                let resolved = links.resolve(target).and_then(|index| notes.get(index));
                if let Some(note) = resolved {
                    ranges.push(range.clone());
                    targets.push(LinkTo::Note(note.path.clone()));
                }
                highlights.push((
                    range,
                    HighlightStyle {
                        color: Some(hsla(if resolved.is_some() {
                            c.accent_2
                        } else {
                            c.faint
                        })),
                        ..Default::default()
                    },
                ));
            }
        }
    }
    let text = StyledText::new(text)
        .with_highlights(highlights)
        .with_font_family_overrides(fonts);
    if ranges.is_empty() {
        text.into_any_element()
    } else {
        let id = SharedString::from(format!("memory-wikilink-{block}-{item}"));
        let open = cx.listener(move |this, link: &usize, _, cx| {
            this.memory_input = super::MemoryInput::None;
            match &targets[*link] {
                LinkTo::Note(path) => {
                    this.memory.open_link(path);
                }
                LinkTo::Code { path, line } => this.open_code(path.clone(), *line, cx),
            }
            cx.notify();
        });
        InteractiveText::new(id, text)
            .on_click(ranges, move |link, window, cx| open(&link, window, cx))
            .into_any_element()
    }
}
