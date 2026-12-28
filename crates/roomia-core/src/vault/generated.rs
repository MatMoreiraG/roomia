//! Generated regions: idempotent `set_region`, lookup, removal, and tolerant parsing of
//! code-owned blocks inside markdown notes.
//!
//! A generated region is delimited by full-line HTML comments:
//!
//! ```markdown
//! <!-- roomia:gen NAME -->
//! ...
//! <!-- roomia:end NAME -->
//! ```
//!
//! Code writes facts only through these regions, leaving surrounding prose untouched. Markers
//! inside front matter or fenced code blocks are ignored.

// Some helpers wait for callers in later vault tasks (session, scaffold, route, lint).
#![allow(dead_code)]

use std::{collections::HashSet, ops::Range};

use super::note::frontmatter_range;

const BEGIN_PREFIX: &str = "roomia:gen";
const END_PREFIX: &str = "roomia:end";

/// A well-formed generated region found in a note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Region<'a> {
    pub name: &'a str,
    /// Full byte range from the start of the begin marker line to the end of the end marker line
    /// (including its trailing line break if present).
    pub span: Range<usize>,
    /// Byte range of the body between the begin marker line and the end marker line.
    pub body_span: Range<usize>,
}

/// Kind of damaged or anomalous region marker encountered while parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DamageKind {
    /// A `<!-- roomia:gen NAME -->` line with no matching `<!-- roomia:end NAME -->` before EOF or
    /// the next begin marker.
    UnclosedBegin,
    /// A `<!-- roomia:end NAME -->` line with no matching open `<!-- roomia:gen NAME -->`.
    OrphanEnd,
    /// A second complete region with the same name as an earlier complete region.
    DuplicateRegion,
    /// A comment line mentioning `roomia:gen` or `roomia:end` with invalid syntax.
    Malformed,
}

/// A damaged marker recorded during tolerant parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DamagedMarker<'a> {
    pub name: &'a str,
    pub kind: DamageKind,
    pub span: Range<usize>,
}

/// Result of parsing all generated regions and any damaged markers in a note.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParsedRegions<'a> {
    pub regions: Vec<Region<'a>>,
    pub damaged: Vec<DamagedMarker<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarkerKind {
    Begin,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Marker<'a> {
    kind: MarkerKind,
    name: &'a str,
}

struct OpenRegion<'a> {
    name: &'a str,
    begin_start: usize,
    body_start: usize,
}

/// Formats the opening marker line for region `name`.
pub(crate) fn begin_marker(name: &str) -> String {
    format!("<!-- {BEGIN_PREFIX} {name} -->")
}

/// Formats the closing marker line for region `name`.
pub(crate) fn end_marker(name: &str) -> String {
    format!("<!-- {END_PREFIX} {name} -->")
}

/// Scans `text` for generated regions and damaged markers.
///
/// Front matter and fenced code blocks outside regions are skipped. Inside an open region,
/// fences do not block the closing marker so truncated code blocks cannot swallow the rest of the
/// note. Damaged markers are recorded without failing or losing subsequent valid regions.
pub(crate) fn parse_regions(text: &str) -> ParsedRegions<'_> {
    let body_start = frontmatter_range(text).map_or(0, |(_, body)| body);
    let mut parsed = ParsedRegions::default();
    let mut seen_names: HashSet<&str> = HashSet::new();
    let mut open: Option<OpenRegion<'_>> = None;
    let mut fence: Option<(char, usize)> = None;

    let mut offset = body_start;
    for line in text[body_start..].split_inclusive('\n') {
        let line_start = offset;
        let line_end = offset + line.len();
        offset = line_end;
        let content = strip_line_ending(line);

        if open.is_none() && update_fence(content, &mut fence) {
            continue;
        }
        if open.is_none() && fence.is_some() {
            continue;
        }

        match parse_marker_line(content) {
            Some(Marker {
                kind: MarkerKind::Begin,
                name,
            }) => {
                if let Some(prev) = open.take() {
                    parsed.damaged.push(DamagedMarker {
                        name: prev.name,
                        kind: DamageKind::UnclosedBegin,
                        span: prev.begin_start..prev.body_start,
                    });
                }
                open = Some(OpenRegion {
                    name,
                    begin_start: line_start,
                    body_start: line_end,
                });
            }
            Some(Marker {
                kind: MarkerKind::End,
                name,
            }) => match open.as_ref() {
                Some(current) if current.name == name => {
                    let current = open.take().expect("open region");
                    let span = current.begin_start..line_end;
                    let body_span = current.body_start..line_start;
                    if !seen_names.insert(name) {
                        parsed.damaged.push(DamagedMarker {
                            name,
                            kind: DamageKind::DuplicateRegion,
                            span: span.clone(),
                        });
                    }
                    parsed.regions.push(Region {
                        name,
                        span,
                        body_span,
                    });
                }
                _ => {
                    parsed.damaged.push(DamagedMarker {
                        name,
                        kind: DamageKind::OrphanEnd,
                        span: line_start..line_end,
                    });
                }
            },
            None => {
                if is_malformed_marker_line(content) {
                    parsed.damaged.push(DamagedMarker {
                        name: "",
                        kind: DamageKind::Malformed,
                        span: line_start..line_end,
                    });
                }
            }
        }
    }

    if let Some(prev) = open.take() {
        parsed.damaged.push(DamagedMarker {
            name: prev.name,
            kind: DamageKind::UnclosedBegin,
            span: prev.begin_start..prev.body_start,
        });
    }

    parsed
}

