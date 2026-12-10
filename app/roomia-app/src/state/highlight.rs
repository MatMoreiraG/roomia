//! Syntax highlighting for the Project tab's file view: a hand-written lexer that emits token
//! classes, never colours. `class_color` maps a class to the theme's `terminal.ansi` and
//! `colors` keys, so a later tree-sitter `Highlighter` needs no theme change.
//!
//! - One state value (`LexState`) is carried from line to line: block comments, Rust raw strings,
//!   triple-quoted and template strings, and Markdown fences with the fenced language's own state.
//! - `Checkpoints` keeps that state every `CHECKPOINT_LINES` lines, so a viewport lexes from the
//!   nearest checkpoint, never from the top of the file.
//! - Tokens are byte ranges into the line. Text no token covers is plain.
//! - Edge cases (nested generics, interpolation, heredocs, regex literals) fall back to plain.

// No caller until the file view (P9b) lands.
#![allow(dead_code)]

use std::ops::Range;

use crate::theme::{Color, Theme};

/// Lines between two saved lexer states.
pub const CHECKPOINT_LINES: usize = 256;

/// What a run of text is. Colours come from `class_color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenClass {
    Plain,
    Keyword,
    Type,
    String,
    Number,
    /// Attributes, macros, decorators, shell variables, config keys, links.
    Attribute,
    Comment,
    Punctuation,
}

/// A language the built-in lexer knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LangId {
    Rust,
    Toml,
    Markdown,
    Shell,
    Python,
    Json,
    /// TypeScript and JavaScript share one lexer.
    Script,
    Yaml,
}

/// A classified byte range of one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub range: Range<usize>,
    pub class: TokenClass,
}

/// The extension point of the plan (section 7): classes, not colours.
pub trait Highlighter {
    /// Carried from one line to the next.
    type State: Clone + Default;
    /// The language by file name, then by the first line (shebang).
    fn language(&self, path: &str, first_line: &str) -> Option<LangId>;
    /// Lex one line (without its newline) and advance `state`. Plain gaps are not listed.
    fn line(&self, lang: LangId, state: &mut Self::State, line: &str) -> Vec<Token>;
}

/// The hand-written lexer.
#[derive(Debug, Default, Clone, Copy)]
pub struct HandLexer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Normal,
    /// Inside `/* */` at this nesting depth.
    Block(u8),
    /// Inside a Rust raw string closed by `"` and this many `#`.
    Raw(u8),
    /// Inside a `'''` (1) or `"""` (0) string.
    Triple(u8),
    /// Inside a JavaScript template string.
    Template,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fence {
    ch: u8,
    len: u8,
    lang: Option<LangId>,
}

/// What the lexer carries between lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LexState {
    mode: Mode,
    /// Markdown only: inside a fenced block. `mode` is then the fenced language's mode.
    fence: Option<Fence>,
}

impl Highlighter for HandLexer {
    type State = LexState;

    fn language(&self, path: &str, first_line: &str) -> Option<LangId> {
        language_of(path, first_line)
    }

    fn line(&self, lang: LangId, state: &mut LexState, line: &str) -> Vec<Token> {
        let mut out = Vec::new();
        if lang == LangId::Markdown {
            lex_markdown(state, line, &mut out);
        } else {
            lex_lang_line(lang, &mut state.mode, line, &mut out);
        }
        out
    }
}

/// The language of a file: extension, well-known names, then a shebang.
pub fn language_of(path: &str, first_line: &str) -> Option<LangId> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if name == "Cargo.lock" {
        return Some(LangId::Toml);
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
    {
        let by_ext = match ext.to_ascii_lowercase().as_str() {
            "rs" => Some(LangId::Rust),
            "toml" => Some(LangId::Toml),
            "md" | "markdown" => Some(LangId::Markdown),
            "sh" | "bash" | "zsh" => Some(LangId::Shell),
            "py" | "pyi" => Some(LangId::Python),
            "json" | "jsonc" => Some(LangId::Json),
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some(LangId::Script),
            "yml" | "yaml" => Some(LangId::Yaml),
            _ => None,
        };
        if by_ext.is_some() {
            return by_ext;
        }
    }
    let rest = first_line.strip_prefix("#!")?;
    for word in rest.split_whitespace() {
        let base = word.rsplit('/').next().unwrap_or(word);
        if base.starts_with("python") {
            return Some(LangId::Python);
        }
        match base {
            "sh" | "bash" | "zsh" | "dash" | "ksh" => return Some(LangId::Shell),
            "node" | "deno" | "bun" => return Some(LangId::Script),
            _ => {}
        }
    }
    None
}

