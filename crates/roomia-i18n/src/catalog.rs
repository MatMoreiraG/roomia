//! Source scanner and validation helpers for translation catalogs.
//!
//! Scans the workspace Rust sources for `t(key, english)` calls, generates the English template
//! TOML, and checks language files under `lang/` against the scanned keys.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const EN_HEADER: &str = "\
# Generated from the English texts in the roomia source. Do not edit by hand.
# Regenerate with: cargo run -p roomia-i18n --example catalog -- site/translations/en.toml
# Translators: copy this file to crates/roomia-i18n/lang/<code>.toml (see docs/translations.md).

";

/// Result of scanning the workspace source for `t(key, english)` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanResult {
    /// Unique `key -> english` entries found in the source, sorted by key.
    pub entries: BTreeMap<String, String>,
    /// Keys used with more than one distinct English text.
    pub conflicts: Vec<String>,
}

/// Validation findings for one language file against the scanned English entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageCheck {
    /// Language code, such as `"pt-BR"`.
    pub code: String,
    /// Fatal problems: non-string values, empty translations, or differing placeholders.
    pub problems: Vec<String>,
    /// Keys present in the language file that no longer appear in the source.
    pub stale: Vec<String>,
    /// Number of scanned English keys missing from this language file.
    pub missing: usize,
    /// Total number of scanned English keys.
    pub total: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Ident(String),
    Str(String),
    Punct(char),
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn app_src_dir() -> PathBuf {
    manifest_dir().join("../../app/roomia-app/src")
}

fn lang_dir() -> PathBuf {
    manifest_dir().join("lang")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("could not read {}: {error}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("directory entry in {}: {error}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Scan a single Rust source string for `t("key", "english")` calls.
#[must_use]
pub fn scan_calls(source: &str) -> Vec<(String, String)> {
    let tokens = tokenize(source);
    let mut calls = Vec::new();
    let mut i = 0;
    while i + 4 < tokens.len() {
        let preceded_by_dot = i > 0 && tokens[i - 1] == Token::Punct('.');
        if !preceded_by_dot
            && matches!(&tokens[i], Token::Ident(name) if name == "t")
            && tokens[i + 1] == Token::Punct('(')
            && let Token::Str(key) = &tokens[i + 2]
            && tokens[i + 3] == Token::Punct(',')
            && let Token::Str(english) = &tokens[i + 4]
        {
            calls.push((key.clone(), english.clone()));
            i += 5;
            continue;
        }
        i += 1;
    }
    calls
}

fn tokenize(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];

        // Line comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Nested block comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literal: r"..." or r#"..."#.
        if b == b'r'
            && i + 1 < len
            && (bytes[i + 1] == b'"' || bytes[i + 1] == b'#')
            && let Some((text, next)) = parse_raw_string(source, i)
        {
            tokens.push(Token::Str(text));
            i = next;
            continue;
        }

        // Normal string literal.
        if b == b'"' {
            let (text, next) = parse_string(source, i);
            tokens.push(Token::Str(text));
            i = next;
            continue;
        }

        // Character literal (not a lifetime).
        if b == b'\'' {
            if let Some(next) = skip_char_literal(bytes, i) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }

        // Identifier.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token::Ident(source[start..i].to_owned()));
            continue;
        }

        if matches!(b, b'(' | b')' | b',' | b'.') {
            tokens.push(Token::Punct(b as char));
        }

        i += 1;
    }

    tokens
}

fn parse_raw_string(source: &str, start: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = start + 1;
    let mut hashes = 0usize;
    while i < len && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= len || bytes[i] != b'"' {
        return None;
    }
    i += 1;
    let content_start = i;
    while i < len {
        if bytes[i] == b'"' {
            let mut matched = 0;
            while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return Some((source[content_start..i].to_owned(), i + 1 + hashes));
            }
        }
        i += 1;
    }
    None
}

fn parse_string(source: &str, start: usize) -> (String, usize) {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = start + 1;
    let mut out = String::new();

    while i < len {
        let b = bytes[i];
        if b == b'"' {
            return (out, i + 1);
        }
        if b == b'\\' {
            i += 1;
            if i >= len {
                break;
            }
            match bytes[i] {
                b'"' => {
                    out.push('"');
                    i += 1;
                }
                b'\\' => {
                    out.push('\\');
                    i += 1;
                }
                b'n' => {
                    out.push('\n');
                    i += 1;
                }
                b't' => {
                    out.push('\t');
                    i += 1;
                }
                b'r' => {
                    out.push('\r');
                    i += 1;
                }
                b'\'' => {
                    out.push('\'');
                    i += 1;
                }
                b'0' => {
                    out.push('\0');
                    i += 1;
                }
                b'u' if i + 1 < len && bytes[i + 1] == b'{' => {
                    i += 2;
                    let hex_start = i;
                    while i < len && bytes[i] != b'}' {
                        i += 1;
                    }
                    let hex: String = source[hex_start..i]
                        .chars()
                        .filter(|&ch| ch != '_')
                        .collect();
                    if let Ok(code) = u32::from_str_radix(&hex, 16)
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                    }
                    if i < len && bytes[i] == b'}' {
                        i += 1;
                    }
                }
                b'\n' => {
                    i += 1;
                    while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
                        i += 1;
                    }
                }
                b'\r' if i + 1 < len && bytes[i + 1] == b'\n' => {
                    i += 2;
                    while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
                        i += 1;
                    }
                }
                other => {
                    out.push('\\');
                    out.push(other as char);
                    i += 1;
                }
            }
            continue;
        }
        let ch = source[i..].chars().next().expect("valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, i)
}

