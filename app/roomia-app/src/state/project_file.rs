//! The file the Project tab has open: reading and classifying it (text, binary, image, too
//! large), its lines, their highlight, and pure helpers for the file view.
//!
//! [`load`] runs off the UI thread and respects limits: a file above `max_file_mb` gives only
//! its first [`TOO_LARGE_LINES`] lines, and binary or image files are probed only up to
//! [`BINARY_PROBE`] bytes (the renderer reads images). [`FileData`] keeps one `String` and line
//! starts so a row borrows its slice, costing O(visible lines). [`row_spans`] turns a line and
//! its lexer tokens into text (tabs expanded, very long lines cut) and classed spans; the view
//! maps classes to colours. [`GoTo`] is the small line-number input behind `l`, and
//! [`ImageSlot`] says when the decoded copy of the open image is released.

use std::{
    borrow::Cow,
    fs::File,
    io::{BufRead, BufReader, Read},
    ops::Range,
    path::{Path, PathBuf},
    time::SystemTime,
};

use roomia_i18n::t;

use super::{
    highlight::{Checkpoints, HandLexer, Highlighter, LangId, LexState, Token, TokenClass},
    open_external,
    project::OpenFile,
};

/// A line longer than this is cut when drawn, so a minified file stays cheap to shape. The full
/// line is still there for copy and for the external editor.
pub const MAX_LINE_CHARS: usize = 2000;
/// Tab stops of the file view.
pub const TAB_COLS: usize = 4;
/// The bytes looked at for a NUL, as git does.
pub const BINARY_PROBE: usize = 8 * 1024;
/// Lines shown of a file above `max_file_mb`.
pub const TOO_LARGE_LINES: usize = 10_000;
/// What a cut line ends with.
pub const ELLIPSIS: char = '…';

/// Extensions drawn as images.
const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "svg"];

/// The knobs of the hardware level that bound a file read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_bytes: u64,
    /// Above this many lines the file is shown plain.
    pub highlight_max_lines: usize,
}

impl Limits {
    pub fn from_knobs(max_file_mb: usize, highlight_max_lines: usize) -> Self {
        Self {
            max_bytes: (max_file_mb as u64).saturating_mul(1024 * 1024),
            highlight_max_lines,
        }
    }
}

/// What [`load`] found.
#[derive(Debug)]
pub struct Loaded {
    pub open: OpenFile,
    /// Lines, for text and the shown part of a huge file.
    pub data: Option<FileData>,
    /// The image file, for the renderer.
    pub image: Option<ImageFile>,
    /// Width and height in pixels, when the header says (PNG).
    pub image_size: Option<(u32, u32)>,
}

/// One version of an image file, as it was on disk when it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageFile {
    /// The real path.
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
}

/// The open image and the cache `C` of its decoded copy. Dropping a `C` frees that copy, so each
/// call that drops one returns the path it was for.
#[derive(Debug)]
pub struct ImageSlot<C> {
    file: Option<ImageFile>,
    cache: Option<C>,
}

impl<C> Default for ImageSlot<C> {
    fn default() -> Self {
        Self {
            file: None,
            cache: None,
        }
    }
}

impl<C> ImageSlot<C> {
    pub fn file(&self) -> Option<&ImageFile> {
        self.file.as_ref()
    }

    pub fn cache(&self) -> Option<&C> {
        self.cache.as_ref()
    }

    /// Another image was opened, this one changed on disk, or it was closed (`None`). The same
    /// version keeps its cache.
    pub fn set(&mut self, file: Option<ImageFile>) -> Option<PathBuf> {
        if self.file == file {
            return None;
        }
        let released = self.release();
        self.file = file;
        released
    }

    /// The image is off screen or its file is gone, but it is still the open one.
    pub fn release(&mut self) -> Option<PathBuf> {
        self.cache.take()?;
        self.file.as_ref().map(|file| file.path.clone())
    }

    /// The path and cache to draw with. The cache is made on the first draw and then kept.
    pub fn draw(&mut self, new: impl FnOnce() -> C) -> Option<(&Path, &C)> {
        let file = self.file.as_ref()?;
        Some((&file.path, self.cache.get_or_insert_with(new)))
    }
}