/// The language of a Markdown fence's info string (`rust`, `sh`, `ts`...).
fn language_of_info(info: &str) -> Option<LangId> {
    let word = info
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()?;
    match word.to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some(LangId::Rust),
        "toml" => Some(LangId::Toml),
        "sh" | "bash" | "shell" | "zsh" | "console" => Some(LangId::Shell),
        "python" | "py" => Some(LangId::Python),
        "json" | "jsonc" => Some(LangId::Json),
        "ts" | "tsx" | "typescript" | "js" | "jsx" | "javascript" => Some(LangId::Script),
        "yaml" | "yml" => Some(LangId::Yaml),
        _ => None,
    }
}

/// The colour of a class: `terminal.ansi` for code classes, `colors` for the quiet ones.
pub fn class_color(class: TokenClass, theme: &Theme) -> Color {
    let ansi = &theme.terminal.ansi;
    match class {
        TokenClass::Keyword => ansi[4],
        TokenClass::Type => ansi[3],
        TokenClass::String => ansi[2],
        TokenClass::Number => ansi[5],
        TokenClass::Attribute => ansi[6],
        TokenClass::Comment => theme.colors.faint,
        TokenClass::Punctuation => theme.colors.muted,
        TokenClass::Plain => theme.colors.text,
    }
}

// ---------------------------------------------------------------------------------------------
// Checkpoints

/// Lexer states at lines 0, 256, 512...
#[derive(Debug, Clone)]
pub struct Checkpoints<S> {
    states: Vec<S>,
}

impl<S: Clone + Default> Checkpoints<S> {
    /// How many checkpoints were saved.
    pub fn len(&self) -> usize {
        self.states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    /// One pass over all lines (run it off the UI thread), O(n).
    pub fn build<'a, H: Highlighter<State = S>>(
        hl: &H,
        lang: LangId,
        lines: impl Iterator<Item = &'a str>,
    ) -> Self {
        let mut state = S::default();
        let mut states = Vec::new();
        for (n, line) in lines.enumerate() {
            if n % CHECKPOINT_LINES == 0 {
                states.push(state.clone());
            }
            hl.line(lang, &mut state, line);
        }
        Self { states }
    }

    /// The tokens of lines `first..first + count`, lexed from the nearest checkpoint at or
    /// before `first`. `line_at` returns a line by number, `None` past the end.
    pub fn range<'a, H: Highlighter<State = S>>(
        &self,
        hl: &H,
        lang: LangId,
        line_at: impl Fn(usize) -> Option<&'a str>,
        first: usize,
        count: usize,
    ) -> Vec<Vec<Token>> {
        let mut out = Vec::with_capacity(count);
        if self.states.is_empty() {
            return out;
        }
        let cp = (first / CHECKPOINT_LINES).min(self.states.len() - 1);
        let mut state = self.states[cp].clone();
        for n in cp * CHECKPOINT_LINES..first.saturating_add(count) {
            let Some(line) = line_at(n) else { break };
            let tokens = hl.line(lang, &mut state, line);
            if n >= first {
                out.push(tokens);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Per-language tables

struct Syntax {
    keywords: &'static [&'static str],
    types: &'static [&'static str],
    line_comment: &'static [&'static str],
    /// `#` comments start only at a word start (shell, YAML).
    hash_needs_space: bool,
    block: bool,
    nested: bool,
    /// Quote bytes that open a string.
    quotes: &'static [u8],
    /// `'` strings take backslash escapes.
    single_escapes: bool,
    triple: bool,
    template: bool,
    rust: bool,
    python: bool,
    shell: bool,
    json: bool,
    /// Capitalised words are types.
    cap_types: bool,
    /// `@name` at a word start is a decorator.
    at_attr: bool,
}

