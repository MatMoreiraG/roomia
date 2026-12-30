//! Pure resolution of task ids and room-relative file references found in chat messages
//! (`state::chat`, `state::chat_format`) into validated navigation targets.
//!
//! No GPUI rendering or filesystem I/O happens here: visual integration lands in a later job.
//! Absolute paths, home-relative paths, URLs and paths containing `..` never resolve and stay
//! plain text; unknown task ids also stay plain text.

#![allow(dead_code)] // Pure link resolution for chat messages (plan row C07); visual integration lands later.

use std::{collections::HashSet, ops::Range};

use roomia_core::chat::{ChatItem, ChatKind};

use crate::state::{
    chat::{AuthoredItem, MASK},
    chat_format::{self, ChatSpan, SpanKind},
};

/// A validated, room-relative navigation target resolved from chat text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// A known task / job id belonging to the current room.
    Task { id: String },
    /// A validated, normalized room-relative file path (forward-slash separated, no leading `/`
    /// or `./`, no `..` segments), with optional 1-based line and column.
    File {
        path: String,
        line: Option<u32>,
        col: Option<u32>,
    },
}

/// One contiguous piece of a span's display text, either plain text or a resolved link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSegment {
    /// Byte range of this segment in the original message input.
    pub range: Range<usize>,
    /// Exact display text for this segment.
    pub text: String,
    /// Resolved navigation target, or `None` when the text stays plain.
    pub target: Option<LinkTarget>,
}

/// A [`ChatSpan`] whose display text has been partitioned into plain and linked segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedSpan {
    /// The original formatted span from `state::chat_format`.
    pub span: ChatSpan,
    /// Contiguous segments whose `text` fields concatenate to `span.display_text()`.
    pub segments: Vec<LinkSegment>,
}

impl LinkedSpan {
    /// Iterates over the resolved links inside this span.
    pub fn links(&self) -> impl Iterator<Item = (&LinkSegment, &LinkTarget)> {
        self.segments
            .iter()
            .filter_map(|seg| seg.target.as_ref().map(|target| (seg, target)))
    }
}

/// Known room state used to validate candidate links purely in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkContext {
    task_ids: HashSet<String>,
    workspace_files: Option<HashSet<String>>,
}

impl LinkContext {
    /// Builds a context that resolves only known `task_ids` and room-relative files present in
    /// `workspace_files`. Invalid or escaping entries in `workspace_files` are ignored.
    pub fn new<T, F>(task_ids: T, workspace_files: F) -> Self
    where
        T: IntoIterator,
        T::Item: Into<String>,
        F: IntoIterator,
        F::Item: AsRef<str>,
    {
        let tasks = task_ids
            .into_iter()
            .map(Into::into)
            .filter(|id| !id.is_empty())
            .collect();
        let files = workspace_files
            .into_iter()
            .filter_map(|path| normalize_room_relative_path(path.as_ref()))
            .collect();
        Self {
            task_ids: tasks,
            workspace_files: Some(files),
        }
    }

    /// Builds a context with known `task_ids` and lexical-only validation for room-relative file
    /// references (when a workspace file index is not yet available).
    pub fn with_tasks<T>(task_ids: T) -> Self
    where
        T: IntoIterator,
        T::Item: Into<String>,
    {
        Self {
            task_ids: task_ids
                .into_iter()
                .map(Into::into)
                .filter(|id| !id.is_empty())
                .collect(),
            workspace_files: None,
        }
    }

    pub fn has_task(&self, id: &str) -> bool {
        self.task_ids.contains(id)
    }

    pub fn has_file(&self, normalized_path: &str) -> bool {
        self.workspace_files
            .as_ref()
            .is_none_or(|files| files.contains(normalized_path))
    }
}

/// Parses `input` with `state::chat_format` and resolves task ids and room-relative file
/// references into [`LinkedSpan`]s.
///
/// Masked chat content ([`MASK`]) never resolves links.
pub fn resolve_message(input: &str, ctx: &LinkContext) -> Vec<LinkedSpan> {
    let spans = chat_format::parse(input);
    if input == MASK {
        return spans.into_iter().map(plain_linked_span).collect();
    }
    resolve_spans(&spans, ctx)
}