/// Returns the body of the first well-formed region named `name`, without its trailing line break.
pub(crate) fn get_region<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let name = valid_name(name)?;
    let parsed = parse_regions(text);
    let region = parsed.regions.into_iter().find(|r| r.name == name)?;
    Some(strip_line_ending(&text[region.body_span]))
}

/// Replaces the body of region `name`, or inserts it before `## Related` (or at the end of the
/// note) when absent.
///
/// Idempotent: calling `set_region` twice with the same `name` and `body` leaves the note
/// unchanged. Damaged markers for `name` (unclosed begin, orphan end, or duplicate regions) are
/// repaired without deleting surrounding prose.
pub(crate) fn set_region(text: &str, name: &str, body: &str) -> String {
    let Some(name) = valid_name(name) else {
        return text.to_owned();
    };
    let nl = detect_newline(text);
    let body_start = frontmatter_range(text).map_or(0, |(_, body)| body);
    let parsed = parse_regions(text);

    let mut matching_regions: Vec<Range<usize>> = parsed
        .regions
        .iter()
        .filter(|r| r.name == name)
        .map(|r| r.span.clone())
        .collect();
    let orphan_begins: Vec<Range<usize>> = parsed
        .damaged
        .iter()
        .filter(|d| d.name == name && d.kind == DamageKind::UnclosedBegin)
        .map(|d| d.span.clone())
        .collect();
    let orphan_ends: Vec<Range<usize>> = parsed
        .damaged
        .iter()
        .filter(|d| d.name == name && d.kind == DamageKind::OrphanEnd)
        .map(|d| d.span.clone())
        .collect();

    if !matching_regions.is_empty() {
        let primary = matching_regions.remove(0);
        let trailing_nl = text[primary.clone()].ends_with('\n');
        let rendered = render_region(name, body, nl, trailing_nl);

        let mut removals: Vec<Range<usize>> = Vec::new();
        removals.extend(matching_regions);
        removals.extend(orphan_begins);
        removals.extend(orphan_ends);

        if removals.is_empty() {
            let mut out = String::with_capacity(text.len() + rendered.len());
            out.push_str(&text[..primary.start]);
            out.push_str(&rendered);
            out.push_str(&text[primary.end..]);
            return out;
        }

        // Apply replacement and removals from back to front so byte offsets stay valid.
        enum Op {
            Replace(Range<usize>, String),
            Remove(Range<usize>),
        }
        let mut ops: Vec<Op> = Vec::with_capacity(1 + removals.len());
        ops.push(Op::Replace(primary, rendered));
        ops.extend(removals.into_iter().map(Op::Remove));
        ops.sort_by_key(|op| match op {
            Op::Replace(span, _) | Op::Remove(span) => span.start,
        });

        let mut out = text.to_owned();
        for op in ops.into_iter().rev() {
            match op {
                Op::Replace(span, rep) => {
                    out.replace_range(span, &rep);
                }
                Op::Remove(span) => {
                    out = remove_line_span(&out, body_start, span);
                }
            }
        }
        return out;
    }

    if !orphan_begins.is_empty() {
        // Repair the first unclosed begin marker in place so prose after it stays intact.
        let primary = orphan_begins[0].clone();
        let trailing_nl = text[primary.clone()].ends_with('\n');
        let rendered = render_region(name, body, nl, trailing_nl);

        let mut out = text.to_owned();
        let mut ops: Vec<(Range<usize>, Option<String>)> = Vec::new();
        ops.push((primary, Some(rendered)));
        for span in orphan_begins.into_iter().skip(1).chain(orphan_ends) {
            ops.push((span, None));
        }
        ops.sort_by_key(|(span, _)| span.start);

        for (span, rep) in ops.into_iter().rev() {
            match rep {
                Some(rep) => out.replace_range(span, &rep),
                None => out = remove_line_span(&out, body_start, span),
            }
        }
        return out;
    }

    // Remove any stray orphan end markers for `name`, then insert a fresh region.
    let mut base = text.to_owned();
    if !orphan_ends.is_empty() {
        let mut sorted = orphan_ends;
        sorted.sort_by_key(|span| span.start);
        for span in sorted.into_iter().rev() {
            base = remove_line_span(&base, body_start, span);
        }
    }

    let base_body_start = frontmatter_range(&base).map_or(0, |(_, b)| b);
    let block = render_region(name, body, nl, true);
    insert_region(&base, base_body_start, &block, nl)
}

