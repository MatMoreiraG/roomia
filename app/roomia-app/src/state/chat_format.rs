//! Pure parser for chat message prose, inline code and fenced code blocks.
//!
//! Every parsed [`ChatSpan`] retains its exact byte range and original slice of the input, so
//! concatenating the raw text of all spans always reproduces the input byte-for-byte.
//! Plain data with no GPUI types.

#![allow(dead_code)]

use std::ops::Range;

/// One contiguous slice of a chat message with its formatting role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatSpan {
    /// Byte range of this span in the original input.
    pub range: Range<usize>,
    /// Exact original text (`&input[range]`).
    pub raw: String,
    /// Formatting role of this span.
    pub kind: SpanKind,
}

/// Supported formatting roles for chat spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpanKind {
    /// Ordinary prose text, including whitespace and line breaks.
    Prose,
    /// Bold prose (`**...**`). `inner` is the byte range inside [`ChatSpan::raw`] without markers.
    Strong { inner: Range<usize> },
    /// Emphasized prose (`*...*` or `_..._`). `inner` is the byte range inside [`ChatSpan::raw`].
    Emphasis { inner: Range<usize> },
    /// Inline code (`` `...` `` or multi-backtick). `inner` is the byte range inside [`ChatSpan::raw`].
    InlineCode { inner: Range<usize> },
    /// Fenced code block (```` ``` ```` or `~~~`).
    FencedCode {
        /// Optional language identifier from the opening fence's info string.
        language: Option<String>,
        /// Byte range inside [`ChatSpan::raw`] of the code body without fence lines.
        body: Range<usize>,
        /// Whether a matching closing fence was present (false when unclosed at EOF).
        closed: bool,
    },
    /// ATX heading prefix at the start of a line (`# ` .. `###### `).
    HeadingMarker { level: u8 },
    /// Unordered or ordered list marker at the start of a line (`- `, `* `, `+ `, `1. `).
    ListMarker,
    /// Blockquote prefix at the start of a line (`> `).
    QuoteMarker,
}

impl ChatSpan {
    /// Exact original text from the input.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Display text for rendering: strips syntax delimiters for styled spans and returns the
    /// code body for fenced blocks, while always borrowing from [`Self::raw`].
    pub fn display_text(&self) -> &str {
        match &self.kind {
            SpanKind::Prose
            | SpanKind::HeadingMarker { .. }
            | SpanKind::ListMarker
            | SpanKind::QuoteMarker => &self.raw,
            SpanKind::Strong { inner }
            | SpanKind::Emphasis { inner }
            | SpanKind::InlineCode { inner } => &self.raw[inner.clone()],
            SpanKind::FencedCode { body, .. } => &self.raw[body.clone()],
        }
    }

    /// True for inline code and fenced code blocks.
    pub fn is_code(&self) -> bool {
        matches!(
            self.kind,
            SpanKind::InlineCode { .. } | SpanKind::FencedCode { .. }
        )
    }

    /// Language tag of a fenced code block, if present.
    pub fn language(&self) -> Option<&str> {
        match &self.kind {
            SpanKind::FencedCode { language, .. } => language.as_deref(),
            _ => None,
        }
    }
}

/// Concatenates the exact original text of `spans`. For any output of [`parse`], this equals
/// the original input byte-for-byte.
pub fn reconstruct(spans: &[ChatSpan]) -> String {
    let total = spans.iter().map(|span| span.raw.len()).sum();
    let mut out = String::with_capacity(total);
    for span in spans {
        out.push_str(&span.raw);
    }
    out
}