/// Resolves task ids and file references across pre-parsed [`ChatSpan`]s.
///
/// Links are resolved inside prose, strong, emphasis and inline code spans; fenced code blocks
/// and line-start syntax markers stay plain text.
pub fn resolve_spans(spans: &[ChatSpan], ctx: &LinkContext) -> Vec<LinkedSpan> {
    spans
        .iter()
        .map(|span| match &span.kind {
            SpanKind::Prose
            | SpanKind::Strong { .. }
            | SpanKind::Emphasis { .. }
            | SpanKind::InlineCode { .. } => {
                let display = span.display_text();
                let base_offset = span.range.start + display_offset(span);
                let segments = scan_text(display, base_offset, ctx);
                LinkedSpan {
                    span: span.clone(),
                    segments,
                }
            }
            SpanKind::FencedCode { .. }
            | SpanKind::HeadingMarker { .. }
            | SpanKind::ListMarker
            | SpanKind::QuoteMarker => plain_linked_span(span.clone()),
        })
        .collect()
}

/// Resolves links inside a [`ChatItem`] from `state::chat`.
///
/// Message bodies are parsed through `state::chat_format`; a [`ChatKind::FileChange`] validates
/// its path as a single room-relative file reference. Masked items stay plain text.
pub fn resolve_chat_item(item: &ChatItem, ctx: &LinkContext) -> Vec<LinkedSpan> {
    match &item.kind {
        ChatKind::AgentMessage { text, .. } | ChatKind::LeaderMessage { text } => {
            resolve_message(text, ctx)
        }
        ChatKind::FileChange { path, .. } => {
            let span = ChatSpan {
                range: 0..path.len(),
                raw: path.clone(),
                kind: SpanKind::Prose,
            };
            if path.is_empty() {
                return vec![LinkedSpan {
                    span,
                    segments: Vec::new(),
                }];
            }
            let target = if path == MASK {
                None
            } else {
                resolve_file_ref(path, ctx)
            };
            vec![LinkedSpan {
                span,
                segments: vec![LinkSegment {
                    range: 0..path.len(),
                    text: path.clone(),
                    target,
                }],
            }]
        }
        ChatKind::Thinking | ChatKind::Command { .. } | ChatKind::Usage { .. } => Vec::new(),
    }
}

/// Resolves links inside an [`AuthoredItem`] from `state::chat`.
pub fn resolve_authored_item(item: &AuthoredItem, ctx: &LinkContext) -> Vec<LinkedSpan> {
    match item {
        AuthoredItem::Item(chat_item) => resolve_chat_item(chat_item, ctx),
        AuthoredItem::Additions { .. } => Vec::new(),
    }
}

/// Resolves a single token as a known task id (accepting an optional leading `#`).
/// Unknown ids return `None`.
pub fn resolve_task_id(raw: &str, ctx: &LinkContext) -> Option<LinkTarget> {
    if raw.is_empty() {
        return None;
    }
    if ctx.task_ids.contains(raw) {
        return Some(LinkTarget::Task { id: raw.to_owned() });
    }
    let stripped = raw.strip_prefix('#')?;
    if !stripped.is_empty() && ctx.task_ids.contains(stripped) {
        return Some(LinkTarget::Task {
            id: stripped.to_owned(),
        });
    }
    None
}

/// Resolves a single token as a validated, room-relative file reference with optional `:line`,
/// `:line:col`, `:line-end` or `#Lline` / `#Lline-Lend` suffix.
pub fn resolve_file_ref(raw: &str, ctx: &LinkContext) -> Option<LinkTarget> {
    let (path_part, line, col) = split_location_suffix(raw);
    let normalized = normalize_room_relative_path(path_part)?;
    match &ctx.workspace_files {
        Some(files) => {
            if !files.contains(&normalized) {
                return None;
            }
        }
        None => {
            if !looks_like_file_path(&normalized) {
                return None;
            }
        }
    }
    Some(LinkTarget::File {
        path: normalized,
        line,
        col,
    })
}