const NONE: &[&str] = &[];

const RUST: Syntax = Syntax {
    keywords: &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
        "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true",
        "type", "unsafe", "use", "where", "while",
    ],
    types: &[
        "bool", "char", "f32", "f64", "i8", "i16", "i32", "i64", "i128", "isize", "str", "u8",
        "u16", "u32", "u64", "u128", "usize", "Self",
    ],
    line_comment: &["//"],
    hash_needs_space: false,
    block: true,
    nested: true,
    quotes: b"\"'",
    single_escapes: true,
    triple: false,
    template: false,
    rust: true,
    python: false,
    shell: false,
    json: false,
    cap_types: true,
    at_attr: false,
};

const PYTHON: Syntax = Syntax {
    keywords: &[
        "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
        "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import",
        "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True",
        "try", "while", "with", "yield",
    ],
    types: &[
        "bool", "bytes", "dict", "float", "int", "list", "set", "str", "tuple",
    ],
    line_comment: &["#"],
    hash_needs_space: false,
    block: false,
    nested: false,
    quotes: b"\"'",
    single_escapes: true,
    triple: true,
    template: false,
    rust: false,
    python: true,
    shell: false,
    json: false,
    cap_types: true,
    at_attr: true,
};

const SHELL: Syntax = Syntax {
    keywords: &[
        "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if",
        "in", "local", "readonly", "return", "select", "then", "unset", "until", "while",
    ],
    types: NONE,
    line_comment: &["#"],
    hash_needs_space: true,
    block: false,
    nested: false,
    quotes: b"\"'",
    single_escapes: false,
    triple: false,
    template: false,
    rust: false,
    python: false,
    shell: true,
    json: false,
    cap_types: false,
    at_attr: false,
};

const SCRIPT: Syntax = Syntax {
    keywords: &[
        "abstract",
        "as",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "from",
        "function",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "null",
        "of",
        "private",
        "protected",
        "public",
        "readonly",
        "return",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "type",
        "typeof",
        "undefined",
        "var",
        "void",
        "while",
        "yield",
    ],
    types: &[
        "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
    ],
    line_comment: &["//"],
    hash_needs_space: false,
    block: true,
    nested: false,
    quotes: b"\"'",
    single_escapes: true,
    triple: false,
    template: true,
    rust: false,
    python: false,
    shell: false,
    json: false,
    cap_types: true,
    at_attr: true,
};

const JSON: Syntax = Syntax {
    keywords: &["true", "false", "null"],
    types: NONE,
    line_comment: NONE,
    hash_needs_space: false,
    block: false,
    nested: false,
    quotes: b"\"",
    single_escapes: true,
    triple: false,
    template: false,
    rust: false,
    python: false,
    shell: false,
    json: true,
    cap_types: false,
    at_attr: false,
};

const TOML: Syntax = Syntax {
    keywords: &["true", "false", "inf", "nan"],
    types: NONE,
    line_comment: &["#"],
    hash_needs_space: false,
    block: false,
    nested: false,
    quotes: b"\"'",
    single_escapes: false,
    triple: true,
    template: false,
    rust: false,
    python: false,
    shell: false,
    json: false,
    cap_types: false,
    at_attr: false,
};

const YAML: Syntax = Syntax {
    keywords: &["true", "false", "null", "yes", "no", "on", "off"],
    types: NONE,
    line_comment: &["#"],
    hash_needs_space: true,
    block: false,
    nested: false,
    quotes: b"\"'",
    single_escapes: false,
    triple: false,
    template: false,
    rust: false,
    python: false,
    shell: false,
    json: false,
    cap_types: false,
    at_attr: false,
};

fn syntax_of(lang: LangId) -> &'static Syntax {
    match lang {
        LangId::Rust => &RUST,
        LangId::Python => &PYTHON,
        LangId::Shell => &SHELL,
        LangId::Script => &SCRIPT,
        LangId::Json => &JSON,
        LangId::Toml => &TOML,
        LangId::Yaml => &YAML,
        // Markdown lines never reach the code lexer; plain is the safe table.
        LangId::Markdown => &JSON,
    }
}