/// Removes every region (and any orphan marker) named `name`, cleaning up separator blank lines.
pub(crate) fn remove_region(text: &str, name: &str) -> String {
    let Some(name) = valid_name(name) else {
        return text.to_owned();
    };
    let body_start = frontmatter_range(text).map_or(0, |(_, body)| body);
    let parsed = parse_regions(text);

    let mut spans: Vec<Range<usize>> = parsed
        .regions
        .into_iter()
        .filter(|r| r.name == name)
        .map(|r| r.span)
        .collect();
    for damaged in parsed.damaged {
        if damaged.name == name
            && matches!(
                damaged.kind,
                DamageKind::UnclosedBegin | DamageKind::OrphanEnd
            )
        {
            spans.push(damaged.span);
        }
    }

    if spans.is_empty() {
        return text.to_owned();
    }

    spans.sort_by_key(|span| span.start);
    let mut out = text.to_owned();
    for span in spans.into_iter().rev() {
        out = remove_line_span(&out, body_start, span);
    }
    out
}

/// Returns `text` with all well-formed generated regions removed.
///
/// Damaged or unclosed markers are kept intact so that breaking a marker cannot hide prose edits.
pub(crate) fn strip_regions(text: &str) -> String {
    let body_start = frontmatter_range(text).map_or(0, |(_, body)| body);
    let parsed = parse_regions(text);
    if parsed.regions.is_empty() {
        return text.to_owned();
    }

    let mut out = text.to_owned();
    for region in parsed.regions.into_iter().rev() {
        out = remove_line_span(&out, body_start, region.span);
    }
    out
}

/// Returns true when `after` differs from `before` only inside well-formed generated regions
/// (including inserting, updating, or removing whole regions and their adjacent blank-line
/// separators).
///
/// Front matter changes, prose edits outside regions, and damaged markers that alter stripped text
/// return `false`.
pub(crate) fn is_region_only_edit(before: &str, after: &str) -> bool {
    if before == after {
        return true;
    }
    if strip_regions(before) == strip_regions(after) {
        return true;
    }

    let before_body = frontmatter_range(before).map_or(0, |(_, b)| b);
    let after_body = frontmatter_range(after).map_or(0, |(_, b)| b);
    if before[..before_body] != after[..after_body] {
        return false;
    }

    let before_regions = parse_regions(before).regions;
    let after_regions = parse_regions(after).regions;
    if before_regions.is_empty() && after_regions.is_empty() {
        return false;
    }

    let before_segs = prose_segments(before, before_body, &before_regions);
    let after_segs = prose_segments(after, after_body, &after_regions);
    segments_match_up_to_boundary_newlines(&before_segs, &after_segs)
}