/// Parses `input` into contiguous [`ChatSpan`]s covering `0..input.len()`.
///
/// Adjacent [`SpanKind::Prose`] spans are merged. Unknown or unclosed inline markers remain
/// [`SpanKind::Prose`] so no characters are ever dropped or rewritten.
pub fn parse(input: &str) -> Vec<ChatSpan> {
    if input.is_empty() {
        return Vec::new();
    }

    let mut spans: Vec<ChatSpan> = Vec::new();
    let mut pos = 0;

    while pos < input.len() {
        let at_line_start = pos == 0 || input.as_bytes()[pos - 1] == b'\n';

        if at_line_start {
            if let Some((end, kind)) = parse_fenced_code(input, pos) {
                push_span(&mut spans, input, pos..end, kind);
                pos = end;
                continue;
            }
            if let Some((end, kind)) = parse_line_marker(input, pos) {
                push_span(&mut spans, input, pos..end, kind);
                pos = end;
                continue;
            }
        }

        let byte = input.as_bytes()[pos];
        if byte == b'`' {
            if let Some((end, inner)) = parse_inline_code(input, pos) {
                push_span(&mut spans, input, pos..end, SpanKind::InlineCode { inner });
                pos = end;
                continue;
            }
            // Unclosed backtick run: consume the whole run as prose so we don't re-match inside it.
            let run = count_byte(input, pos, b'`');
            push_span(&mut spans, input, pos..pos + run, SpanKind::Prose);
            pos += run;
            continue;
        }

        if byte == b'*' {
            if let Some((end, inner)) = parse_strong(input, pos) {
                push_span(&mut spans, input, pos..end, SpanKind::Strong { inner });
                pos = end;
                continue;
            }
            if let Some((end, inner)) = parse_emphasis_star(input, pos) {
                push_span(&mut spans, input, pos..end, SpanKind::Emphasis { inner });
                pos = end;
                continue;
            }
        }

        if byte == b'_'
            && let Some((end, inner)) = parse_emphasis_underscore(input, pos)
        {
            push_span(&mut spans, input, pos..end, SpanKind::Emphasis { inner });
            pos = end;
            continue;
        }

        let next = next_interesting(input, pos);
        push_span(&mut spans, input, pos..next, SpanKind::Prose);
        pos = next;
    }

    spans
}

fn push_span(spans: &mut Vec<ChatSpan>, input: &str, range: Range<usize>, kind: SpanKind) {
    if range.is_empty() {
        return;
    }
    if kind == SpanKind::Prose
        && let Some(last) = spans.last_mut()
        && last.kind == SpanKind::Prose
        && last.range.end == range.start
    {
        last.range.end = range.end;
        last.raw.push_str(&input[range]);
        return;
    }
    spans.push(ChatSpan {
        raw: input[range.clone()].to_owned(),
        range,
        kind,
    });
}

fn count_byte(input: &str, start: usize, target: u8) -> usize {
    input.as_bytes()[start..]
        .iter()
        .take_while(|&&b| b == target)
        .count()
}

/// Advances at least one UTF-8 character from `pos`, stopping before the next potential marker
/// or immediately after a newline so line-start constructs are checked.
fn next_interesting(input: &str, pos: usize) -> usize {
    let bytes = input.as_bytes();
    let ch = input[pos..].chars().next().expect("pos < input.len()");
    let mut i = pos + ch.len_utf8();
    if ch == '\n' {
        return i;
    }
    while i < bytes.len() {
        match bytes[i] {
            b'`' | b'*' | b'_' => break,
            b'\n' => {
                i += 1;
                break;
            }
            _ => i += 1,
        }
    }
    i
}

/// Returns `(line_content_end, next_line_start)` for the line starting at `pos`.
fn line_bounds(input: &str, pos: usize) -> (usize, usize) {
    let bytes = input.as_bytes();
    let mut i = pos;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    let content_end = if i > pos && bytes[i - 1] == b'\r' {
        i - 1
    } else {
        i
    };
    let next = if i < bytes.len() { i + 1 } else { i };
    (content_end, next)
}

fn parse_fenced_code(input: &str, start: usize) -> Option<(usize, SpanKind)> {
    let (line_end, after_open) = line_bounds(input, start);
    let open_line = &input[start..line_end];
    let indent = count_byte(open_line, 0, b' ');
    if indent > 3 {
        return None;
    }
    let rest = &open_line[indent..];
    let marker = *rest.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let fence_len = count_byte(rest, 0, marker);
    if fence_len < 3 {
        return None;
    }
    let info = rest[fence_len..].trim();
    if marker == b'`' && info.contains('`') {
        return None;
    }
    let language = info
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let body_start = after_open;
    let mut cursor = after_open;
    while cursor < input.len() {
        let (close_content_end, after_close) = line_bounds(input, cursor);
        let candidate = &input[cursor..close_content_end];
        if is_closing_fence(candidate, marker, fence_len) {
            let body_end = strip_one_line_ending(input, body_start, cursor);
            return Some((
                after_close,
                SpanKind::FencedCode {
                    language,
                    body: (body_start - start)..(body_end - start),
                    closed: true,
                },
            ));
        }
        cursor = after_close;
    }

    // Unclosed fence runs to EOF.
    let end = input.len();
    Some((
        end,
        SpanKind::FencedCode {
            language,
            body: (body_start - start)..(end - start),
            closed: false,
        },
    ))
}