/// The pixel size in a PNG's header (`IHDR` comes first), `None` for any other bytes.
pub fn png_size(header: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if header.len() < 24 || header[..8] != SIGNATURE || &header[12..16] != b"IHDR" {
        return None;
    }
    let word = |at: usize| {
        u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    Some((word(16), word(20)))
}

/// The lines of an open text file.
#[derive(Debug)]
pub struct FileData {
    text: String,
    /// Byte offset where each line starts.
    starts: Vec<u32>,
    pub lang: Option<LangId>,
    checkpoints: Option<Checkpoints<LexState>>,
    /// Why the file is plain although its language is known.
    pub plain_reason: Option<&'static str>,
    /// The file had bytes that are not UTF-8.
    pub lossy: bool,
    /// Columns of the widest line (tabs expanded, cut at [`MAX_LINE_CHARS`] plus the ellipsis).
    pub max_cols: usize,
    pub bytes: u64,
}

impl FileData {
    /// Builds the line table and the highlight checkpoints of `text`.
    pub fn new(
        path: &str,
        text: String,
        bytes: u64,
        lossy: bool,
        highlight_max_lines: usize,
    ) -> Self {
        let mut starts = Vec::new();
        if !text.is_empty() {
            starts.push(0);
            for (at, byte) in text.bytes().enumerate() {
                if byte == b'\n' && at + 1 < text.len() {
                    starts.push((at + 1) as u32);
                }
            }
        }
        let mut data = Self {
            text,
            starts,
            lang: None,
            checkpoints: None,
            plain_reason: None,
            lossy,
            max_cols: 0,
            bytes,
        };
        data.max_cols = (0..data.lines())
            .filter_map(|n| data.line(n))
            .map(display_cols)
            .max()
            .unwrap_or(0);
        data.lang = HandLexer.language(path, data.line(0).unwrap_or(""));
        if let Some(lang) = data.lang {
            if data.lines() > highlight_max_lines {
                data.plain_reason = Some("too many lines to highlight");
            } else {
                let lines = (0..data.lines()).filter_map(|n| data.line(n));
                data.checkpoints = Some(Checkpoints::build(&HandLexer, lang, lines));
            }
        }
        data
    }

    pub fn lines(&self) -> usize {
        self.starts.len()
    }

    /// Line `n` (from 0) without its line ending.
    pub fn line(&self, n: usize) -> Option<&str> {
        let start = *self.starts.get(n)? as usize;
        let end = self
            .starts
            .get(n + 1)
            .map_or(self.text.len(), |next| *next as usize);
        let line = &self.text[start..end];
        let line = line.strip_suffix('\n').unwrap_or(line);
        Some(without_cr(line))
    }

    /// Lines `first..=last` (from 0) as they are in the file, without the last line's ending.
    pub fn lines_text(&self, first: usize, last: usize) -> Option<&str> {
        let start = *self.starts.get(first)? as usize;
        let end = *self.starts.get(last)? as usize + self.line(last)?.len();
        self.text.get(start..end)
    }

    /// The tokens of lines `first..first + count`, from the nearest checkpoint. Lines are cut
    /// before they are lexed, so a minified line costs no more than [`MAX_LINE_CHARS`] characters
    /// per visit.
    pub fn tokens(&self, first: usize, count: usize) -> Vec<Vec<Token>> {
        let Some((checkpoints, lang)) = self.checkpoints.as_ref().zip(self.lang) else {
            return Vec::new();
        };
        checkpoints.range(
            &HandLexer,
            lang,
            |n| self.line(n).map(cut_line),
            first,
            count,
        )
    }

    /// The language's name for the file header.
    pub fn language_name(&self) -> &'static str {
        language_name(self.lang)
    }
}

fn language_name(lang: Option<LangId>) -> &'static str {
    let Some(lang) = lang else {
        return t("project.plain_text", "Plain text");
    };
    match lang {
        LangId::Rust => "Rust",
        LangId::Toml => "TOML",
        LangId::Markdown => "Markdown",
        LangId::Shell => "Shell",
        LangId::Python => "Python",
        LangId::Json => "JSON",
        LangId::Script => "TypeScript/JavaScript",
        LangId::Yaml => "YAML",
    }
}

/// The first [`MAX_LINE_CHARS`] characters of `line` (all of it when it is shorter).
pub fn cut_line(line: &str) -> &str {
    if line.len() <= MAX_LINE_CHARS {
        return line;
    }
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => &line[..end],
        None => line,
    }
}

/// Columns `line` takes when drawn: tabs expanded, cut at [`MAX_LINE_CHARS`] (plus the ellipsis).
fn display_cols(line: &str) -> usize {
    if line.is_ascii() && !line.contains('\t') {
        return line.len().min(MAX_LINE_CHARS + 1);
    }
    let mut cols = 0;
    for (shown, ch) in line.chars().enumerate() {
        if shown == MAX_LINE_CHARS {
            return cols + 1;
        }
        cols += if ch == '\t' {
            TAB_COLS - cols % TAB_COLS
        } else {
            1
        };
    }
    cols
}

/// A run of one class inside a row's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub class: TokenClass,
}

/// What a row shows: the text, and spans that cover it with no gap and no overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub text: String,
    pub spans: Vec<Span>,
}

/// The text and classed spans of one line.
///
/// `tokens` are lexer byte ranges into `line`, ordered and non-overlapping; uncovered text is
/// [`TokenClass::Plain`], and a range outside the line or inside a character is clamped. A tab
/// becomes spaces up to the next multiple of [`TAB_COLS`] with the tab's class; a control
/// character shows as `·` so it cannot disturb layout; a line longer than [`MAX_LINE_CHARS`] is
/// cut and ends with [`ELLIPSIS`] as a comment; neighbouring runs of one class merge.
pub fn row_spans(line: &str, tokens: &[Token]) -> Row {
    let mut text = String::with_capacity(line.len().min(MAX_LINE_CHARS + 8));
    let mut spans: Vec<Span> = Vec::new();
    let mut push = |text: &mut String, piece: &str, class: TokenClass| {
        let start = text.len();
        text.push_str(piece);
        match spans.last_mut() {
            Some(last) if last.class == class => last.range.end = text.len(),
            _ => spans.push(Span {
                range: start..text.len(),
                class,
            }),
        }
    };
    let mut next = 0;
    let mut cols = 0;
    for (shown, (at, ch)) in line.char_indices().enumerate() {
        if shown == MAX_LINE_CHARS {
            push(&mut text, &ELLIPSIS.to_string(), TokenClass::Comment);
            return Row { text, spans };
        }
        while tokens.get(next).is_some_and(|token| token.range.end <= at) {
            next += 1;
        }
        let class = tokens
            .get(next)
            .filter(|token| token.range.start <= at)
            .map_or(TokenClass::Plain, |token| token.class);
        match ch {
            '\t' => {
                let width = TAB_COLS - cols % TAB_COLS;
                push(&mut text, &" ".repeat(width), class);
                cols += width;
            }
            ch if ch.is_control() => {
                push(&mut text, "·", class);
                cols += 1;
            }
            ch => {
                let mut buffer = [0; 4];
                push(&mut text, ch.encode_utf8(&mut buffer), class);
                cols += 1;
            }
        }
    }
    Row { text, spans }
}