fn prose_segments<'a>(text: &'a str, body_start: usize, regions: &[Region<'_>]) -> Vec<&'a str> {
    let mut segs = Vec::with_capacity(regions.len() + 1);
    let mut at = body_start;
    for region in regions {
        segs.push(&text[at..region.span.start]);
        at = region.span.end;
    }
    segs.push(&text[at..]);
    segs
}

/// Compares two lists of prose segments separated by region boundaries.
///
/// Non-boundary text must match byte-for-byte. At a region boundary, line breaks may differ in
/// count (for example when inserting a region adds a blank line before `## Related` or a trailing
/// newline at EOF), but two separate lines in the middle of prose cannot be merged into one line.
fn segments_match_up_to_boundary_newlines(before: &[&str], after: &[&str]) -> bool {
    let mut bi = 0;
    let mut boff = 0;
    let mut ai = 0;
    let mut aoff = 0;

    let mut started = false;

    loop {
        let before_at_boundary = boff == before[bi].len() && bi + 1 < before.len();
        let after_at_boundary = aoff == after[ai].len() && ai + 1 < after.len();

        let b_next = next_byte(before, bi, boff);
        let a_next = next_byte(after, ai, aoff);

        if before_at_boundary || after_at_boundary {
            let b_nl = consume_boundary_newlines(before, &mut bi, &mut boff);
            let a_nl = consume_boundary_newlines(after, &mut ai, &mut aoff);
            let b_done = next_byte(before, bi, boff).is_none();
            let a_done = next_byte(after, ai, aoff).is_none();
            if b_done && a_done {
                return true;
            }
            if started && (b_nl == 0) != (a_nl == 0) {
                return false;
            }
            continue;
        }

        // Look ahead: if one side has only newlines before its next region boundary, let boundary
        // handling align them together.
        let b_leads_to_boundary = has_only_newlines_to_boundary(before, bi, boff);
        let a_leads_to_boundary = has_only_newlines_to_boundary(after, ai, aoff);
        if b_leads_to_boundary || a_leads_to_boundary {
            let b_nl = consume_boundary_newlines(before, &mut bi, &mut boff);
            let a_nl = consume_boundary_newlines(after, &mut ai, &mut aoff);
            let b_done = next_byte(before, bi, boff).is_none();
            let a_done = next_byte(after, ai, aoff).is_none();
            if b_done && a_done {
                return true;
            }
            if started && (b_nl == 0) != (a_nl == 0) {
                return false;
            }
            continue;
        }

        match (b_next, a_next) {
            (None, None) => return true,
            (Some(bb), Some(ab)) if bb == ab => {
                started = true;
                boff += 1;
                aoff += 1;
            }
            _ => return false,
        }
    }
}

fn next_byte(segs: &[&str], idx: usize, off: usize) -> Option<u8> {
    segs.get(idx)?.as_bytes().get(off).copied()
}

fn has_only_newlines_to_boundary(segs: &[&str], idx: usize, off: usize) -> bool {
    if idx + 1 >= segs.len() {
        return false;
    }
    segs[idx].as_bytes()[off..]
        .iter()
        .all(|&b| b == b'\n' || b == b'\r')
}

/// Consumes any contiguous `\r`/`\n` bytes and crosses any region boundaries encountered along
/// the way. Returns the number of line breaks consumed.
fn consume_boundary_newlines(segs: &[&str], idx: &mut usize, off: &mut usize) -> usize {
    let mut lines = 0;
    loop {
        let bytes = segs[*idx].as_bytes();
        while *off < bytes.len() {
            match bytes[*off] {
                b'\r' => {
                    *off += 1;
                    if bytes.get(*off) == Some(&b'\n') {
                        *off += 1;
                    }
                    lines += 1;
                }
                b'\n' => {
                    *off += 1;
                    lines += 1;
                }
                _ => return lines,
            }
        }
        if *idx + 1 < segs.len() {
            *idx += 1;
            *off = 0;
        } else {
            return lines;
        }
    }
}

fn valid_name(name: &str) -> Option<&str> {
    let name = name.trim();
    if name.is_empty()
        || name.contains('\n')
        || name.contains('\r')
        || name.contains("-->")
        || name.contains("<!--")
    {
        return None;
    }
    Some(name)
}

fn parse_marker_line(content: &str) -> Option<Marker<'_>> {
    let trimmed = content.trim();
    let inner = trimmed.strip_prefix("<!--")?.strip_suffix("-->")?.trim();
    if inner.contains("-->") || inner.contains("<!--") {
        return None;
    }
    if let Some(rest) = inner.strip_prefix(BEGIN_PREFIX) {
        let name = rest.strip_prefix(char::is_whitespace)?.trim();
        let name = valid_name(name)?;
        return Some(Marker {
            kind: MarkerKind::Begin,
            name,
        });
    }
    if let Some(rest) = inner.strip_prefix(END_PREFIX) {
        let name = rest.strip_prefix(char::is_whitespace)?.trim();
        let name = valid_name(name)?;
        return Some(Marker {
            kind: MarkerKind::End,
            name,
        });
    }
    None
}