// ---------------------------------------------------------------------------------------------
// Lexer

fn push(out: &mut Vec<Token>, start: usize, end: usize, class: TokenClass) {
    if start >= end || class == TokenClass::Plain {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.range.end == start
        && last.class == class
    {
        last.range.end = end;
        return;
    }
    out.push(Token {
        range: start..end,
        class,
    });
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Bytes of the UTF-8 character that starts with `b`.
fn char_len(b: u8) -> usize {
    match b {
        0xF0.. => 4,
        0xE0.. => 3,
        0xC0.. => 2,
        _ => 1,
    }
}

fn is_punct(b: u8) -> bool {
    b"{}[]()<>;,.:=+-*/%&|^!?~\\@".contains(&b)
}

/// The index after the closing `quote`, skipping escapes, or `None` if the line ends first.
fn string_end(bytes: &[u8], from: usize, quote: u8, escapes: bool) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        let b = bytes[i];
        if escapes && b == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += char_len(bytes[i]);
            }
        } else if b == quote {
            return Some(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

/// The index after a closing `"""` or `'''`, or `None`.
fn triple_end(bytes: &[u8], from: usize, quote: u8, escapes: bool) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += char_len(bytes[i]);
            }
        } else if bytes[i] == quote && bytes[i..].starts_with(&[quote, quote, quote]) {
            return Some(i + 3);
        } else {
            i += 1;
        }
    }
    None
}

/// Lex one non-Markdown line: the line-start special cases, then the generic scanner.
fn lex_lang_line(lang: LangId, mode: &mut Mode, line: &str, out: &mut Vec<Token>) {
    let syn = syntax_of(lang);
    let start = if *mode == Mode::Normal {
        match lang {
            LangId::Toml => toml_line_start(line, out),
            LangId::Yaml => yaml_line_start(line, out),
            _ => 0,
        }
    } else {
        0
    };
    lex_code(syn, mode, line, start, out);
}

/// A TOML `[table]` header or a `key =`. Returns where the generic scanner resumes.
fn toml_line_start(line: &str, out: &mut Vec<Token>) -> usize {
    let bytes = line.as_bytes();
    let lead = bytes
        .iter()
        .take_while(|b| **b == b' ' || **b == b'\t')
        .count();
    match bytes.get(lead) {
        Some(b'[') => {
            let mut end = lead;
            while bytes.get(end) == Some(&b'[') {
                end += 1;
            }
            match line[end..].find(']') {
                Some(p) => {
                    end += p;
                    while bytes.get(end) == Some(&b']') {
                        end += 1;
                    }
                    push(out, lead, end, TokenClass::Type);
                    end
                }
                None => 0,
            }
        }
        Some(b'#') | None => 0,
        Some(_) => {
            let mut i = lead;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'"' || b == b'\'' {
                    match string_end(bytes, i + 1, b, b == b'"') {
                        Some(e) => i = e,
                        None => return 0,
                    }
                } else if is_ident(b) || b == b'-' || b == b'.' {
                    i += 1;
                } else {
                    break;
                }
            }
            let key_end = i;
            while matches!(bytes.get(i), Some(b' ' | b'\t')) {
                i += 1;
            }
            if key_end > lead && bytes.get(i) == Some(&b'=') {
                push(out, lead, key_end, TokenClass::Attribute);
                key_end
            } else {
                0
            }
        }
    }
}