/// Validates and normalizes `raw` as a room-relative file path.
///
/// Rejects:
/// - empty paths, whitespace, control characters and invalid path characters (`:`, `\`, etc.)
/// - URLs (`scheme://...`)
/// - Unix absolute paths (`/foo`), Windows root/UNC paths (`\foo`, `\\server\share`) and Windows
///   drive prefixes (`C:/foo`, `C:\foo`, `C:foo`)
/// - home-relative paths (`~`, `~/foo`, `~user/foo`)
/// - any `..` segment (including interior `a/../b`, matching `open_external::resolve_in`)
/// - trailing slashes or trailing `/.`
pub fn normalize_room_relative_path(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains("://") {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' || bytes[0] == b'~' {
        return None;
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    if raw.ends_with('/') || raw.ends_with("/.") || raw == "." {
        return None;
    }
    if raw.chars().any(is_forbidden_path_char) {
        return None;
    }

    let mut segments = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | ".." => return None,
            "." => {}
            normal => segments.push(normal),
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

fn is_forbidden_path_char(ch: char) -> bool {
    ch.is_control()
        || ch.is_whitespace()
        || matches!(
            ch,
            '\\' | ':' | '*' | '?' | '"' | '\'' | '<' | '>' | '|' | '`'
        )
}

fn looks_like_file_path(normalized: &str) -> bool {
    if normalized.contains('/') {
        return normalized
            .split('/')
            .all(|seg| seg.chars().any(|ch| ch.is_ascii_alphanumeric()));
    }
    if normalized.contains('@') {
        return false;
    }
    let Some((stem, ext)) = normalized.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || !stem.chars().any(|ch| ch.is_ascii_alphabetic()) {
        return false;
    }
    if ext.is_empty() || ext.len() > 10 {
        return false;
    }
    let ext_ok = ext.as_bytes()[0].is_ascii_alphabetic()
        && ext.chars().all(|ch| ch.is_ascii_alphanumeric())
        && (ext.len() >= 2 || matches!(ext, "c" | "h" | "m" | "r" | "R" | "s" | "S"));
    ext_ok
}

fn split_location_suffix(raw: &str) -> (&str, Option<u32>, Option<u32>) {
    if let Some((path, frag)) = raw.rsplit_once('#')
        && !path.is_empty()
        && let Some(line) = parse_line_anchor(frag)
    {
        return (path, Some(line), None);
    }

    if let Some((before_last, last)) = raw.rsplit_once(':')
        && !before_last.is_empty()
    {
        if let Some(last_num) = parse_positive_u32(last) {
            if let Some((path, prev)) = before_last.rsplit_once(':')
                && !path.is_empty()
                && let Some(line) = parse_positive_u32(prev)
            {
                return (path, Some(line), Some(last_num));
            }
            return (before_last, Some(last_num), None);
        }
        if let Some((start, end)) = last.split_once('-')
            && let (Some(line), Some(_)) = (parse_positive_u32(start), parse_positive_u32(end))
        {
            return (before_last, Some(line), None);
        }
    }

    (raw, None, None)
}

fn parse_line_anchor(frag: &str) -> Option<u32> {
    let rest = frag.strip_prefix('L')?;
    if let Some((start, end)) = rest.split_once('-') {
        let line = parse_positive_u32(start)?;
        let end_digits = end.strip_prefix('L').unwrap_or(end);
        let _ = parse_positive_u32(end_digits)?;
        Some(line)
    } else {
        parse_positive_u32(rest)
    }
}

fn parse_positive_u32(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u32>().ok().filter(|&n| n >= 1)
}

fn display_offset(span: &ChatSpan) -> usize {
    match &span.kind {
        SpanKind::Prose
        | SpanKind::HeadingMarker { .. }
        | SpanKind::ListMarker
        | SpanKind::QuoteMarker => 0,
        SpanKind::Strong { inner }
        | SpanKind::Emphasis { inner }
        | SpanKind::InlineCode { inner } => inner.start,
        SpanKind::FencedCode { body, .. } => body.start,
    }
}

fn plain_linked_span(span: ChatSpan) -> LinkedSpan {
    let display = span.display_text();
    let segments = if display.is_empty() {
        Vec::new()
    } else {
        let start = span.range.start + display_offset(&span);
        vec![LinkSegment {
            range: start..start + display.len(),
            text: display.to_owned(),
            target: None,
        }]
    };
    LinkedSpan { span, segments }
}

fn is_token_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | ',' | ';'
        )
}