fn is_malformed_marker_line(content: &str) -> bool {
    let trimmed = content.trim();
    trimmed.starts_with("<!--") && (trimmed.contains(BEGIN_PREFIX) || trimmed.contains(END_PREFIX))
}

fn update_fence(content: &str, fence: &mut Option<(char, usize)>) -> bool {
    let trimmed = content.trim_start_matches(' ');
    if content.len() - trimmed.len() > 3 {
        return false;
    }
    let Some(marker) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(marker, '`' | '~') {
        return false;
    }
    let count = trimmed.chars().take_while(|&c| c == marker).count();
    match *fence {
        Some((open, len))
            if marker == open && count >= len && trimmed[count..].trim().is_empty() =>
        {
            *fence = None;
            true
        }
        None if count >= 3 && (marker == '~' || !trimmed[count..].contains('`')) => {
            *fence = Some((marker, count));
            true
        }
        _ => false,
    }
}

fn render_region(name: &str, body: &str, nl: &str, trailing_nl: bool) -> String {
    let normalized = normalize_body(body, nl);
    let mut out = String::with_capacity(name.len() * 2 + normalized.len() + 48);
    out.push_str("<!-- ");
    out.push_str(BEGIN_PREFIX);
    out.push(' ');
    out.push_str(name);
    out.push_str(" -->");
    out.push_str(nl);
    if !normalized.is_empty() {
        out.push_str(&normalized);
        out.push_str(nl);
    }
    out.push_str("<!-- ");
    out.push_str(END_PREFIX);
    out.push(' ');
    out.push_str(name);
    out.push_str(" -->");
    if trailing_nl {
        out.push_str(nl);
    }
    out
}

fn normalize_body(body: &str, nl: &str) -> String {
    let trimmed = body.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return String::new();
    }
    let lf = trimmed.replace("\r\n", "\n");
    if nl == "\r\n" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

fn insert_region(text: &str, body_start: usize, block: &str, nl: &str) -> String {
    if let Some(pos) = find_related_heading(text, body_start) {
        let (before, after) = text.split_at(pos);
        let mut out = String::with_capacity(text.len() + block.len() + nl.len() * 3);
        out.push_str(before);
        if before.len() > body_start {
            if !before.ends_with('\n') {
                out.push_str(nl);
                out.push_str(nl);
            } else if !ends_with_blank_line(&before[body_start..]) {
                out.push_str(nl);
            }
        }
        out.push_str(block);
        out.push_str(nl);
        out.push_str(after);
        return out;
    }

    let mut out = String::with_capacity(text.len() + block.len() + nl.len() * 2);
    out.push_str(text);
    if text.len() > body_start {
        if !text.ends_with('\n') {
            out.push_str(nl);
            out.push_str(nl);
        } else if !ends_with_blank_line(&text[body_start..]) {
            out.push_str(nl);
        }
    } else if !text.is_empty() && !text.ends_with('\n') {
        out.push_str(nl);
    }
    out.push_str(block);
    out
}

/// Byte offset of the first level-1 or level-2 `Related` heading outside fences and regions.
fn find_related_heading(text: &str, body_start: usize) -> Option<usize> {
    let mut fence: Option<(char, usize)> = None;
    let mut open_region: Option<&str> = None;
    let mut offset = body_start;

    for line in text[body_start..].split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let content = strip_line_ending(line);

        if open_region.is_none() && update_fence(content, &mut fence) {
            continue;
        }
        if open_region.is_none() && fence.is_some() {
            continue;
        }

        match parse_marker_line(content) {
            Some(Marker {
                kind: MarkerKind::Begin,
                name,
            }) => {
                open_region = Some(name);
                continue;
            }
            Some(Marker {
                kind: MarkerKind::End,
                name,
            }) => {
                if open_region == Some(name) {
                    open_region = None;
                }
                continue;
            }
            None => {}
        }

        if open_region.is_some() {
            continue;
        }

        let trimmed = content.trim_start_matches(' ');
        if content.len() - trimmed.len() <= 3 {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=2).contains(&hashes) && trimmed[hashes..].starts_with(char::is_whitespace) {
                let title = trimmed[hashes..].trim().trim_end_matches('#').trim();
                if title == "Related" {
                    return Some(line_start);
                }
            }
        }
    }
    None
}