/// Why a whole file was not copied.
#[derive(Debug, PartialEq, Eq)]
pub enum CopyError {
    /// A sentence for the UI.
    Read(String),
    Binary,
    NotUtf8,
    TooLarge {
        bytes: u64,
        limit: u64,
    },
}

/// The complete text of `relative` under `root`, byte for byte, read again from disk. A file that
/// cannot be copied whole and unchanged is an error: never a prefix or a lossy decoding.
pub fn read_for_copy(root: &Path, relative: &str, max_bytes: u64) -> Result<String, CopyError> {
    let path = open_external::resolve_in(root, relative).map_err(CopyError::Read)?;
    let failed = |error| CopyError::Read(read_error(relative, error));
    let file = File::open(&path).map_err(failed)?;
    let bytes = file.metadata().map_err(failed)?.len();
    let too_large = |bytes| CopyError::TooLarge {
        bytes,
        limit: max_bytes,
    };
    if bytes > max_bytes {
        return Err(too_large(bytes));
    }
    let mut raw = Vec::new();
    // One byte past the limit shows a file that grew after the size was read.
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(failed)?;
    if raw.len() as u64 > max_bytes {
        return Err(too_large(raw.len() as u64));
    }
    // A clipboard string ends at a NUL, so one anywhere counts, not only in the first bytes.
    if raw.contains(&0) {
        return Err(CopyError::Binary);
    }
    String::from_utf8(raw).map_err(|_| CopyError::NotUtf8)
}

const PREVIEW_BYTES: usize = 200 * 1024;

#[derive(Debug)]
pub enum Preview {
    Binary {
        bytes: u64,
    },
    Image {
        bytes: u64,
    },
    Text {
        bytes: u64,
        lang: Option<LangId>,
        lossy: bool,
        rows: Vec<String>,
        /// The lexer tokens of each row, as byte ranges into it; empty for an unknown language.
        tokens: Vec<Vec<Token>>,
        /// 1-based source line number of each row in `rows` (wrapped chunks share their line).
        line_numbers: Vec<usize>,
        max_cols: usize,
        truncated: bool,
    },
}

impl Preview {
    pub fn bytes(&self) -> u64 {
        match *self {
            Self::Binary { bytes } | Self::Image { bytes } | Self::Text { bytes, .. } => bytes,
        }
    }

    pub fn language_name(&self) -> Option<&'static str> {
        match *self {
            Self::Text { lang, .. } => Some(language_name(lang)),
            _ => None,
        }
    }
}