/// Trims trailing sentence punctuation from a token slice without stripping `..` or `/.`.
fn trim_trailing_punctuation(token: &str) -> &str {
    let mut end = token.len();
    while end > 0 {
        let slice = &token[..end];
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        let strip = match last {
            '!' | '?' => true,
            '.' => {
                let prev = slice[..end - 1].chars().next_back();
                !matches!(prev, None | Some('.') | Some('/'))
            }
            ':' => {
                let before = &slice[..end - 1];
                // Keep Windows drive prefixes like `C:` intact so they are rejected as paths.
                !(before.len() == 1 && before.as_bytes()[0].is_ascii_alphabetic())
            }
            _ => false,
        };
        if strip {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    &token[..end]
}

fn resolve_token(token: &str, ctx: &LinkContext) -> Option<LinkTarget> {
    if let Some(target) = resolve_task_id(token, ctx) {
        return Some(target);
    }
    resolve_file_ref(token, ctx)
}

fn scan_text(text: &str, base_offset: usize, ctx: &LinkContext) -> Vec<LinkSegment> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut segments: Vec<LinkSegment> = Vec::new();
    let mut cursor = 0;

    while cursor < text.len() {
        // Consume delimiter run.
        let delim_start = cursor;
        while cursor < text.len() {
            let ch = text[cursor..].chars().next().expect("cursor < text.len()");
            if is_token_delimiter(ch) {
                cursor += ch.len_utf8();
            } else {
                break;
            }
        }
        if cursor > delim_start {
            push_plain(&mut segments, text, delim_start..cursor, base_offset);
        }
        if cursor >= text.len() {
            break;
        }

        // Consume non-delimiter token run.
        let tok_start = cursor;
        while cursor < text.len() {
            let ch = text[cursor..].chars().next().expect("cursor < text.len()");
            if is_token_delimiter(ch) {
                break;
            }
            cursor += ch.len_utf8();
        }
        let raw_token = &text[tok_start..cursor];
        let trimmed = trim_trailing_punctuation(raw_token);
        let tok_end = tok_start + trimmed.len();

        if !trimmed.is_empty()
            && let Some(target) = resolve_token(trimmed, ctx)
        {
            segments.push(LinkSegment {
                range: (base_offset + tok_start)..(base_offset + tok_end),
                text: trimmed.to_owned(),
                target: Some(target),
            });
            if tok_end < cursor {
                push_plain(&mut segments, text, tok_end..cursor, base_offset);
            }
        } else {
            push_plain(&mut segments, text, tok_start..cursor, base_offset);
        }
    }

    segments
}

fn push_plain(
    segments: &mut Vec<LinkSegment>,
    text: &str,
    local_range: Range<usize>,
    base_offset: usize,
) {
    if local_range.is_empty() {
        return;
    }
    let abs_start = base_offset + local_range.start;
    let abs_end = base_offset + local_range.end;
    if let Some(last) = segments.last_mut()
        && last.target.is_none()
        && last.range.end == abs_start
    {
        last.range.end = abs_end;
        last.text.push_str(&text[local_range]);
        return;
    }
    segments.push(LinkSegment {
        range: abs_start..abs_end,
        text: text[local_range].to_owned(),
        target: None,
    });
}

#[cfg(test)]
mod tests {
    use roomia_core::chat::{ChatItem, ChatKind, FileOp};

    use super::*;

    fn collect_links(linked: &[LinkedSpan]) -> Vec<(&str, &LinkTarget)> {
        linked
            .iter()
            .flat_map(LinkedSpan::links)
            .map(|(seg, target)| (seg.text.as_str(), target))
            .collect()
    }

    fn assert_display_roundtrip(input: &str, linked: &[LinkedSpan]) {
        for item in linked {
            let joined: String = item.segments.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(joined, item.span.display_text());
            for seg in &item.segments {
                assert_eq!(&input[seg.range.clone()], seg.text);
            }
            for pair in item.segments.windows(2) {
                assert_eq!(pair[0].range.end, pair[1].range.start);
                assert!(
                    !(pair[0].target.is_none() && pair[1].target.is_none()),
                    "adjacent plain segments were not merged: {:?}",
                    item.segments
                );
            }
        }
    }

    #[test]
    fn resolves_known_task_ids_and_keeps_unknown_ids_plain() {
        let ctx = LinkContext::with_tasks(["vc6dn", "C07"]);
        let input = "Job vc6dn (#vc6dn) implements C07; unknown zzzzz and #nope stay plain.";
        let linked = resolve_message(input, &ctx);
        assert_display_roundtrip(input, &linked);

        let links = collect_links(&linked);
        assert_eq!(
            links,
            vec![
                ("vc6dn", &LinkTarget::Task { id: "vc6dn".into() }),
                ("#vc6dn", &LinkTarget::Task { id: "vc6dn".into() }),
                ("C07", &LinkTarget::Task { id: "C07".into() }),
            ]
        );
    }

    #[test]
    fn resolves_room_relative_file_refs_with_lines_and_columns() {
        let ctx = LinkContext::new(
            ["vc6dn"],
            [
                "app/roomia-app/src/state/chat_format.rs",
                "app/roomia-app/src/views/widgets/chat_links.rs",
                "README.md",
                "Makefile",
            ],
        );
        let input = concat!(
            "Check ./app/roomia-app/src/state/chat_format.rs:13, ",
            "`app/roomia-app/src/views/widgets/chat_links.rs:42:7`, ",
            "README.md#L5-L12, Makefile and missing.rs."
        );
        let linked = resolve_message(input, &ctx);
        assert_display_roundtrip(input, &linked);

        let links = collect_links(&linked);
        assert_eq!(
            links,
            vec![
                (
                    "./app/roomia-app/src/state/chat_format.rs:13",
                    &LinkTarget::File {
                        path: "app/roomia-app/src/state/chat_format.rs".into(),
                        line: Some(13),
                        col: None,
                    }
                ),
                (
                    "app/roomia-app/src/views/widgets/chat_links.rs:42:7",
                    &LinkTarget::File {
                        path: "app/roomia-app/src/views/widgets/chat_links.rs".into(),
                        line: Some(42),
                        col: Some(7),
                    }
                ),
                (
                    "README.md#L5-L12",
                    &LinkTarget::File {
                        path: "README.md".into(),
                        line: Some(5),
                        col: None,
                    }
                ),
                (
                    "Makefile",
                    &LinkTarget::File {
                        path: "Makefile".into(),
                        line: None,
                        col: None,
                    }
                ),
            ]
        );
    }

    #[test]
    fn rejects_absolute_escaping_home_windows_and_url_paths() {
        let ctx = LinkContext::with_tasks(["vc6dn"]);
        let input = concat!(
            "Never follow /etc/passwd, /home/mat/a.rs:10, ",
            "../secret.rs, ./../secret.rs, a/../../secret.rs, a/../b.rs, ",
            "~/notes.md, ~root/.bashrc, ",
            r"C:\Windows\win.ini, C:/Users/me/a.rs, \\server\share\a.rs, \root\a.rs, ",
            "https://example.com/src/main.rs, file:///etc/passwd, ",
            "or versions 1.2.3 and e.g. or user@example.com."
        );
        let linked = resolve_message(input, &ctx);
        assert_display_roundtrip(input, &linked);
        assert!(collect_links(&linked).is_empty(), "{linked:?}");
    }

    #[test]
    fn ignores_fenced_code_blocks_but_resolves_inline_code_and_styled_spans() {
        let ctx = LinkContext::new(["vc6dn"], ["src/main.rs"]);
        let input = "See **src/main.rs:9** and `vc6dn`.\n```rust\n// src/main.rs vc6dn\n```\n";
        let linked = resolve_message(input, &ctx);
        assert_display_roundtrip(input, &linked);

        let links = collect_links(&linked);
        assert_eq!(
            links,
            vec![
                (
                    "src/main.rs:9",
                    &LinkTarget::File {
                        path: "src/main.rs".into(),
                        line: Some(9),
                        col: None,
                    }
                ),
                ("vc6dn", &LinkTarget::Task { id: "vc6dn".into() }),
            ]
        );
    }

    #[test]
    fn masked_messages_and_file_changes_stay_plain_text() {
        let ctx = LinkContext::new([MASK, "vc6dn"], [MASK, "src/main.rs"]);
        let masked_msg = ChatItem {
            job_id: "vc6dn".into(),
            offset: 0,
            event_id: None,
            kind: ChatKind::AgentMessage {
                text: MASK.into(),
                final_: true,
            },
        };
        assert!(collect_links(&resolve_chat_item(&masked_msg, &ctx)).is_empty());

        let masked_file = ChatItem {
            job_id: "vc6dn".into(),
            offset: 1,
            event_id: None,
            kind: ChatKind::FileChange {
                path: MASK.into(),
                op: FileOp::Modify,
                additions: Some(1),
                deletions: Some(0),
            },
        };
        assert!(collect_links(&resolve_chat_item(&masked_file, &ctx)).is_empty());

        let valid_file = ChatItem {
            job_id: "vc6dn".into(),
            offset: 2,
            event_id: None,
            kind: ChatKind::FileChange {
                path: "./src/main.rs".into(),
                op: FileOp::Modify,
                additions: Some(1),
                deletions: Some(0),
            },
        };
        let resolved = resolve_chat_item(&valid_file, &ctx);
        assert_eq!(
            collect_links(&resolved),
            vec![(
                "./src/main.rs",
                &LinkTarget::File {
                    path: "src/main.rs".into(),
                    line: None,
                    col: None,
                }
            )]
        );

        let escaping_file = ChatItem {
            job_id: "vc6dn".into(),
            offset: 3,
            event_id: None,
            kind: ChatKind::FileChange {
                path: "../outside.rs".into(),
                op: FileOp::Modify,
                additions: None,
                deletions: None,
            },
        };
        assert!(collect_links(&resolve_chat_item(&escaping_file, &ctx)).is_empty());
    }

    #[test]
    fn context_ignores_unsafe_workspace_entries_and_resolves_lexical_paths() {
        let ctx = LinkContext::new(
            Vec::<String>::new(),
            ["/etc/passwd", "../escape.rs", "./src/lib.rs"],
        );
        assert_eq!(resolve_file_ref("/etc/passwd", &ctx), None);
        assert_eq!(resolve_file_ref("../escape.rs", &ctx), None);
        assert_eq!(
            resolve_file_ref("src/lib.rs:20-30", &ctx),
            Some(LinkTarget::File {
                path: "src/lib.rs".into(),
                line: Some(20),
                col: None,
            })
        );

        let lexical = LinkContext::with_tasks(Vec::<String>::new());
        assert_eq!(
            resolve_file_ref("crates/roomia-core/src/jobs.rs:148", &lexical),
            Some(LinkTarget::File {
                path: "crates/roomia-core/src/jobs.rs".into(),
                line: Some(148),
                col: None,
            })
        );
        assert_eq!(resolve_file_ref("src/lib.rs:0", &lexical), None);
    }
}