fn skip_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut i = start + 2;
        while i < len && bytes[i] != b'\'' && bytes[i] != b'\n' {
            i += 1;
        }
        if i < len && bytes[i] == b'\'' {
            return Some(i + 1);
        }
        return None;
    }
    // Single-byte or multi-byte char literal: find the next byte after one UTF-8 char.
    let mut i = start + 1;
    let first = bytes[i];
    let width = if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else {
        4
    };
    i += width;
    if i < len && bytes[i] == b'\'' {
        Some(i + 1)
    } else {
        None
    }
}

fn toml_string(text: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < '\u{20}' || c == '\u{7f}' => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Format scanned English entries as a flat TOML translation template.
#[must_use]
pub fn generate_en_toml(entries: &BTreeMap<String, String>) -> String {
    let mut out = String::from(EN_HEADER);
    for (key, text) in entries {
        out.push_str(&toml_string(key));
        out.push_str(" = ");
        out.push_str(&toml_string(text));
        out.push('\n');
    }
    out
}

/// Write the generated English TOML template to `path`, creating parent directories as needed.
pub fn write_en_toml(path: &Path, entries: &BTreeMap<String, String>) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let content = generate_en_toml(entries);
    fs::write(path, content).map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Scan `app/roomia-app/src` and the core files that call `t(...)`.
pub fn scan_workspace() -> Result<ScanResult, String> {
    let mut files = Vec::new();
    collect_rs_files(&app_src_dir(), &mut files)?;
    files.push(manifest_dir().join("../roomia-core/src/leader_usage.rs"));
    files.push(manifest_dir().join("../roomia-core/src/realtime.rs"));
    files.push(manifest_dir().join("../roomia-core/src/room_data.rs"));
    files.push(manifest_dir().join("../roomia-core/src/updates.rs"));
    files.sort();

    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    let mut first_seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut conflicts = Vec::new();

    for path in files {
        let source = fs::read_to_string(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        for (key, english) in scan_calls(&source) {
            if let Some(existing) = entries.get(&key) {
                if existing != &english {
                    conflicts.push(format!(
                        "{key}: {existing:?} (in {}) vs {english:?} (in {})",
                        first_seen[&key].display(),
                        path.display()
                    ));
                }
            } else {
                entries.insert(key.clone(), english);
                first_seen.insert(key, path.clone());
            }
        }
    }

    Ok(ScanResult { entries, conflicts })
}

/// Extract named `{placeholder}` tokens from a translation string.
#[must_use]
pub fn placeholders(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                continue;
            }
            let mut name = String::new();
            for inner in chars.by_ref() {
                if inner == '}' {
                    if !name.is_empty() {
                        found.insert(name);
                    }
                    break;
                }
                name.push(inner);
            }
        } else if ch == '}' && chars.peek() == Some(&'}') {
            chars.next();
        }
    }
    found
}

/// Validate a parsed language table against scanned English entries.
#[must_use]
pub fn check_table(
    code: &str,
    table: &toml::Table,
    entries: &BTreeMap<String, String>,
) -> LanguageCheck {
    let mut problems = Vec::new();
    let mut stale = Vec::new();

    for (key, value) in table {
        let Some(text) = value.as_str() else {
            problems.push(format!("  {key}: value must be a string"));
            continue;
        };
        if text.trim().is_empty() {
            problems.push(format!("  {key}: translation is empty"));
            continue;
        }
        let Some(en_value) = entries.get(key) else {
            stale.push(key.clone());
            continue;
        };
        let expected_ph = placeholders(en_value);
        let actual_ph = placeholders(text);
        if expected_ph != actual_ph {
            problems.push(format!(
                "  {key}: placeholders differ (expected {expected_ph:?}, got {actual_ph:?})"
            ));
        }
    }

    let missing = entries
        .keys()
        .filter(|key| !table.contains_key(*key))
        .count();

    LanguageCheck {
        code: code.to_owned(),
        problems,
        stale,
        missing,
        total: entries.len(),
    }
}

/// Validate every non-English language file registered in [`crate::CODES`].
pub fn check_languages(entries: &BTreeMap<String, String>) -> Result<Vec<LanguageCheck>, String> {
    let mut results = Vec::new();
    for &code in crate::CODES {
        if code == "en" {
            continue;
        }
        let path = lang_dir().join(format!("{code}.toml"));
        let raw = fs::read_to_string(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        let table: toml::Table = toml::from_str(&raw)
            .map_err(|error| format!("{code}.toml is invalid TOML: {error}"))?;
        results.push(check_table(code, &table, entries));
    }
    Ok(results)
}