/// Reads at most the preview limit plus one byte, so an exact fit needs no warning.
pub fn load_preview(root: &Path, relative: &str) -> Result<Preview, String> {
    let path = open_external::resolve_in(root, relative)?;
    let read_error = |error| read_error(relative, error);
    let file = File::open(&path).map_err(read_error)?;
    let bytes = file.metadata().map_err(read_error)?.len();
    if image_extension(&path).is_some() {
        return Ok(Preview::Image { bytes });
    }
    let mut raw = Vec::new();
    file.take((PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(read_error)?;
    Ok(preview_from_bytes(relative, bytes, &raw))
}

fn preview_from_bytes(relative: &str, bytes: u64, raw: &[u8]) -> Preview {
    if is_binary(raw) {
        return Preview::Binary { bytes };
    }
    let truncated = raw.len() > PREVIEW_BYTES;
    let raw = &raw[..raw.len().min(PREVIEW_BYTES)];
    // Decode like the full reader, dropping a character split by the preview boundary.
    let source = match std::str::from_utf8(raw) {
        Ok(source) => Cow::Borrowed(source),
        Err(error) if truncated && error.error_len().is_none() => {
            String::from_utf8_lossy(&raw[..error.valid_up_to()])
        }
        Err(_) => String::from_utf8_lossy(raw),
    };
    let lossy = matches!(source, Cow::Owned(_));

    let mut rows = Vec::new();
    let mut tokens = Vec::new();
    let mut line_numbers = Vec::new();
    let mut lines = source.split_terminator('\n').map(without_cr).peekable();
    let lang = HandLexer.language(relative, lines.peek().copied().unwrap_or(""));
    let mut state = LexState::default();
    for (ix, mut line) in lines.enumerate() {
        let line_number = ix + 1;
        // The whole line is lexed before it is wrapped, so a token can cross two rows.
        let mut rest = lang.map_or_else(Vec::new, |lang| HandLexer.line(lang, &mut state, line));
        // Keep very long lines cheap to shape while showing all bytes within the limit.
        while let Some((at, _)) = line.char_indices().nth(MAX_LINE_CHARS) {
            let (head, tail) = line.split_at(at);
            rows.push(head.to_owned());
            tokens.push(take_row_tokens(&mut rest, at));
            line_numbers.push(line_number);
            line = tail;
        }
        rows.push(line.to_owned());
        tokens.push(rest);
        line_numbers.push(line_number);
    }
    let max_cols = rows.iter().map(|row| display_cols(row)).max().unwrap_or(0);
    Preview::Text {
        bytes,
        lang,
        lossy,
        rows,
        tokens,
        line_numbers,
        max_cols,
        truncated,
    }
}

fn without_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// Continuation rows point to the same source line, with a blank gutter label.
pub fn preview_line_label(line_numbers: &[usize], row: usize) -> Option<usize> {
    let &line = line_numbers.get(row)?;
    (line_numbers[..row].last() != Some(&line)).then_some(line)
}

/// Removes the tokens of the first `at` bytes of a line and returns them; those left in `rest`
/// then count from `at`. A token across the cut is split.
fn take_row_tokens(rest: &mut Vec<Token>, at: usize) -> Vec<Token> {
    let mut row = Vec::new();
    rest.retain_mut(|token| {
        if token.range.start < at {
            row.push(Token {
                range: token.range.start..token.range.end.min(at),
                class: token.class,
            });
        }
        let keep = token.range.end > at;
        if keep {
            token.range = token.range.start.saturating_sub(at)..token.range.end - at;
        }
        keep
    });
    row
}

fn read_error(relative: &str, error: std::io::Error) -> String {
    t("project.read_error", "Could not read {path}: {error}")
        .replace("{error}", &error.to_string())
        .replace("{path}", relative)
}

fn image_extension(path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    IMAGE_EXTENSIONS
        .contains(&extension.as_str())
        .then_some(extension)
}

fn is_binary(raw: &[u8]) -> bool {
    raw[..raw.len().min(BINARY_PROBE)].contains(&0)
}

/// Reads and classifies `relative` under `root`. `Err` is a sentence for the UI.
pub fn load(root: &Path, relative: &str, limits: Limits) -> Result<Loaded, String> {
    let real = open_external::resolve_in(root, relative)?;
    let path = relative.to_owned();
    let read_error = |error| read_error(relative, error);
    let metadata = std::fs::metadata(&real).map_err(read_error)?;
    let bytes = metadata.len();
    if let Some(extension) = image_extension(&real) {
        let mut header = [0; 24];
        let image_size = (extension == "png")
            .then(|| File::open(&real).and_then(|mut file| file.read_exact(&mut header)))
            .and_then(Result::ok)
            .and_then(|()| png_size(&header));
        return Ok(Loaded {
            open: OpenFile::Image { path, bytes },
            data: None,
            image: Some(ImageFile {
                path: real,
                bytes,
                modified: metadata.modified().ok(),
            }),
            image_size,
        });
    }
    let mut file = File::open(&real).map_err(read_error)?;
    let mut probe = vec![0; BINARY_PROBE.min(bytes as usize)];
    file.read_exact(&mut probe).map_err(read_error)?;
    if is_binary(&probe) {
        return Ok(Loaded {
            open: OpenFile::Binary { path, bytes },
            data: None,
            image: None,
            image_size: None,
        });
    }
    let too_large = bytes > limits.max_bytes;
    let raw = if too_large {
        // A bounded read: at most the first lines, never more bytes than a whole file may have.
        let mut reader = BufReader::new(probe.as_slice().chain(file)).take(limits.max_bytes);
        let mut raw = Vec::new();
        let mut lines = 0;
        while lines < TOO_LARGE_LINES {
            if reader.read_until(b'\n', &mut raw).map_err(read_error)? == 0 {
                break;
            }
            lines += 1;
        }
        raw
    } else {
        let mut raw = probe;
        file.read_to_end(&mut raw).map_err(read_error)?;
        raw
    };
    let lossy = std::str::from_utf8(&raw).is_err();
    let text = match String::from_utf8(raw) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    };
    let data = FileData::new(&path, text, bytes, lossy, limits.highlight_max_lines);
    let lines = data.lines() as u32;
    let open = if too_large {
        OpenFile::TooLarge {
            path,
            bytes,
            shown_lines: lines,
        }
    } else {
        OpenFile::Text { path, lines }
    };
    Ok(Loaded {
        open,
        data: Some(data),
        image: None,
        image_size: None,
    })
}

/// `34 KB`, `1.5 MB`: sizes as the file header shows them.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 10.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `1,234`: a count with thousands separators.
pub fn grouped(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The `l` key's input: digits typed, Enter to go, Esc to cancel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoTo {
    digits: String,
}

/// What a key did to [`GoTo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoToKey {
    Typing,
    /// Enter with a number: go to this line (1-based, not yet clamped to the file).
    Go(u32),
    Cancel,
    /// A key the input ignores.
    Ignored,
}

/// Longest number typed: more digits than any file has lines.
const GOTO_DIGITS: usize = 9;

