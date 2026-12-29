use super::*;

// ---------------------------------------------------------------------------
// Span, line-index and signature helpers
// ---------------------------------------------------------------------------

pub(super) struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    pub(super) fn new(source: &str) -> Self {
        let mut starts = vec![0];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                starts.push(idx + 1);
            }
        }
        Self { starts }
    }

    fn byte_offset(&self, source: &str, lc: proc_macro2::LineColumn) -> Option<usize> {
        let line_idx = lc.line.checked_sub(1)?;
        let line_start = *self.starts.get(line_idx)?;
        let line_end = self
            .starts
            .get(line_idx + 1)
            .copied()
            .unwrap_or(source.len());
        let line = &source[line_start..line_end];
        let mut chars = line.char_indices();
        for _ in 0..lc.column {
            chars.next()?;
        }
        let col_bytes = chars.next().map_or(line.len(), |(idx, _)| idx);
        Some(line_start + col_bytes)
    }

    fn span_range(&self, source: &str, span: proc_macro2::Span) -> Option<std::ops::Range<usize>> {
        let start = self.byte_offset(source, span.start())?;
        let end = self.byte_offset(source, span.end())?;
        (start <= end && end <= source.len()).then_some(start..end)
    }
}

pub(super) fn span_lines(span: proc_macro2::Span, _index: &LineIndex) -> (usize, usize) {
    let start = span.start().line.max(1);
    let end = span.end().line.max(start);
    (start, end)
}

pub(super) fn slice_before_block(
    source: &str,
    index: &LineIndex,
    vis: proc_macro2::Span,
    kw: proc_macro2::Span,
    open_brace: proc_macro2::Span,
    fallback: &str,
) -> String {
    let start = index
        .span_range(source, vis)
        .filter(|r| !r.is_empty())
        .map(|r| r.start)
        .or_else(|| index.span_range(source, kw).map(|r| r.start));
    let end = index.span_range(source, open_brace).map(|r| r.start);
    if let (Some(start), Some(end)) = (start, end)
        && start < end
    {
        let collapsed = collapse_ws(&source[start..end]);
        if !collapsed.is_empty() {
            return collapsed;
        }
    }
    fallback.to_owned()
}

pub(super) fn slice_signature(
    source: &str,
    index: &LineIndex,
    span: proc_macro2::Span,
    fallback: &str,
) -> String {
    if let Some(range) = index.span_range(source, span)
        && range.start < range.end
    {
        let raw = &source[range];
        let trimmed = strip_leading_attrs_and_docs(raw);
        let head = trimmed.split('{').next().unwrap_or(trimmed);
        let head = head.trim_end_matches(';').trim();
        let collapsed = collapse_ws(head);
        if !collapsed.is_empty() {
            return collapsed;
        }
    }
    fallback.trim().to_owned()
}

fn strip_leading_attrs_and_docs(raw: &str) -> &str {
    let mut rest = raw;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("///") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(after) = rest.strip_prefix("//") {
            rest = after.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, tail)| tail);
        } else if rest.starts_with("#[") {
            if let Some(close) = find_matching_bracket(rest) {
                rest = &rest[close + 1..];
            } else {
                break;
            }
        } else {
            break;
        }
    }
    rest
}

fn find_matching_bracket(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for (idx, ch) in text.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

pub(super) fn compact_type_name(
    source: &str,
    index: &LineIndex,
    span: proc_macro2::Span,
) -> String {
    if let Some(range) = index.span_range(source, span)
        && range.start < range.end
    {
        return collapse_ws(&source[range]);
    }
    "Self".to_owned()
}

pub(super) fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn is_public_vis(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

pub(super) fn format_vis(vis: &Visibility) -> String {
    match vis {
        Visibility::Public(_) => "pub".to_owned(),
        Visibility::Restricted(r) => {
            let path: Vec<String> = r
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let inner = path.join("::");
            if r.in_token.is_some() {
                format!("pub(in {inner})")
            } else {
                format!("pub({inner})")
            }
        }
        Visibility::Inherited => String::new(),
    }
}

pub(super) fn format_with_vis(vis: &str, body: &str) -> String {
    if vis.is_empty() {
        body.to_owned()
    } else {
        format!("{vis} {body}")
    }
}

pub(super) fn qualify_name(prefix: &[String], name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{}::{name}", prefix.join("::"))
    }
}

/// Extracts the first non-empty line of outer `///` or `#[doc = "..."]` attributes.
pub(super) fn extract_outer_doc(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(lit), ..
            }) = &nv.value
        {
            for line in lit.value().lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}