fn is_closing_fence(line: &str, marker: u8, min_len: usize) -> bool {
    let indent = count_byte(line, 0, b' ');
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    let len = count_byte(rest, 0, marker);
    len >= min_len && rest[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn strip_one_line_ending(input: &str, min_pos: usize, pos: usize) -> usize {
    if pos > min_pos && input.as_bytes()[pos - 1] == b'\n' {
        let without_lf = pos - 1;
        if without_lf > min_pos && input.as_bytes()[without_lf - 1] == b'\r' {
            return without_lf - 1;
        }
        return without_lf;
    }
    pos
}

fn parse_line_marker(input: &str, start: usize) -> Option<(usize, SpanKind)> {
    let (line_end, _) = line_bounds(input, start);
    let line = &input[start..line_end];

    // ATX heading: 0..=3 leading spaces, 1..=6 '#', then space or tab.
    let spaces = count_byte(line, 0, b' ');
    if spaces <= 3 {
        let after_spaces = &line[spaces..];
        let hashes = count_byte(after_spaces, 0, b'#');
        if (1..=6).contains(&hashes) {
            let after_hashes = &after_spaces[hashes..];
            if after_hashes.starts_with([' ', '\t']) {
                let end = start + spaces + hashes + 1;
                return Some((
                    end,
                    SpanKind::HeadingMarker {
                        level: hashes as u8,
                    },
                ));
            }
        }
        // Blockquote: 0..=3 leading spaces, '>', optional single space.
        if let Some(after_gt) = after_spaces.strip_prefix('>') {
            let extra = usize::from(after_gt.starts_with(' '));
            let end = start + spaces + 1 + extra;
            return Some((end, SpanKind::QuoteMarker));
        }
    }

    // List marker: optional indentation, then '-', '*', '+' or digits + '.', followed by space/tab.
    let indent = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let rest = &line[indent..];
    if let Some(first) = rest.as_bytes().first().copied() {
        if matches!(first, b'-' | b'*' | b'+') && rest[1..].starts_with([' ', '\t']) {
            return Some((start + indent + 2, SpanKind::ListMarker));
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if (1..=9).contains(&digits)
            && rest.as_bytes().get(digits) == Some(&b'.')
            && rest[digits + 1..].starts_with([' ', '\t'])
        {
            return Some((start + indent + digits + 2, SpanKind::ListMarker));
        }
    }

    None
}

fn parse_inline_code(input: &str, start: usize) -> Option<(usize, Range<usize>)> {
    let width = count_byte(input, start, b'`');
    if width == 0 {
        return None;
    }
    let bytes = input.as_bytes();
    let mut i = start + width;
    while i < bytes.len() {
        // Do not cross blank lines so an unclosed backtick cannot consume later paragraphs.
        if bytes[i] == b'\n' && is_blank_line_at(bytes, i + 1) {
            return None;
        }
        if bytes[i] == b'`' {
            let run = count_byte(input, i, b'`');
            if run == width {
                let end = i + run;
                let mut inner_start = width;
                let mut inner_end = i - start;
                let inner = &input[start + inner_start..start + inner_end];
                if inner.len() >= 2
                    && inner.starts_with(' ')
                    && inner.ends_with(' ')
                    && inner.bytes().any(|b| b != b' ')
                {
                    inner_start += 1;
                    inner_end -= 1;
                }
                return Some((end, inner_start..inner_end));
            }
            i += run;
            continue;
        }
        i += 1;
    }
    None
}

fn is_blank_line_at(bytes: &[u8], mut i: usize) -> bool {
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => return true,
            _ => return false,
        }
    }
    false
}

fn parse_strong(input: &str, start: usize) -> Option<(usize, Range<usize>)> {
    if !input[start..].starts_with("**") {
        return None;
    }
    let content_start = start + 2;
    let first = input[content_start..].chars().next()?;
    if first.is_whitespace() || first == '*' || first == '`' {
        return None;
    }
    let (line_end, _) = line_bounds(input, start);
    let mut i = content_start;
    while i + 1 < line_end {
        let b = input.as_bytes()[i];
        if b == b'`' {
            return None;
        }
        if b == b'*' && input.as_bytes()[i + 1] == b'*' {
            let prev = input[content_start..i].chars().next_back()?;
            if !prev.is_whitespace() {
                let end = i + 2;
                return Some((end, 2..(i - start)));
            }
        }
        i += 1;
    }
    None
}

fn parse_emphasis_star(input: &str, start: usize) -> Option<(usize, Range<usize>)> {
    if !input[start..].starts_with('*') || input[start..].starts_with("**") {
        return None;
    }
    let content_start = start + 1;
    let first = input[content_start..].chars().next()?;
    if first.is_whitespace() || first == '*' || first == '`' {
        return None;
    }
    let (line_end, _) = line_bounds(input, start);
    let mut i = content_start;
    while i < line_end {
        let b = input.as_bytes()[i];
        if b == b'`' {
            return None;
        }
        if b == b'*' {
            if i + 1 < line_end && input.as_bytes()[i + 1] == b'*' {
                i += 2;
                continue;
            }
            let prev = input[content_start..i].chars().next_back()?;
            if !prev.is_whitespace() {
                let end = i + 1;
                return Some((end, 1..(i - start)));
            }
        }
        i += 1;
    }
    None
}

fn parse_emphasis_underscore(input: &str, start: usize) -> Option<(usize, Range<usize>)> {
    if !input[start..].starts_with('_') || input[start..].starts_with("__") {
        return None;
    }
    // Require word boundary before opening '_' so snake_case stays prose.
    if let Some(prev) = input[..start].chars().next_back()
        && prev.is_alphanumeric()
    {
        return None;
    }
    let content_start = start + 1;
    let first = input[content_start..].chars().next()?;
    if first.is_whitespace() || first == '_' || first == '`' {
        return None;
    }
    let (line_end, _) = line_bounds(input, start);
    let mut i = content_start;
    while i < line_end {
        let b = input.as_bytes()[i];
        if b == b'`' {
            return None;
        }
        if b == b'_' {
            if i + 1 < line_end && input.as_bytes()[i + 1] == b'_' {
                i += 2;
                continue;
            }
            let prev = input[content_start..i].chars().next_back()?;
            let after_ok = input[i + 1..]
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_alphanumeric());
            if !prev.is_whitespace() && after_ok {
                let end = i + 1;
                return Some((end, 1..(i - start)));
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_exact_roundtrip(input: &str) -> Vec<ChatSpan> {
        let spans = parse(input);
        assert_eq!(reconstruct(&spans), input, "roundtrip failed for {input:?}");
        if input.is_empty() {
            assert!(spans.is_empty());
            return spans;
        }
        assert_eq!(spans[0].range.start, 0);
        assert_eq!(spans.last().unwrap().range.end, input.len());
        for pair in spans.windows(2) {
            assert_eq!(pair[0].range.end, pair[1].range.start);
            assert!(
                !(pair[0].kind == SpanKind::Prose && pair[1].kind == SpanKind::Prose),
                "adjacent prose spans were not merged: {spans:?}"
            );
        }
        for span in &spans {
            assert_eq!(&input[span.range.clone()], span.raw());
            // Ensure display_text never panics on UTF-8 boundaries.
            let _ = span.display_text();
        }
        spans
    }

    #[test]
    fn empty_and_plain_prose_roundtrip() {
        assert_exact_roundtrip("");
        let spans = assert_exact_roundtrip("Hello world.\nSecond line with   spaces.\n");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].kind, SpanKind::Prose);
        assert_eq!(spans[0].display_text(), spans[0].raw());
    }

    #[test]
    fn inline_code_single_and_multi_backticks() {
        let input = "Run `cargo fmt` or ``use `ticks` inside`` now.";
        let spans = assert_exact_roundtrip(input);
        let codes: Vec<(&str, &str)> = spans
            .iter()
            .filter(|s| s.is_code())
            .map(|s| (s.raw(), s.display_text()))
            .collect();
        assert_eq!(
            codes,
            vec![
                ("`cargo fmt`", "cargo fmt"),
                ("``use `ticks` inside``", "use `ticks` inside"),
            ]
        );
    }

    #[test]
    fn inline_code_strips_single_padding_space_in_display_only() {
        let input = "Use `` ` `` literally.";
        let spans = assert_exact_roundtrip(input);
        let code = spans.iter().find(|s| s.is_code()).expect("inline code");
        assert_eq!(code.raw(), "`` ` ``");
        assert_eq!(code.display_text(), "`");
    }

    #[test]
    fn unclosed_backtick_and_blank_line_stay_prose() {
        let spans = assert_exact_roundtrip("Unclosed `tick here\n\nand another `tick.");
        assert!(spans.iter().all(|s| s.kind == SpanKind::Prose));
    }

    #[test]
    fn fenced_code_blocks_backtick_and_tilde_with_language() {
        let input = "Before\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\nAfter\n~~~toml\nkey = 1\n~~~";
        let spans = assert_exact_roundtrip(input);
        let blocks: Vec<_> = spans
            .iter()
            .filter(|s| matches!(s.kind, SpanKind::FencedCode { .. }))
            .collect();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].language(), Some("rust"));
        assert_eq!(
            blocks[0].display_text(),
            "fn main() {\n    println!(\"hi\");\n}"
        );
        assert!(matches!(
            blocks[0].kind,
            SpanKind::FencedCode { closed: true, .. }
        ));
        assert_eq!(blocks[1].language(), Some("toml"));
        assert_eq!(blocks[1].display_text(), "key = 1");
        assert!(matches!(
            blocks[1].kind,
            SpanKind::FencedCode { closed: true, .. }
        ));
    }

    #[test]
    fn unclosed_fenced_code_block_preserves_exact_text() {
        let input = "Streaming:\n```python\ndef f():\n    return 1";
        let spans = assert_exact_roundtrip(input);
        let block = spans.last().expect("fenced block");
        assert_eq!(block.language(), Some("python"));
        assert_eq!(block.display_text(), "def f():\n    return 1");
        assert!(matches!(
            block.kind,
            SpanKind::FencedCode { closed: false, .. }
        ));
    }

    #[test]
    fn fenced_code_ignores_inline_markers_inside_body() {
        let input = "```\n**not bold** and `not inline`\n# not heading\n```\n";
        let spans = assert_exact_roundtrip(input);
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0].display_text(),
            "**not bold** and `not inline`\n# not heading"
        );
    }

    #[test]
    fn crlf_fenced_code_and_prose_roundtrip() {
        let input = "Intro\r\n```sh\r\necho hi\r\n```\r\nDone\r\n";
        let spans = assert_exact_roundtrip(input);
        let block = spans
            .iter()
            .find(|s| matches!(s.kind, SpanKind::FencedCode { .. }))
            .expect("fenced block");
        assert_eq!(block.language(), Some("sh"));
        assert_eq!(block.display_text(), "echo hi");
    }

    #[test]
    fn strong_and_emphasis_keep_snake_case_and_math_as_prose() {
        let input = "Check **bold**, *italic*, _under_, snake_case_var and a * b * c.";
        let spans = assert_exact_roundtrip(input);
        let styled: Vec<(&str, &str)> = spans
            .iter()
            .filter(|s| matches!(s.kind, SpanKind::Strong { .. } | SpanKind::Emphasis { .. }))
            .map(|s| (s.raw(), s.display_text()))
            .collect();
        assert_eq!(
            styled,
            vec![
                ("**bold**", "bold"),
                ("*italic*", "italic"),
                ("_under_", "under")
            ]
        );
    }

    #[test]
    fn headings_lists_and_quotes_with_inline_code() {
        let input = "## Title `v1`\n- item **one**\n1. step `two`\n> quoted _note_\n";
        let spans = assert_exact_roundtrip(input);
        assert!(
            spans
                .iter()
                .any(|s| s.kind == SpanKind::HeadingMarker { level: 2 })
        );
        assert_eq!(
            spans
                .iter()
                .filter(|s| s.kind == SpanKind::ListMarker)
                .count(),
            2
        );
        assert!(spans.iter().any(|s| s.kind == SpanKind::QuoteMarker));
        let codes: Vec<&str> = spans
            .iter()
            .filter(|s| matches!(s.kind, SpanKind::InlineCode { .. }))
            .map(ChatSpan::display_text)
            .collect();
        assert_eq!(codes, vec!["v1", "two"]);
    }

    #[test]
    fn unicode_and_mask_characters_roundtrip() {
        let input = "Resumo: **ação** com `código_🦀` e •••\n```txt\nlinha çãé\n```\n";
        let spans = assert_exact_roundtrip(input);
        let block = spans
            .iter()
            .find(|s| matches!(s.kind, SpanKind::FencedCode { .. }))
            .expect("block");
        assert_eq!(block.display_text(), "linha çãé");
    }

    #[test]
    fn triple_backtick_on_single_line_is_inline_code_not_fence() {
        let input = "```inline```";
        let spans = assert_exact_roundtrip(input);
        assert_eq!(spans.len(), 1);
        assert!(matches!(spans[0].kind, SpanKind::InlineCode { .. }));
        assert_eq!(spans[0].display_text(), "inline");
    }
}