impl GoTo {
    pub fn text(&self) -> &str {
        &self.digits
    }

    /// `key` is the key name (`enter`, `escape`, `backspace`), `typed` the character it typed.
    pub fn key(&mut self, key: &str, typed: Option<&str>) -> GoToKey {
        match key {
            "escape" => GoToKey::Cancel,
            "enter" => match self.digits.parse::<u32>() {
                Ok(line) => GoToKey::Go(line),
                Err(_) => GoToKey::Cancel,
            },
            "backspace" => {
                self.digits.pop();
                GoToKey::Typing
            }
            _ => {
                match typed.filter(|text| text.len() == 1 && text.as_bytes()[0].is_ascii_digit()) {
                    Some(digit) => {
                        if self.digits.len() < GOTO_DIGITS {
                            self.digits.push_str(digit);
                        }
                        GoToKey::Typing
                    }
                    None => GoToKey::Ignored,
                }
            }
        }
    }
}

/// The 1-based line `line` clamped to a file of `lines` lines (at least 1).
pub fn clamp_line(line: u32, lines: u32) -> u32 {
    line.clamp(1, lines.max(1))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn lines_text_keeps_the_files_bytes_between_lines() {
        let data = FileData::new("a.txt", "a\r\n\tb\r\nc\n".to_owned(), 9, false, 100);
        assert_eq!(data.lines_text(0, 0), Some("a"));
        assert_eq!(data.lines_text(0, 1), Some("a\r\n\tb"));
        assert_eq!(data.lines_text(1, 2), Some("\tb\r\nc"));
        assert_eq!(data.lines_text(0, 3), None);
        assert_eq!(data.lines_text(2, 0), None);
    }

    #[test]
    fn copy_gives_the_exact_whole_file_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let long = format!("\u{feff}{}\r\nend\n", "x".repeat(PREVIEW_BYTES));
        fs::write(root.join("long.txt"), &long).unwrap();
        let limit = long.len() as u64;
        assert_eq!(read_for_copy(root, "long.txt", limit), Ok(long));
        assert_eq!(
            read_for_copy(root, "long.txt", limit - 1),
            Err(CopyError::TooLarge {
                bytes: limit,
                limit: limit - 1
            })
        );
        let mut late_nul = vec![b'a'; BINARY_PROBE];
        late_nul.push(0);
        fs::write(root.join("a.bin"), late_nul).unwrap();
        assert_eq!(read_for_copy(root, "a.bin", limit), Err(CopyError::Binary));
        fs::write(root.join("latin1.txt"), b"caf\xe9").unwrap();
        assert_eq!(
            read_for_copy(root, "latin1.txt", limit),
            Err(CopyError::NotUtf8)
        );
        assert!(matches!(
            read_for_copy(root, "gone.txt", limit),
            Err(CopyError::Read(_))
        ));
    }

    fn tok(range: Range<usize>, class: TokenClass) -> Token {
        Token { range, class }
    }

    fn span(range: Range<usize>, class: TokenClass) -> Span {
        Span { range, class }
    }

    #[test]
    fn row_spans_table() {
        use TokenClass::*;
        let long = "a".repeat(MAX_LINE_CHARS + 50);
        let mut cut_text = "a".repeat(MAX_LINE_CHARS);
        cut_text.push(ELLIPSIS);
        let cut_len = MAX_LINE_CHARS;
        // (name, line, tokens, expected text, expected spans)
        type Case<'a> = (&'a str, &'a str, Vec<Token>, &'a str, Vec<Span>);
        let cases: Vec<Case> = vec![
            ("empty", "", vec![], "", vec![]),
            (
                "no tokens is one plain span",
                "let x",
                vec![],
                "let x",
                vec![span(0..5, Plain)],
            ),
            (
                "tokens with plain gaps",
                "let x = 1;",
                vec![
                    tok(0..3, Keyword),
                    tok(8..9, Number),
                    tok(9..10, Punctuation),
                ],
                "let x = 1;",
                vec![
                    span(0..3, Keyword),
                    span(3..8, Plain),
                    span(8..9, Number),
                    span(9..10, Punctuation),
                ],
            ),
            (
                "neighbours of one class merge",
                "ab",
                vec![tok(0..1, String), tok(1..2, String)],
                "ab",
                vec![span(0..2, String)],
            ),
            (
                "a tab becomes spaces to the next stop and keeps its class",
                "a\t// c",
                vec![tok(1..6, Comment)],
                "a   // c",
                vec![span(0..1, Plain), span(1..8, Comment)],
            ),
            (
                "a leading tab is a full stop",
                "\tx",
                vec![],
                "    x",
                vec![span(0..5, Plain)],
            ),
            (
                "a control character shows as a dot",
                "a\u{1b}b",
                vec![],
                "a·b",
                vec![span(0..4, Plain)],
            ),
            (
                "multi-byte text: ranges follow bytes, spans follow the output",
                "é = ü",
                vec![tok(0..2, Type), tok(5..7, String)],
                "é = ü",
                vec![span(0..2, Type), span(2..5, Plain), span(5..7, String)],
            ),
            (
                "a token past the end of the line is ignored",
                "ab",
                vec![tok(0..1, Keyword), tok(7..9, Comment)],
                "ab",
                vec![span(0..1, Keyword), span(1..2, Plain)],
            ),
            (
                "a long line is cut with an ellipsis as a comment",
                &long,
                vec![tok(0..long.len(), String)],
                &cut_text,
                vec![
                    span(0..cut_len, String),
                    span(cut_len..cut_len + ELLIPSIS.len_utf8(), Comment),
                ],
            ),
        ];
        for (name, line, tokens, text, spans) in cases {
            let row = row_spans(line, &tokens);
            assert_eq!(row.text, text, "{name}: text");
            assert_eq!(row.spans, spans, "{name}: spans");
            // The spans always tile the text exactly.
            let mut end = 0;
            for span in &row.spans {
                assert_eq!(span.range.start, end, "{name}: gap");
                assert!(
                    row.text.is_char_boundary(span.range.end),
                    "{name}: boundary"
                );
                end = span.range.end;
            }
            assert_eq!(end, row.text.len(), "{name}: coverage");
        }
    }

    #[test]
    fn a_line_of_exactly_the_limit_is_not_cut() {
        let line = "b".repeat(MAX_LINE_CHARS);
        let row = row_spans(&line, &[]);
        assert_eq!(row.text, line);
        assert_eq!(cut_line(&line), line);
        let longer = format!("{line}c");
        assert_eq!(cut_line(&longer), line);
        assert!(row_spans(&longer, &[]).text.ends_with(ELLIPSIS));
        let wide = "é".repeat(MAX_LINE_CHARS + 5);
        assert_eq!(cut_line(&wide).chars().count(), MAX_LINE_CHARS);
    }

    #[test]
    fn display_cols_counts_tabs_cuts_and_wide_text() {
        assert_eq!(display_cols(""), 0);
        assert_eq!(display_cols("abc"), 3);
        assert_eq!(display_cols("\tab"), TAB_COLS + 2);
        assert_eq!(display_cols("a\tb"), TAB_COLS + 1);
        assert_eq!(display_cols("éé"), 2);
        assert_eq!(display_cols(&"x".repeat(5000)), MAX_LINE_CHARS + 1);
        assert_eq!(display_cols(&"é".repeat(5000)), MAX_LINE_CHARS + 1);
    }

    #[test]
    fn lines_are_split_without_their_endings() {
        let data = FileData::new("a.txt", "one\r\ntwo\n\nlast".into(), 14, false, 100);
        assert_eq!(data.lines(), 4);
        let lines: Vec<_> = (0..4).map(|n| data.line(n).unwrap()).collect();
        assert_eq!(lines, ["one", "two", "", "last"]);
        assert_eq!(data.line(4), None);
        // A final newline does not make an extra empty line.
        let data = FileData::new("a.txt", "x\ny\n".into(), 4, false, 100);
        assert_eq!(data.lines(), 2);
        assert_eq!(
            FileData::new("a.txt", String::new(), 0, false, 100).lines(),
            0
        );
        assert_eq!(data.max_cols, 1);
    }

    #[test]
    fn highlight_follows_the_language_and_the_line_cap() {
        let source = "/* a\nb */ fn x() {}\n".repeat(300);
        let data = FileData::new("lib.rs", source.clone(), 1, false, 10_000);
        assert!(data.checkpoints.is_some());
        assert_eq!(data.language_name(), "Rust");
        // Line 600 is the start of a block comment's second line: it needs the checkpoint state.
        let rows = data.tokens(301, 1);
        assert_eq!(rows[0][0].class, TokenClass::Comment);
        assert_eq!(rows.len(), 1);

        let plain = FileData::new("lib.rs", source, 1, false, 10);
        assert!(plain.checkpoints.is_none());
        assert_eq!(plain.plain_reason, Some("too many lines to highlight"));
        assert!(plain.tokens(0, 5).is_empty());
        let txt = FileData::new("notes.txt", "fn".into(), 2, false, 10);
        assert!(txt.checkpoints.is_none() && txt.plain_reason.is_none());
        assert_eq!(txt.language_name(), "Plain text");
    }

    #[test]
    fn go_to_takes_digits_and_ignores_the_rest() {
        let mut goto = GoTo::default();
        assert_eq!(goto.key("enter", None), GoToKey::Cancel);
        assert_eq!(goto.key("4", Some("4")), GoToKey::Typing);
        assert_eq!(goto.key("a", Some("a")), GoToKey::Ignored);
        assert_eq!(goto.key("2", Some("2")), GoToKey::Typing);
        assert_eq!(goto.text(), "42");
        assert_eq!(goto.key("backspace", None), GoToKey::Typing);
        assert_eq!(goto.text(), "4");
        assert_eq!(goto.key("enter", None), GoToKey::Go(4));
        assert_eq!(goto.key("escape", None), GoToKey::Cancel);
        for _ in 0..20 {
            goto.key("9", Some("9"));
        }
        assert_eq!(goto.text().len(), GOTO_DIGITS);
        assert_eq!(clamp_line(0, 10), 1);
        assert_eq!(clamp_line(99, 10), 10);
        assert_eq!(clamp_line(5, 0), 1);
    }

    #[test]
    fn png_size_reads_the_header_only() {
        let mut header = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        header.extend([0, 0, 0, 13]);
        header.extend(b"IHDR");
        header.extend(640u32.to_be_bytes());
        header.extend(480u32.to_be_bytes());
        assert_eq!(png_size(&header), Some((640, 480)));
        assert_eq!(png_size(&header[..23]), None);
        header[1] = b'X';
        assert_eq!(png_size(&header), None);
    }

    #[test]
    fn sizes_and_counts_read_well() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(34 * 1024), "34 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(48 * 1024 * 1024), "48 MB");
        assert_eq!(grouped(7), "7");
        assert_eq!(grouped(1234), "1,234");
        assert_eq!(grouped(1234567), "1,234,567");
    }

    fn limits() -> Limits {
        Limits::from_knobs(1, 1000)
    }

    #[test]
    fn preview_shows_at_most_the_first_200_kb() {
        let limit = PREVIEW_BYTES;
        for extra in ["", "ignored"] {
            let prefix = "a".repeat(limit);
            let raw = format!("{prefix}{extra}");
            let bytes = raw.len() as u64;
            let preview = preview_from_bytes(
                "long.txt",
                bytes,
                &raw.as_bytes()[..raw.len().min(limit + 1)],
            );
            assert_eq!(preview.bytes(), bytes);
            let Preview::Text {
                rows, truncated, ..
            } = preview
            else {
                panic!("expected text");
            };
            assert_eq!(truncated, !extra.is_empty());
            assert_eq!(rows.concat(), prefix);
        }

        let prefix = "a".repeat(limit - 1);
        let raw = format!("{prefix}é");
        let Preview::Text {
            rows,
            truncated,
            lossy,
            ..
        } = preview_from_bytes("long.txt", raw.len() as u64, raw.as_bytes())
        else {
            panic!("expected text at a split UTF-8 character");
        };
        assert!(truncated);
        assert!(!lossy);
        assert_eq!(rows.concat(), prefix);
    }

    #[test]
    fn preview_uses_the_full_readers_binary_probe_and_handles_non_utf8() {
        assert!(matches!(
            preview_from_bytes("file.txt", 6, b"text\0\n"),
            Preview::Binary { bytes: 6 }
        ));
        let mut beyond_probe = vec![b'x'; BINARY_PROBE];
        beyond_probe.push(0);
        assert!(!is_binary(&beyond_probe));
        assert!(matches!(
            preview_from_bytes("file.txt", 5, b"text\xff"),
            Preview::Text { rows, lossy: true, .. } if rows == ["text�"]
        ));

        let raw = "plain text\r\n\twith cafés\r";
        assert!(matches!(
            preview_from_bytes("file.txt", raw.len() as u64, raw.as_bytes()),
            Preview::Text { rows, truncated: false, lossy: false, .. }
                if rows == ["plain text", "\twith cafés"]
        ));
    }

    #[test]
    fn preview_line_numbers_follow_source_lines_across_wrapped_rows() {
        let long = "x".repeat(MAX_LINE_CHARS + 5);
        let raw = format!("one\n{long}\n\nlast\n");
        let preview = preview_from_bytes("wrapped.rs", raw.len() as u64, raw.as_bytes());
        assert_eq!(preview.language_name(), Some("Rust"));
        let Preview::Text {
            rows, line_numbers, ..
        } = preview
        else {
            panic!("expected text");
        };
        assert_eq!(rows.len(), 5);
        assert_eq!(line_numbers, [1, 2, 2, 3, 4]);
        let labels: Vec<_> = (0..rows.len())
            .map(|row| preview_line_label(&line_numbers, row))
            .collect();
        assert_eq!(labels, [Some(1), Some(2), None, Some(3), Some(4)]);
    }

    #[test]
    fn previews_detect_shebangs_and_use_plain_text_for_empty_files() {
        let script = b"#!/usr/bin/env python3\nprint('hi')\n";
        let preview = preview_from_bytes("script", script.len() as u64, script);
        assert_eq!(preview.language_name(), Some("Python"));
        let empty = preview_from_bytes("empty", 0, b"");
        assert_eq!(empty.bytes(), 0);
        assert_eq!(empty.language_name(), Some("Plain text"));
        assert!(matches!(empty, Preview::Text { rows, .. } if rows.is_empty()));
    }

    #[test]
    fn preview_rows_carry_the_tokens_of_their_language() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("// {}", "x".repeat(MAX_LINE_CHARS));
        fs::write(dir.path().join("a.rs"), format!("fn a() {{}}\n{long}\n")).unwrap();
        let Preview::Text { rows, tokens, .. } = load_preview(dir.path(), "a.rs").unwrap() else {
            panic!("expected text");
        };
        assert_eq!(tokens.len(), rows.len());
        assert_eq!(
            tokens[0][0],
            Token {
                range: 0..2,
                class: TokenClass::Keyword
            }
        );
        // A comment cut by the wrap stays a comment on both rows.
        for (row, tokens) in rows.iter().zip(&tokens).skip(1) {
            assert_eq!(
                tokens,
                &[Token {
                    range: 0..row.len(),
                    class: TokenClass::Comment
                }]
            );
        }
    }

    #[test]
    fn load_classifies_text_binary_image_and_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("a.bin"), [1u8, 0, 2]).unwrap();
        fs::write(root.join("pic.PNG"), [0x89, b'P', b'N', b'G']).unwrap();
        fs::write(
            root.join("logo.svg"),
            "<svg xmlns='http://www.w3.org/2000/svg'/>",
        )
        .unwrap();
        fs::write(root.join("bad.txt"), [b'o', b'k', 0xff, b'\n']).unwrap();
        // 40,000 short lines: above the byte limit used below, so only the line cap stops it.
        let huge = "ab\n".repeat(40_000);
        let small = Limits {
            max_bytes: 64 * 1024,
            highlight_max_lines: 1000,
        };
        assert!(huge.len() as u64 > small.max_bytes);
        fs::write(root.join("huge.log"), &huge).unwrap();
        // Long lines: the byte limit stops the read before the line cap does.
        let wide = "x".repeat(99) + "\n";
        fs::write(root.join("wide.log"), wide.repeat(2000)).unwrap();

        let text = load(root, "a.rs", limits()).unwrap();
        assert_eq!(
            text.open,
            OpenFile::Text {
                path: "a.rs".into(),
                lines: 1
            }
        );
        assert!(text.data.unwrap().checkpoints.is_some());

        let binary = load(root, "a.bin", limits()).unwrap();
        assert_eq!(
            binary.open,
            OpenFile::Binary {
                path: "a.bin".into(),
                bytes: 3
            }
        );
        assert!(binary.data.is_none());

        // PNG and SVG are images by extension (case does not matter), never read as text.
        for name in ["pic.PNG", "logo.svg"] {
            let image = load(root, name, limits()).unwrap();
            assert!(matches!(image.open, OpenFile::Image { .. }), "{name}");
            assert!(image.image.is_some() && image.data.is_none(), "{name}");
        }

        let lossy = load(root, "bad.txt", limits()).unwrap();
        assert!(lossy.data.unwrap().lossy);

        let large = load(root, "huge.log", small).unwrap();
        let OpenFile::TooLarge {
            bytes, shown_lines, ..
        } = large.open
        else {
            panic!("not too large")
        };
        assert_eq!(bytes, huge.len() as u64);
        assert_eq!(shown_lines as usize, TOO_LARGE_LINES);
        assert_eq!(large.data.unwrap().lines(), TOO_LARGE_LINES);

        let capped = load(root, "wide.log", small).unwrap();
        let OpenFile::TooLarge { shown_lines, .. } = capped.open else {
            panic!("not too large")
        };
        assert_eq!(shown_lines as u64, small.max_bytes / 100 + 1);
        let data = capped.data.unwrap();
        assert!(data.text.len() as u64 <= small.max_bytes);
    }

    #[test]
    fn image_slot_releases_the_copy_that_is_no_longer_shown() {
        fn drawn(slot: &mut ImageSlot<u32>, new: u32) -> u32 {
            *slot.draw(|| new).unwrap().1
        }
        let version = |path: &str, bytes: u64| {
            Some(ImageFile {
                path: path.into(),
                bytes,
                modified: None,
            })
        };
        let released = |path: &str| Some(PathBuf::from(path));
        let mut slot = ImageSlot::default();

        assert_eq!(slot.set(version("a.png", 1)), None);
        assert_eq!(drawn(&mut slot, 1), 1);
        // Later frames and the same version keep the cache.
        assert_eq!(drawn(&mut slot, 2), 1);
        assert_eq!(slot.set(version("a.png", 1)), None);
        assert_eq!(slot.cache(), Some(&1));
        // Another file opened.
        assert_eq!(slot.set(version("b.png", 1)), released("a.png"));
        assert_eq!(drawn(&mut slot, 3), 3);
        // Changed on disk.
        assert_eq!(slot.set(version("b.png", 2)), released("b.png"));
        assert_eq!(drawn(&mut slot, 4), 4);
        // Off screen or removed: still the open file, loaded again when drawn.
        assert_eq!(slot.release(), released("b.png"));
        assert_eq!(slot.release(), None);
        assert!(slot.file().is_some());
        assert_eq!(drawn(&mut slot, 5), 5);
        // Closed.
        assert_eq!(slot.set(None), released("b.png"));
        assert!(slot.draw(|| 6).is_none());
        // Never drawn, so there is nothing to release.
        assert_eq!(slot.set(version("a.png", 1)), None);
        assert_eq!(slot.set(None), None);
    }

    #[test]
    fn load_tells_a_rewritten_image_from_the_one_on_screen() {
        fn image(root: &Path) -> Result<Option<ImageFile>, String> {
            Ok(load(root, "a.svg", limits())?.image)
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("a.svg");
        fs::write(&path, "<svg/>").unwrap();
        let first = image(root).unwrap();
        assert_eq!(image(root).unwrap(), first);
        fs::write(&path, "<svg></svg>").unwrap();
        assert_ne!(image(root).unwrap(), first);
        fs::remove_file(&path).unwrap();
        assert!(image(root).is_err());
    }

    #[test]
    fn load_refuses_a_path_outside_the_root_and_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path(), "../x", limits()).is_err());
        assert!(load(dir.path(), "missing.rs", limits()).is_err());
        // An empty file is text with no lines, and a file shorter than the probe works.
        fs::write(dir.path().join("e.txt"), "").unwrap();
        let empty = load(dir.path(), "e.txt", limits()).unwrap();
        assert_eq!(
            empty.open,
            OpenFile::Text {
                path: "e.txt".into(),
                lines: 0
            }
        );
    }
}
