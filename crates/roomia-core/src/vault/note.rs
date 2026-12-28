//! Notes: markdown with an optional frontmatter block of flat `key: value` lines.
//!
//! The frontmatter is the small part of YAML a note needs: one `key: value` per line, values
//! plain or quoted, lists written `[a, b]` (or as `- item` lines under an empty key) and `#`
//! comments. Nested maps and multi-line strings are not read. Keys roomia does not know are kept,
//! so a note survives being read and written again.

use std::{fmt::Write as _, ops::Range};

use super::schema::Kind;

/// The longest summary a note may carry, in characters.
pub const SUMMARY_CHARS: usize = 120;
/// The most `keys` a note may carry.
pub const MAX_KEYS: usize = 3;

/// A frontmatter value: one scalar or a flat list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    List(Vec<String>),
}

/// The frontmatter fields, in file order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frontmatter {
    fields: Vec<(String, Value)>,
}

impl Frontmatter {
    /// Reads the lines between the `---` fences. Lines it cannot read are skipped.
    pub fn parse(block: &str) -> Self {
        let mut front = Self::default();
        let mut open_list = false;
        for line in block.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if open_list && let Some(item) = list_item(trimmed) {
                let item = unquote(strip_comment(item));
                match front.fields.last_mut() {
                    Some((_, Value::List(items))) => items.push(item),
                    Some((_, value)) => *value = Value::List(vec![item]),
                    None => {}
                }
                continue;
            }
            open_list = false;
            if line.starts_with(char::is_whitespace) {
                continue;
            }
            let Some((key, value)) = trimmed.split_once(':') else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() || key.contains(char::is_whitespace) {
                continue;
            }
            let value = strip_comment(value.trim());
            let value = if value.is_empty() {
                open_list = true;
                Value::Text(String::new())
            } else if let Some(inner) = value
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                Value::List(split_list(inner))
            } else {
                Value::Text(unquote(value))
            };
            front.set(key, value);
        }
        front
    }

    /// The lines of the block, without the fences.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (key, value) in &self.fields {
            let value = match value {
                Value::Text(text) => quote(text, false),
                Value::List(items) => format!(
                    "[{}]",
                    items
                        .iter()
                        .map(|item| quote(item, true))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            let _ = writeln!(out, "{key}: {value}");
        }
        out
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields
            .iter()
            .find(|field| field.0 == key)
            .map(|field| &field.1)
    }

    /// A non-empty scalar field.
    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Text(text) if !text.is_empty() => Some(text.as_str()),
            _ => None,
        }
    }

    /// A list field; a single scalar reads as a list of one.
    pub fn list(&self, key: &str) -> Vec<&str> {
        match self.get(key) {
            Some(Value::List(items)) => items.iter().map(String::as_str).collect(),
            Some(Value::Text(text)) if !text.is_empty() => vec![text.as_str()],
            _ => Vec::new(),
        }
    }

    /// Replaces the field in place, or adds it at the end.
    pub fn set(&mut self, key: &str, value: Value) {
        match self.fields.iter_mut().find(|field| field.0 == key) {
            Some(field) => field.1 = value,
            None => self.fields.push((key.to_owned(), value)),
        }
    }

    pub fn remove(&mut self, key: &str) {
        self.fields.retain(|field| field.0 != key);
    }
}

/// The type names an agent or the leader can file a note under, and where each one goes.
///
/// The first five are the old types: they keep their old folders and summary slugs until
/// `roomia vault migrate` moves them, but read as the new kinds ([`NoteType::kind`]). The others
/// are the hand-filed new kinds; they go to their kind's folder under a name from
/// [`super::schema::title_for`]. `tool` parses as [`NoteType::Command`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteType {
    How,
    Trap,
    Decision,
    Rule,
    Issue,
    Problem,
    Concept,
    Command,
    Setting,
    Screen,
    Program,
}

impl NoteType {
    pub const ALL: [Self; 11] = [
        Self::How,
        Self::Trap,
        Self::Decision,
        Self::Rule,
        Self::Issue,
        Self::Problem,
        Self::Concept,
        Self::Command,
        Self::Setting,
        Self::Screen,
        Self::Program,
    ];