fn remove_line_span(text: &str, body_start: usize, span: Range<usize>) -> String {
    let mut before = &text[..span.start];
    let mut after = &text[span.end..];

    let before_has_blank = ends_with_blank_line(&before[body_start..]);
    let after_has_blank = starts_with_blank_line(after);

    if after.is_empty() {
        if before_has_blank {
            before = strip_one_trailing_newline(before);
        }
    } else if before.len() == body_start {
        if after_has_blank {
            after = strip_one_leading_newline(after);
        }
    } else if before_has_blank && after_has_blank {
        after = strip_one_leading_newline(after);
    }

    let mut out = String::with_capacity(before.len() + after.len());
    out.push_str(before);
    out.push_str(after);
    out
}

fn detect_newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line)
}

fn ends_with_blank_line(s: &str) -> bool {
    s.ends_with("\n\n") || s.ends_with("\r\n\r\n") || s == "\n" || s == "\r\n"
}

fn starts_with_blank_line(s: &str) -> bool {
    s.starts_with('\n') || s.starts_with("\r\n")
}

fn strip_one_trailing_newline(s: &str) -> &str {
    s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s)
}

fn strip_one_leading_newline(s: &str) -> &str {
    s.strip_prefix("\r\n")
        .or_else(|| s.strip_prefix('\n'))
        .unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_region_inserts_before_related_and_is_idempotent() {
        let note = "\
---
type: file
summary: Handles generated regions.
writer: roomia
---
Handles generated regions.

## What it does
Manages marked blocks.

## Related
- [[vault.rs]]
";
        let once = set_region(note, "defines", "## Defines\n\n- `set_region`\n");
        assert_eq!(
            once,
            "\
---
type: file
summary: Handles generated regions.
writer: roomia
---
Handles generated regions.

## What it does
Manages marked blocks.

<!-- roomia:gen defines -->
## Defines

- `set_region`
<!-- roomia:end defines -->

## Related
- [[vault.rs]]
"
        );
        // Setting the same body again (with or without trailing newline) changes nothing.
        assert_eq!(
            set_region(&once, "defines", "## Defines\n\n- `set_region`\n"),
            once
        );
        assert_eq!(
            set_region(&once, "defines", "## Defines\n\n- `set_region`"),
            once
        );
        assert_eq!(
            get_region(&once, "defines"),
            Some("## Defines\n\n- `set_region`")
        );
        // Removing restores the note byte-for-byte.
        assert_eq!(remove_region(&once, "defines"), note);
        assert_eq!(strip_regions(&once), note);
    }

    #[test]
    fn set_region_appends_when_related_is_absent_and_updates_in_place() {
        let note = "---\nwriter: codex\n---\nProse about a trap.\n";
        let with_first = set_region(note, "sessions", "- [[Job 1 (2026-12-06)]]");
        let expected_first = "\
---
writer: codex
---
Prose about a trap.

<!-- roomia:gen sessions -->
- [[Job 1 (2026-12-06)]]
<!-- roomia:end sessions -->
";
        assert_eq!(with_first, expected_first);
        assert_eq!(
            set_region(&with_first, "sessions", "- [[Job 1 (2026-12-06)]]"),
            with_first
        );

        let updated = set_region(
            &with_first,
            "sessions",
            "- [[Job 2 (2026-12-07)]]\n- [[Job 1 (2026-12-06)]]",
        );
        assert_eq!(
            get_region(&updated, "sessions"),
            Some("- [[Job 2 (2026-12-07)]]\n- [[Job 1 (2026-12-06)]]")
        );
        assert_eq!(remove_region(&updated, "sessions"), note);
        assert_eq!(remove_region(note, "sessions"), note);
    }

    #[test]
    fn multiple_regions_and_empty_body_round_trip() {
        let note = "---\nwriter: roomia\n---\nSummary.\n\n## Related\n- [[a]]\n";
        let a = set_region(note, "defines", "- `foo`");
        let ab = set_region(&a, "imports", "");
        assert_eq!(get_region(&ab, "defines"), Some("- `foo`"));
        assert_eq!(get_region(&ab, "imports"), Some(""));
        assert_eq!(set_region(&ab, "imports", ""), ab);
        assert_eq!(strip_regions(&ab), note);
        assert_eq!(
            remove_region(&remove_region(&ab, "imports"), "defines"),
            note
        );
    }

    #[test]
    fn preserves_crlf_and_ignores_markers_in_fences() {
        let note = "---\r\nwriter: codex\r\n---\r\n```md\r\n<!-- roomia:gen fake -->\r\n## Related\r\n<!-- roomia:end fake -->\r\n```\r\n\r\n## Related\r\n- [[a]]\r\n";
        assert_eq!(get_region(note, "fake"), None);
        assert!(parse_regions(note).damaged.is_empty());

        let updated = set_region(note, "fake", "real content");
        assert_eq!(get_region(&updated, "fake"), Some("real content"));
        assert!(updated.contains("<!-- roomia:gen fake -->\r\nreal content\r\n<!-- roomia:end fake -->\r\n\r\n## Related\r\n"));
        assert_eq!(set_region(&updated, "fake", "real content"), updated);
        assert_eq!(strip_regions(&updated), note);
    }

    #[test]
    fn unclosed_fence_inside_region_does_not_swallow_end_marker() {
        let note = "\
---
writer: roomia
---
<!-- roomia:gen raw -->
```rust
fn truncated() {
<!-- roomia:end raw -->

After.
";
        assert_eq!(get_region(note, "raw"), Some("```rust\nfn truncated() {"));
        assert!(parse_regions(note).damaged.is_empty());
        assert_eq!(strip_regions(note), "---\nwriter: roomia\n---\nAfter.\n");
    }

    #[test]
    fn damaged_markers_are_parsed_tolerantly_and_repaired_without_losing_prose() {
        // 1. Unclosed begin before a valid region.
        let unclosed_then_valid = "\
---
writer: codex
---
<!-- roomia:gen broken -->
Keep this prose!

<!-- roomia:gen good -->
ok
<!-- roomia:end good -->
";
        let parsed = parse_regions(unclosed_then_valid);
        assert_eq!(parsed.regions.len(), 1);
        assert_eq!(parsed.regions[0].name, "good");
        assert_eq!(parsed.damaged.len(), 1);
        assert_eq!(parsed.damaged[0].kind, DamageKind::UnclosedBegin);
        assert_eq!(parsed.damaged[0].name, "broken");
        assert_eq!(get_region(unclosed_then_valid, "broken"), None);
        assert_eq!(get_region(unclosed_then_valid, "good"), Some("ok"));

        // Repairing the unclosed marker preserves the prose below it and becomes idempotent.
        let repaired = set_region(unclosed_then_valid, "broken", "fixed");
        assert!(repaired.contains("Keep this prose!"));
        assert_eq!(get_region(&repaired, "broken"), Some("fixed"));
        assert_eq!(get_region(&repaired, "good"), Some("ok"));
        assert!(parse_regions(&repaired).damaged.is_empty());
        assert_eq!(set_region(&repaired, "broken", "fixed"), repaired);

        // 2. Orphan end marker and reversed markers.
        let reversed = "\
---
writer: codex
---
<!-- roomia:end rev -->
Middle prose.
<!-- roomia:gen rev -->
Trailing prose.
";
        let parsed = parse_regions(reversed);
        assert!(parsed.regions.is_empty());
        assert_eq!(parsed.damaged.len(), 2);
        assert_eq!(parsed.damaged[0].kind, DamageKind::OrphanEnd);
        assert_eq!(parsed.damaged[1].kind, DamageKind::UnclosedBegin);
        let repaired = set_region(reversed, "rev", "body");
        assert!(repaired.contains("Middle prose."));
        assert!(repaired.contains("Trailing prose."));
        assert_eq!(get_region(&repaired, "rev"), Some("body"));
        assert!(parse_regions(&repaired).damaged.is_empty());
        assert_eq!(set_region(&repaired, "rev", "body"), repaired);

        // 3. Mismatched begin/end names.
        let mismatched = "<!-- roomia:gen alpha -->\nprose\n<!-- roomia:end beta -->\n";
        let parsed = parse_regions(mismatched);
        assert!(parsed.regions.is_empty());
        assert_eq!(parsed.damaged.len(), 2);
        assert_eq!(parsed.damaged[0].kind, DamageKind::OrphanEnd);
        assert_eq!(parsed.damaged[0].name, "beta");
        assert_eq!(parsed.damaged[1].kind, DamageKind::UnclosedBegin);
        assert_eq!(parsed.damaged[1].name, "alpha");

        // 4. Duplicate complete regions are collapsed on set_region and removed on remove_region.
        let duplicate = "\
Prose 1.

<!-- roomia:gen dup -->
first
<!-- roomia:end dup -->

Prose 2.

<!-- roomia:gen dup -->
second
<!-- roomia:end dup -->
";
        let parsed = parse_regions(duplicate);
        assert_eq!(parsed.regions.len(), 2);
        assert_eq!(parsed.damaged.len(), 1);
        assert_eq!(parsed.damaged[0].kind, DamageKind::DuplicateRegion);
        assert_eq!(get_region(duplicate, "dup"), Some("first"));

        let cleaned = set_region(duplicate, "dup", "one");
        assert_eq!(parse_regions(&cleaned).regions.len(), 1);
        assert!(parse_regions(&cleaned).damaged.is_empty());
        assert!(cleaned.contains("Prose 1."));
        assert!(cleaned.contains("Prose 2."));
        assert_eq!(set_region(&cleaned, "dup", "one"), cleaned);

        let removed = remove_region(duplicate, "dup");
        assert_eq!(removed, "Prose 1.\n\nProse 2.\n");

        // 5. Malformed marker lines are flagged without hiding later valid regions.
        let malformed = "\
<!-- roomia:gen unclosed_comment
<!-- roomia:gen -->
<!-- roomia:gen ok -->
valid
<!-- roomia:end ok -->
";
        let parsed = parse_regions(malformed);
        assert_eq!(parsed.regions.len(), 1);
        assert_eq!(parsed.regions[0].name, "ok");
        assert_eq!(parsed.damaged.len(), 2);
        assert!(
            parsed
                .damaged
                .iter()
                .all(|d| d.kind == DamageKind::Malformed)
        );
    }

    #[test]
    fn hand_edits_survive_later_generations_without_front_matter_or_an_end_marker() {
        // No front matter, and prose edited by hand on both sides of the region.
        let first = set_region("Summary.\n\n## Related\n- [[a]]\n", "sessions", "- old");
        let edited = first
            .replace("Summary.", "My summary.")
            .replace("- [[a]]", "- [[mine]]")
            + "My last line.";
        assert_eq!(
            set_region(&edited, "sessions", "- new"),
            edited.replace("- old", "- new")
        );

        // A write cut off inside the end marker: what is left of the old region stays.
        let cut = "Mine above.\n<!-- roomia:gen sessions -->\n- old\n<!-- roomia:end sess";
        let repaired = set_region(cut, "sessions", "- new");
        assert_eq!(
            repaired,
            "Mine above.\n<!-- roomia:gen sessions -->\n- new\n<!-- roomia:end sessions -->\n\
             - old\n<!-- roomia:end sess"
        );
        assert_eq!(
            set_region(&repaired, "sessions", "- newer"),
            repaired.replace("- new\n", "- newer\n")
        );
    }

    #[test]
    fn region_only_edit_detection_accepts_regions_and_rejects_prose_changes() {
        let base = "---\nwriter: codex\n---\nProse.\n## Related\n- [[a]]\n";
        let inserted = set_region(base, "sessions", "- [[Job 1]]");
        let updated = set_region(&inserted, "sessions", "- [[Job 2]]\n- [[Job 1]]");
        assert!(is_region_only_edit(base, &inserted));
        assert!(is_region_only_edit(&inserted, &updated));
        assert!(is_region_only_edit(&updated, base));

        // No trailing newline at EOF + region insertion.
        let no_eof_nl = "---\nwriter: codex\n---\nProse.";
        let with_reg = set_region(no_eof_nl, "sessions", "- [[Job 1]]");
        assert!(is_region_only_edit(no_eof_nl, &with_reg));

        // Prose change outside region is rejected.
        let prose_edit = inserted.replace("Prose.", "Changed prose.");
        assert!(!is_region_only_edit(&inserted, &prose_edit));

        // Frontmatter change is rejected.
        let front_edit = inserted.replace("writer: codex", "writer: roomia");
        assert!(!is_region_only_edit(&inserted, &front_edit));

        // Damaged unclosed marker trying to mask prose edit is rejected.
        let disguised =
            "---\nwriter: codex\n---\n<!-- roomia:gen x -->\nChanged prose.\n## Related\n- [[a]]\n";
        assert!(!is_region_only_edit(base, disguised));

        // Merging two lines when removing a region is rejected.
        let two_lines = "A\n<!-- roomia:gen x -->\n1\n<!-- roomia:end x -->\nB\n";
        assert!(!is_region_only_edit(two_lines, "AB\n"));

        // Blank-line edit far from any region is rejected.
        let spaced = "A.\n\nB.\n\n<!-- roomia:gen x -->\n1\n<!-- roomia:end x -->\n";
        let collapsed = "A.\nB.\n\n<!-- roomia:gen x -->\n1\n<!-- roomia:end x -->\n";
        assert!(!is_region_only_edit(spaced, collapsed));
    }
}