/// A YAML `key:` after any indent and `- ` markers.
fn yaml_line_start(line: &str, out: &mut Vec<Token>) -> usize {
    let bytes = line.as_bytes();
    let mut i = 0;
    loop {
        while matches!(bytes.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        if bytes.get(i) == Some(&b'-') && matches!(bytes.get(i + 1), Some(b' ') | None) {
            i += 1;
        } else {
            break;
        }
    }
    let key_start = i;
    match bytes.get(i) {
        None | Some(b'#') => return 0,
        Some(&q) if q == b'"' || q == b'\'' => match string_end(bytes, i + 1, q, q == b'"') {
            Some(e) => i = e,
            None => return 0,
        },
        Some(_) => {
            while i < bytes.len() {
                let b = bytes[i];
                if b == b':' && matches!(bytes.get(i + 1), Some(b' ') | None) {
                    break;
                }
                if b == b'#' && i > key_start && bytes[i - 1] == b' ' {
                    return 0;
                }
                i += 1;
            }
        }
    }
    if bytes.get(i) == Some(&b':') && matches!(bytes.get(i + 1), Some(b' ') | None) && i > key_start
    {
        for k in (0..key_start).filter(|k| bytes[*k] == b'-') {
            push(out, k, k + 1, TokenClass::Punctuation);
        }
        push(out, key_start, i, TokenClass::Attribute);
        i
    } else {
        0
    }
}

/// A string whose opening quote is at `quote_at`; the token starts at `tok_start` (a prefix such
/// as Python's `r`). Returns the index to resume from.
fn lex_string(
    syn: &Syntax,
    mode: &mut Mode,
    bytes: &[u8],
    tok_start: usize,
    quote_at: usize,
    raw: bool,
    out: &mut Vec<Token>,
) -> usize {
    let quote = bytes[quote_at];
    let escapes = !raw && (quote == b'"' || syn.single_escapes);
    if syn.triple && bytes[quote_at..].starts_with(&[quote, quote, quote]) {
        let body = quote_at + 3;
        let kind = u8::from(quote == b'\'');
        return match triple_end(bytes, body, quote, escapes) {
            Some(end) => {
                push(out, tok_start, end, TokenClass::String);
                end
            }
            None => {
                *mode = Mode::Triple(kind);
                push(out, tok_start, bytes.len(), TokenClass::String);
                bytes.len()
            }
        };
    }
    let end = string_end(bytes, quote_at + 1, quote, escapes).unwrap_or(bytes.len());
    let mut class = TokenClass::String;
    if syn.json {
        let mut j = end;
        while matches!(bytes.get(j), Some(b' ' | b'\t')) {
            j += 1;
        }
        if bytes.get(j) == Some(&b':') {
            class = TokenClass::Attribute;
        }
    }
    push(out, tok_start, end, class);
    end
}

/// The generic scanner, from byte `start` of `line`, with `mode` carried in and out.
fn lex_code(syn: &Syntax, mode: &mut Mode, line: &str, start: usize, out: &mut Vec<Token>) {
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut i = start;
    while i < n {
        match *mode {
            Mode::Block(depth) => {
                let mut depth = depth;
                let from = i;
                while i < n {
                    if bytes[i..].starts_with(b"*/") {
                        i += 2;
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    } else if syn.nested && bytes[i..].starts_with(b"/*") {
                        i += 2;
                        depth = depth.saturating_add(1);
                    } else {
                        i += 1;
                    }
                }
                *mode = if depth == 0 {
                    Mode::Normal
                } else {
                    Mode::Block(depth)
                };
                push(out, from, i, TokenClass::Comment);
            }
            Mode::Raw(hashes) => {
                let from = i;
                let mut closer = vec![b'"'];
                closer.resize(1 + usize::from(hashes), b'#');
                let found = (i..n).find(|&k| bytes[k..].starts_with(&closer));
                match found {
                    Some(k) => {
                        i = k + closer.len();
                        *mode = Mode::Normal;
                    }
                    None => i = n,
                }
                push(out, from, i, TokenClass::String);
            }
            Mode::Triple(kind) => {
                let from = i;
                let quote = if kind == 1 { b'\'' } else { b'"' };
                let escapes = quote == b'"' || syn.single_escapes;
                match triple_end(bytes, i, quote, escapes) {
                    Some(end) => {
                        i = end;
                        *mode = Mode::Normal;
                    }
                    None => i = n,
                }
                push(out, from, i, TokenClass::String);
            }
            Mode::Template => {
                let from = i;
                match string_end(bytes, i, b'`', true) {
                    Some(end) => {
                        i = end;
                        *mode = Mode::Normal;
                    }
                    None => i = n,
                }
                push(out, from, i, TokenClass::String);
            }
            Mode::Normal => i = lex_token(syn, mode, bytes, line, i, out),
        }
    }
}

/// One token in `Mode::Normal` at `i`. Returns the next index (always greater than `i`).
fn lex_token(
    syn: &Syntax,
    mode: &mut Mode,
    bytes: &[u8],
    line: &str,
    i: usize,
    out: &mut Vec<Token>,
) -> usize {
    let n = bytes.len();
    let b = bytes[i];
    if b == b' ' || b == b'\t' {
        return i + 1;
    }
    // Comments.
    let word_start = i == 0 || matches!(bytes[i - 1], b' ' | b'\t');
    for marker in syn.line_comment {
        if line[i..].starts_with(marker) && (!syn.hash_needs_space || word_start) {
            push(out, i, n, TokenClass::Comment);
            return n;
        }
    }
    if syn.block && bytes[i..].starts_with(b"/*") {
        *mode = Mode::Block(1);
        push(out, i, i + 2, TokenClass::Comment);
        return i + 2;
    }
    // Rust attributes.
    if syn.rust && b == b'#' {
        let open = if bytes[i..].starts_with(b"#![") {
            Some(i + 3)
        } else if bytes[i..].starts_with(b"#[") {
            Some(i + 2)
        } else {
            None
        };
        if let Some(open) = open {
            let end = line[open..].rfind(']').map_or(n, |p| open + p + 1);
            push(out, i, end, TokenClass::Attribute);
            return end;
        }
    }
    // Rust raw and byte strings: r"..", r#".."#, br#".."#.
    if syn.rust && (b == b'r' || b == b'b') && (i == 0 || !is_ident(bytes[i - 1])) {
        let mut k = i;
        if bytes[k] == b'b' {
            k += 1;
        }
        if bytes.get(k) == Some(&b'r') {
            k += 1;
            let hashes = bytes[k..].iter().take_while(|c| **c == b'#').count();
            if bytes.get(k + hashes) == Some(&b'"') {
                let body = k + hashes + 1;
                *mode = Mode::Raw(u8::try_from(hashes).unwrap_or(u8::MAX));
                push(out, i, body, TokenClass::String);
                return body;
            }
        } else if bytes.get(k) == Some(&b'"') {
            return lex_string(syn, mode, bytes, i, k, false, out);
        } else if bytes.get(k) == Some(&b'\'')
            && k == i + 1
            && let Some(end) = string_end(bytes, k + 1, b'\'', true)
        {
            push(out, i, end, TokenClass::String);
            return end;
        }
    }
    // Strings.
    if syn.quotes.contains(&b) {
        if syn.rust && b == b'\'' {
            return lex_rust_quote(bytes, i, out);
        }
        return lex_string(syn, mode, bytes, i, i, false, out);
    }
    if syn.template && b == b'`' {
        *mode = Mode::Template;
        push(out, i, i + 1, TokenClass::String);
        return i + 1;
    }
    // Shell variables.
    if syn.shell && b == b'$' {
        let mut k = i + 1;
        match bytes.get(k) {
            Some(b'{') => k = line[k..].find('}').map_or(n, |p| k + p + 1),
            Some(&c) if is_ident_start(c) => {
                while k < n && is_ident(bytes[k]) {
                    k += 1;
                }
            }
            Some(&c) if c.is_ascii_digit() || b"?@*#!$-".contains(&c) => k += 1,
            _ => {}
        }
        push(out, i, k, TokenClass::Attribute);
        return k;
    }
    // Decorators.
    if syn.at_attr
        && b == b'@'
        && word_start
        && bytes.get(i + 1).is_some_and(|c| is_ident_start(*c))
    {
        let mut k = i + 1;
        while k < n && (is_ident(bytes[k]) || bytes[k] == b'.') {
            k += 1;
        }
        push(out, i, k, TokenClass::Attribute);
        return k;
    }
    // YAML anchors, aliases and tags.
    if syn.hash_needs_space
        && !syn.shell
        && (b == b'&' || b == b'*')
        && word_start
        && bytes.get(i + 1).is_some_and(|c| is_ident(*c))
    {
        let mut k = i + 1;
        while k < n && (is_ident(bytes[k]) || bytes[k] == b'-') {
            k += 1;
        }
        push(out, i, k, TokenClass::Type);
        return k;
    }
    if b.is_ascii_digit() {
        let mut k = i + 1;
        while k < n {
            let c = bytes[k];
            let fraction = c == b'.' && bytes.get(k + 1).is_some_and(u8::is_ascii_digit);
            let exponent_sign =
                (c == b'-' || c == b'+') && matches!(bytes[k - 1], b'e' | b'E') && k > i + 1;
            if !(c.is_ascii_alphanumeric() || c == b'_' || fraction || exponent_sign) {
                break;
            }
            k += 1;
        }
        push(out, i, k, TokenClass::Number);
        return k;
    }
    if is_ident_start(b) {
        let mut k = i + 1;
        while k < n && is_ident(bytes[k]) {
            k += 1;
        }
        let word = &line[i..k];
        // Python string prefixes: r"..", b'..', f"..", rb"..".
        if syn.python
            && word.len() <= 2
            && word.bytes().all(|c| b"rRbBfFuU".contains(&c))
            && matches!(bytes.get(k), Some(b'"' | b'\''))
        {
            let raw = word.bytes().any(|c| c == b'r' || c == b'R');
            return lex_string(syn, mode, bytes, i, k, raw, out);
        }
        // Rust macros: `name!` but not `name!=`.
        if syn.rust && bytes.get(k) == Some(&b'!') && bytes.get(k + 1) != Some(&b'=') {
            push(out, i, k + 1, TokenClass::Attribute);
            return k + 1;
        }
        let class = if syn.keywords.contains(&word) {
            TokenClass::Keyword
        } else if syn.types.contains(&word) || (syn.cap_types && b.is_ascii_uppercase()) {
            TokenClass::Type
        } else {
            TokenClass::Plain
        };
        push(out, i, k, class);
        return k;
    }
    if is_punct(b) {
        push(out, i, i + 1, TokenClass::Punctuation);
        return i + 1;
    }
    i + char_len(b)
}

/// A `'` in Rust: a char literal (`'a'`, `'\n'`) or a lifetime (`'a`, `'static`).
fn lex_rust_quote(bytes: &[u8], i: usize, out: &mut Vec<Token>) -> usize {
    let n = bytes.len();
    if bytes.get(i + 1) == Some(&b'\\') {
        let end = string_end(bytes, i + 1, b'\'', true).unwrap_or(n);
        push(out, i, end, TokenClass::String);
        return end;
    }
    if let Some(&c) = bytes.get(i + 1) {
        let after = i + 1 + char_len(c);
        if bytes.get(after) == Some(&b'\'') {
            push(out, i, after + 1, TokenClass::String);
            return after + 1;
        }
        if is_ident_start(c) {
            let mut k = i + 1;
            while k < n && is_ident(bytes[k]) {
                k += 1;
            }
            push(out, i, k, TokenClass::Type);
            return k;
        }
    }
    push(out, i, i + 1, TokenClass::Punctuation);
    i + 1
}

// ---------------------------------------------------------------------------------------------
// Markdown

/// The fence a line opens: marker char, run length, the info string and where the run ends.
fn fence_open(line: &str) -> Option<(u8, usize, usize, &str)> {
    let bytes = line.as_bytes();
    let lead = bytes.iter().take_while(|b| **b == b' ').count();
    if lead > 3 {
        return None;
    }
    let ch = *bytes.get(lead)?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes[lead..].iter().take_while(|b| **b == ch).count();
    if len < 3 {
        return None;
    }
    let info = &line[lead + len..];
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((ch, len, lead, info))
}

fn lex_markdown(state: &mut LexState, line: &str, out: &mut Vec<Token>) {
    let bytes = line.as_bytes();
    if let Some(fence) = state.fence {
        let trimmed = line.trim_matches([' ', '\t']);
        let run = trimmed.bytes().take_while(|b| *b == fence.ch).count();
        if run >= usize::from(fence.len) && run == trimmed.len() {
            let from = line.len() - line.trim_start_matches([' ', '\t']).len();
            push(out, from, from + run, TokenClass::Punctuation);
            *state = LexState::default();
        } else if let Some(lang) = fence.lang {
            lex_lang_line(lang, &mut state.mode, line, out);
        }
        return;
    }
    if let Some((ch, len, lead, info)) = fence_open(line) {
        push(out, lead, lead + len, TokenClass::Punctuation);
        let info_at = lead + len;
        let word = info.trim_start();
        let word_at = info_at + (info.len() - word.len());
        let word_len = word
            .find(|c: char| c.is_whitespace() || c == ',' || c == '{')
            .unwrap_or(word.len());
        push(out, word_at, word_at + word_len, TokenClass::Type);
        state.fence = Some(Fence {
            ch,
            len: u8::try_from(len).unwrap_or(u8::MAX),
            lang: language_of_info(info.trim()),
        });
        state.mode = Mode::Normal;
        return;
    }
    let lead = bytes.iter().take_while(|b| **b == b' ').count();
    let rest = &line[lead..];
    // Headings.
    let hashes = rest.bytes().take_while(|b| *b == b'#').count();
    if lead <= 3
        && (1..=6).contains(&hashes)
        && (rest.len() == hashes || rest.as_bytes()[hashes] == b' ')
    {
        push(out, lead, line.len(), TokenClass::Keyword);
        return;
    }
    // Horizontal rules.
    let t = rest.trim_end();
    if lead <= 3
        && t.len() >= 3
        && matches!(t.as_bytes()[0], b'-' | b'*' | b'_')
        && t.bytes().all(|c| c == t.as_bytes()[0] || c == b' ')
        && t.bytes().filter(|c| *c == t.as_bytes()[0]).count() >= 3
    {
        push(out, lead, line.len(), TokenClass::Punctuation);
        return;
    }
    // Block quote and list markers, then inline spans.
    let mut i = lead;
    loop {
        let b = bytes.get(i).copied();
        let marker = match b {
            Some(b'>') => 1,
            Some(b'-' | b'*' | b'+') if matches!(bytes.get(i + 1), Some(b' ')) => 1,
            Some(d) if d.is_ascii_digit() => {
                let digits = bytes[i..].iter().take_while(|c| c.is_ascii_digit()).count();
                if matches!(bytes.get(i + digits), Some(b'.' | b')'))
                    && bytes.get(i + digits + 1) == Some(&b' ')
                {
                    digits + 1
                } else {
                    0
                }
            }
            _ => 0,
        };
        if marker == 0 {
            break;
        }
        push(out, i, i + marker, TokenClass::Punctuation);
        i += marker;
        while bytes.get(i) == Some(&b' ') {
            i += 1;
        }
    }
    lex_inline(line, i, out);
}

fn lex_inline(line: &str, from: usize, out: &mut Vec<Token>) {
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut i = from;
    while i < n {
        match bytes[i] {
            b'`' => {
                let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
                let ticks = &line[i..i + run];
                match line[i + run..].find(ticks) {
                    Some(p) => {
                        let end = i + run + p + run;
                        push(out, i, end, TokenClass::String);
                        i = end;
                    }
                    None => i += run,
                }
            }
            b'[' => {
                if bytes.get(i + 1) == Some(&b'[')
                    && let Some(p) = line[i + 2..].find("]]")
                {
                    let end = i + 2 + p + 2;
                    push(out, i, end, TokenClass::Attribute);
                    i = end;
                    continue;
                }
                let Some(p) = line[i + 1..].find(']') else {
                    i += 1;
                    continue;
                };
                let close = i + 1 + p;
                if bytes.get(close + 1) == Some(&b'(')
                    && let Some(q) = line[close + 2..].find(')')
                {
                    let end = close + 2 + q + 1;
                    push(out, i, close + 1, TokenClass::Attribute);
                    push(out, close + 1, end, TokenClass::String);
                    i = end;
                    continue;
                }
                i += 1;
            }
            b'\\' => i += 1 + bytes.get(i + 1).map_or(0, |b| char_len(*b)),
            _ => i += 1,
        }
    }
}