    /// A type name; `tool` is the old name of `command`.
    pub fn parse(name: &str) -> Option<Self> {
        if name == "tool" {
            return Some(Self::Command);
        }
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::How => "how",
            Self::Trap => "trap",
            Self::Decision => "decision",
            Self::Rule => "rule",
            Self::Issue => "issue",
            other => other.kind().name(),
        }
    }

    /// The kind a note of this type is, old names mapped as [`super::schema::legacy`] says.
    pub fn kind(self) -> Kind {
        match self {
            Self::How => Kind::Concept,
            Self::Trap | Self::Issue | Self::Problem => Kind::Problem,
            Self::Decision | Self::Rule => Kind::Decision,
            Self::Concept => Kind::Concept,
            Self::Command => Kind::Command,
            Self::Setting => Kind::Setting,
            Self::Screen => Kind::Screen,
            Self::Program => Kind::Program,
        }
    }

    /// An old type, filed in its old folder under a slug of its summary.
    pub fn is_legacy(self) -> bool {
        matches!(
            self,
            Self::How | Self::Trap | Self::Decision | Self::Rule | Self::Issue
        )
    }

    /// The vault folder a note of this type is filed in.
    pub fn folder(self) -> &'static str {
        match self {
            Self::How | Self::Trap => "knowledge",
            Self::Decision | Self::Rule => "decisions",
            Self::Issue => "open",
            other => other.kind().folder(),
        }
    }

    /// The status a new note gets when it does not set one: decisions wait for the leader and
    /// wiki notes start as stubs.
    pub fn initial_status(self) -> &'static str {
        match self {
            Self::How | Self::Trap => "active",
            Self::Decision | Self::Rule => "proposed",
            Self::Issue => "open",
            other => other.kind().initial_status().unwrap_or("active"),
        }
    }
}

/// A markdown note. `frontmatter` is `None` when the file does not start with a `---` block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Note {
    pub frontmatter: Option<Frontmatter>,
    pub body: String,
}

impl Note {
    pub fn parse(text: &str) -> Self {
        if let Some((block, body)) = frontmatter_range(text) {
            return Self {
                frontmatter: Some(Frontmatter::parse(&text[block])),
                body: text[body..].to_owned(),
            };
        }
        Self {
            frontmatter: None,
            body: text.to_owned(),
        }
    }

    pub fn render(&self) -> String {
        match &self.frontmatter {
            Some(front) => format!("---\n{}---\n{}", front.render(), self.body),
            None => self.body.clone(),
        }
    }

    /// A non-empty scalar frontmatter field.
    pub fn field(&self, key: &str) -> Option<&str> {
        self.frontmatter.as_ref()?.text(key)
    }

    /// A list frontmatter field.
    pub fn list(&self, key: &str) -> Vec<&str> {
        self.frontmatter
            .as_ref()
            .map(|front| front.list(key))
            .unwrap_or_default()
    }

    pub fn note_type(&self) -> Option<&str> {
        self.field("type")
    }

    /// The note's kind; old types read as the new kinds (an old `trap` is a problem).
    pub fn kind(&self) -> Option<Kind> {
        Kind::parse(self.note_type()?)
    }

    /// Other names of the note, which the linker matches as well as its title.
    pub fn aliases(&self) -> Vec<&str> {
        self.list("aliases")
    }

    pub fn summary(&self) -> Option<&str> {
        self.field("summary")
    }

    /// Anchors: `file`, `folder/` or `file#needle`.
    pub fn paths(&self) -> Vec<&str> {
        self.list("paths")
    }

    pub fn keys(&self) -> Vec<&str> {
        self.list("keys")
    }

    pub fn scope(&self) -> Option<&str> {
        self.field("scope")
    }

    /// An issue's kind: bug, problem, question or feature.
    pub fn issue_kind(&self) -> Option<&str> {
        self.field("kind")
    }

    pub fn supersedes(&self) -> Option<&str> {
        self.field("supersedes")
    }

    pub fn status(&self) -> Option<&str> {
        self.field("status")
    }

    pub fn writer(&self) -> Option<&str> {
        self.field("writer")
    }

    pub fn job(&self) -> Option<&str> {
        self.field("job")
    }

    pub fn created(&self) -> Option<&str> {
        self.field("created")
    }

    /// The commit where the note's anchors were last known to be true.
    pub fn checked(&self) -> Option<&str> {
        self.field("checked")
    }

    /// A note roomia made and nobody has filled in: the summary is still the placeholder and
    /// the body holds only headings, that line and generated regions. Screens hide it; the file
    /// stays, and links from generated lists do not count as content.
    pub fn is_unfilled(&self) -> bool {
        let Some(summary) = self.summary() else {
            return false;
        };
        if self.writer() != Some(super::CODE_WRITER) || !summary.ends_with("not described yet") {
            return false;
        }
        let mut generated = false;
        self.body.lines().map(str::trim).all(|line| {
            if line.starts_with("<!-- roomia:gen ") {
                generated = true;
            } else if line.starts_with("<!-- roomia:end ") {
                generated = false;
            } else if !generated && !line.is_empty() && line != summary {
                return line
                    .split_once(' ')
                    .is_some_and(|(marks, _)| marks.bytes().all(|mark| mark == b'#'));
            }
            true
        })
    }

    /// A note without `writer` belongs to the user: code reads it but never writes into it.
    pub fn belongs_to_user(&self) -> bool {
        self.writer().is_none()
    }

    /// The `[[wikilinks]]` in the body, in order and without repeats.
    pub fn links(&self) -> Vec<String> {
        wikilinks(&self.body)
    }
}

/// The raw frontmatter block and the start of the body, including for CRLF files.
pub(super) fn frontmatter_range(text: &str) -> Option<(Range<usize>, usize)> {
    let (opening, rest) = text.split_once('\n')?;
    if opening != "---" && opening != "---\r" {
        return None;
    }
    let start = opening.len() + 1;
    let mut end = start;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some((start..end, end + line.len()));
        }
        end += line.len();
    }
    None
}

/// Change just one field in a note, keeping the other lines and the body verbatim.
pub(super) fn replace_field(raw: &str, key: &str, value: Option<&str>) -> String {
    let newline = if raw.starts_with("---\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let field = value.map(|value| format!("{key}: {}{newline}", quote(value, false)));
    let Some((block, _)) = frontmatter_range(raw) else {
        return field.map_or_else(|| raw.to_owned(), |field| format!("---\n{field}---\n{raw}"));
    };
    let mut out = raw[..block.start].to_owned();
    let mut field = field.as_deref();
    for line in raw[block.clone()].split_inclusive('\n') {
        if !line.starts_with(char::is_whitespace)
            && line
                .split_once(':')
                .is_some_and(|(name, _)| name.trim_end() == key)
        {
            if let Some(field) = field.take() {
                out.push_str(field);
            }
        } else {
            out.push_str(line);
        }
    }
    if let Some(field) = field {
        out.push_str(field);
    }
    out.push_str(&raw[block.end..]);
    out
}

/// The targets of `[[target]]`, `[[target|alias]]` and `[[target#heading]]` links, outside fenced
/// code blocks, in order and without repeats.
pub fn wikilinks(text: &str) -> Vec<String> {
    let mut links: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find("[[") {
            let after = &rest[start + 2..];
            let Some(end) = after.find("]]") else {
                break;
            };
            let target = after[..end].split(['|', '#']).next().unwrap_or("").trim();
            if !target.is_empty() && !links.iter().any(|link| link == target) {
                links.push(target.to_owned());
            }
            rest = &after[end + 2..];
        }
    }
    links
}

/// The text of a `- item` line.
fn list_item(line: &str) -> Option<&str> {
    line.strip_prefix('-')
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        .map(str::trim)
}

/// Cuts a ` # comment` off a value, leaving `#` inside quotes, inside a list or glued to a word
/// (as in `file.rs#needle`).
fn strip_comment(value: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0_i32;
    let mut last: Option<char> = None;
    let mut after_space = true;
    for (index, c) in value.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' && open == '"' {
                escaped = true;
            } else if c == open {
                quote = None;
            }
        } else {
            match c {
                '"' | '\'' if matches!(last, None | Some('[' | ',')) => quote = Some(c),
                '[' => depth += 1,
                ']' => depth -= 1,
                '#' if after_space && depth <= 0 => return value[..index].trim_end(),
                _ => {}
            }
        }
        after_space = c.is_whitespace();
        if !after_space {
            last = Some(c);
        }
    }
    value
}

/// Splits the inside of `[a, "b, c"]` at the commas outside quotes.
fn split_list(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0;
    for (index, c) in inner.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' && open == '"' {
                escaped = true;
            } else if c == open {
                quote = None;
            }
        } else if matches!(c, '"' | '\'') && inner[start..index].trim().is_empty() {
            quote = Some(c);
        } else if c == ',' {
            items.push(&inner[start..index]);
            start = index + 1;
        }
    }
    items.push(&inner[start..]);
    items
        .into_iter()
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(unquote)
        .collect()
}

fn unquote(value: &str) -> String {
    if let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for c in inner.chars() {
            if escaped {
                out.push(match c {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                });
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else {
                out.push(c);
            }
        }
        if escaped {
            out.push('\\');
        }
        return out;
    }
    if let Some(inner) = value
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    value.to_owned()
}

/// The value as written in the file: plain when it reads back the same, else double-quoted.
fn quote(text: &str, in_list: bool) -> String {
    let plain = !text.is_empty()
        && text.trim() == text
        && !text.starts_with([
            '"', '\'', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '%', '@', '`', '-',
        ])
        && !text.ends_with(':')
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.contains(['\t', '\n', '\r'])
        && !(in_list && text.contains([',', '[', ']']));
    if plain {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_roomia_stub_nobody_filled_in_is_unfilled() {
        let note = |writer: &str, summary: &str, body: &str| {
            Note::parse(&format!(
                "---\n{writer}summary: \"{summary}\"\nstatus: stub\n---\n{body}"
            ))
        };
        let empty = "a.rs: not described yet";
        let template = "a.rs: not described yet\n\n## What it does\n\n## Sessions\n\n\
                        <!-- roomia:gen sessions -->\n- [[Job x]] done\n<!-- roomia:end sessions -->\n";
        let by_code = "writer: roomia\n";

        assert!(note(by_code, empty, template).is_unfilled());
        assert!(!note("", empty, template).is_unfilled());
        assert!(!note("writer: codex\n", empty, template).is_unfilled());
        assert!(!note(by_code, "Reads the settings.", template).is_unfilled());
        let filled = format!("{template}## Cautions\n\nHolds a lock.\n");
        assert!(!note(by_code, empty, &filled).is_unfilled());
        assert!(!note(by_code, empty, "#tag kept by a person\n").is_unfilled());
    }
}
