//! Coverage and fact-check numbers for the vault.
//!
//! Three independent pieces, all pure over their inputs:
//!
//! - [`coverage`] compares an [`Inventory`] with the notes: per kind, how many expected notes are
//!   `written`, `brief`, `stub` or missing. Covered means `written` + `brief`, never `stub`.
//! - [`fact_check`] reads the prose of one note (never its front matter, generated regions or
//!   fenced code) and reports inline-code identifiers, paths and sections that the inventory does
//!   not know. A caller may pass a probe (for example `git grep -F -q`) for names the inventory
//!   does not hold, such as external crates.
//! - [`scan_secrets`] finds likely secrets and reports only their kind and line.

// Ingest redaction and the CLI `coverage` command use this module; `fact_check` waits for lint.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::Result;

use super::{
    Vault,
    inventory::{Inventory, ScreenKind},
    lint::list_markdown,
    note::{Note, frontmatter_range},
    schema::{Kind, Source, title_for},
};

// ---------------------------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------------------------

/// What sort of secret a line seems to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub enum SecretKind {
    /// `sk-ant-...`
    AnthropicKey,
    /// `sk-...` (OpenAI style and the like).
    ApiKey,
    /// `ghp_...`, `gho_...`, `github_pat_...`.
    GithubToken,
    /// `AKIA` followed by 16 upper-case letters or digits.
    AwsKey,
    /// `xoxb-...`, `xoxp-...`.
    SlackToken,
    /// `-----BEGIN ... PRIVATE KEY-----`.
    PrivateKey,
    /// A long hex or base64 run on a line that talks about a token, key, secret or password.
    LongToken,
}

impl SecretKind {
    /// A short stable name, safe to print.
    pub fn name(self) -> &'static str {
        match self {
            Self::AnthropicKey => "anthropic-key",
            Self::ApiKey => "api-key",
            Self::GithubToken => "github-token",
            Self::AwsKey => "aws-key",
            Self::SlackToken => "slack-token",
            Self::PrivateKey => "private-key",
            Self::LongToken => "long-token",
        }
    }
}

/// A likely secret: its kind and the 1-based line. The secret itself is never kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct Finding {
    pub kind: SecretKind,
    pub line: usize,
}

const KEYWORDS: [&str; 6] = ["token", "key", "secret", "password", "passwd", "credential"];
/// The shortest hex or base64 run taken for a token.
const LONG_TOKEN: usize = 32;

/// Finds likely secrets in `text`, at most one finding per kind and line, in line order.
/// The result holds kinds and line numbers only.
pub fn scan_secrets(text: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let mut kinds = BTreeSet::new();
        scan_line(line, &mut kinds);
        out.extend(kinds.into_iter().map(|kind| Finding {
            kind,
            line: index + 1,
        }));
    }
    out
}

fn scan_line(line: &str, kinds: &mut BTreeSet<SecretKind>) {
    if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
        kinds.insert(SecretKind::PrivateKey);
    }
    // (prefix, minimum characters after it, kind). `sk-ant-` is tried before `sk-`.
    const PREFIXES: [(&str, usize, SecretKind); 8] = [
        ("sk-ant-", 8, SecretKind::AnthropicKey),
        ("sk-", 20, SecretKind::ApiKey),
        ("ghp_", 20, SecretKind::GithubToken),
        ("gho_", 20, SecretKind::GithubToken),
        ("ghs_", 20, SecretKind::GithubToken),
        ("github_pat_", 20, SecretKind::GithubToken),
        ("xoxb-", 10, SecretKind::SlackToken),
        ("xoxp-", 10, SecretKind::SlackToken),
    ];
    for (prefix, min, kind) in PREFIXES {
        // `sk-ant-` keys also start with `sk-`; name them once.
        if kind == SecretKind::ApiKey && kinds.contains(&SecretKind::AnthropicKey) {
            continue;
        }
        if prefixed_run(line, prefix, min) {
            kinds.insert(kind);
        }
    }
    let bytes = line.as_bytes();
    for (at, _) in line.match_indices("AKIA") {
        let run = bytes[at + 4..]
            .iter()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            .count();
        if run >= 16 && boundary_before(bytes, at) {
            kinds.insert(SecretKind::AwsKey);
        }
    }
    let lower = line.to_ascii_lowercase();
    // A known prefix already names the secret; the generic check is for the rest.
    if kinds.is_empty() && KEYWORDS.iter().any(|word| lower.contains(word)) && has_long_token(line)
    {
        kinds.insert(SecretKind::LongToken);
    }
}

fn boundary_before(bytes: &[u8], at: usize) -> bool {
    at == 0 || !bytes[at - 1].is_ascii_alphanumeric()
}

/// Whether `prefix` starts a word and is followed by at least `min` token characters.
fn prefixed_run(line: &str, prefix: &str, min: usize) -> bool {
    let bytes = line.as_bytes();
    line.match_indices(prefix).any(|(at, _)| {
        boundary_before(bytes, at)
            && bytes[at + prefix.len()..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count()
                >= min
    })
}

/// A run of at least [`LONG_TOKEN`] hex or base64 characters that mixes letters and digits
/// (so prose words and plain numbers do not count).
fn has_long_token(line: &str) -> bool {
    line.split(|c: char| {
        !(c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '\\' | '=' | '_' | '-'))
    })
    .any(|run| {
        run.len() >= LONG_TOKEN
            && !looks_like_path(run)
            && run.bytes().any(|b| b.is_ascii_digit())
            && run.bytes().any(|b| b.is_ascii_alphabetic())
            && run
                .bytes()
                .filter(|b| matches!(b, b'/' | b'\\' | b'-' | b'_'))
                .count()
                * 4
                < run.len()
    })
}

/// Two or more digit-free segments between slashes (either kind): a file path, not base64.
fn looks_like_path(run: &str) -> bool {
    run.split(['/', '\\'])
        .filter(|part| part.len() >= 2 && !part.bytes().any(|b| b.is_ascii_digit()))
        .count()
        >= 2
}

/// Replaces every line [`scan_secrets`] flags with `[redacted: <kind>]`, keeping the line
/// count; the secret itself is never kept. Used at ingest before anything is committed.
pub fn redact_secrets(text: &str) -> String {
    let mut kinds: BTreeMap<usize, BTreeSet<SecretKind>> = BTreeMap::new();
    for finding in scan_secrets(text) {
        kinds.entry(finding.line).or_default().insert(finding.kind);
    }
    if kinds.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split_inclusive('\n').enumerate() {
        match kinds.get(&(index + 1)) {
            Some(kinds) => {
                let names: Vec<&str> = kinds.iter().map(|kind| kind.name()).collect();
                out.push_str("[redacted: ");
                out.push_str(&names.join(", "));
                out.push(']');
                if line.ends_with('\n') {
                    out.push('\n');
                }
            }
            None => out.push_str(line),
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Coverage
// ---------------------------------------------------------------------------------------------

/// Coverage of one kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KindCoverage {
    pub kind: Kind,
    /// Things the inventory lists for this kind.
    pub expected: usize,
    pub written: usize,
    pub brief: usize,
    /// Notes that exist but are `stub` (or carry no status).
    pub stub: usize,
    /// Names with no note, or only a `removed` one, sorted.
    pub missing: Vec<String>,
}

impl KindCoverage {
    /// `written` + `brief`.
    pub fn covered(&self) -> usize {
        self.written + self.brief
    }

    /// Covered share of expected, 0.0 to 1.0; a kind with nothing expected is fully covered.
    pub fn ratio(&self) -> f64 {
        if self.expected == 0 {
            1.0
        } else {
            self.covered() as f64 / self.expected as f64
        }
    }
}

/// Coverage of the inventory by notes, for the kinds the inventory can list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoverageReport {
    pub kinds: Vec<KindCoverage>,
}

impl CoverageReport {
    pub fn expected(&self) -> usize {
        self.kinds.iter().map(|k| k.expected).sum()
    }

    pub fn covered(&self) -> usize {
        self.kinds.iter().map(KindCoverage::covered).sum()
    }

    pub fn missing(&self) -> usize {
        self.kinds.iter().map(|k| k.missing.len()).sum()
    }

    /// Overall covered share, 0.0 to 1.0.
    pub fn ratio(&self) -> f64 {
        match self.expected() {
            0 => 1.0,
            total => self.covered() as f64 / total as f64,
        }
    }

    /// Whether `--strict` passes: nothing missing and the covered share at least `min`.
    pub fn meets(&self, min: f64) -> bool {
        self.missing() == 0 && self.ratio() >= min
    }
}

/// The kind a note is filed under by its own `type`, ignoring the legacy names.
pub(super) fn native_kind(note: &Note) -> Option<Kind> {
    let ty = note.note_type()?;
    Kind::ALL.into_iter().find(|kind| kind.name() == ty)
}

/// Compares `inventory` with `notes` (`(vault-relative path, note)` pairs).
///
/// Files and modules are matched by the note's `path` property; commands, settings, screens,
/// programs and agents by the note's file stem against the name [`title_for`] gives them,
/// case-insensitively. A `removed` note covers nothing.
pub fn coverage(inventory: &Inventory, notes: &[(String, Note)]) -> CoverageReport {
    // kind -> key -> best status seen for that key.
    let mut seen: BTreeMap<Kind, BTreeMap<String, Rank>> = BTreeMap::new();
    for (rel, note) in notes {
        let Some(kind) = native_kind(note) else {
            continue;
        };
        let key = match kind {
            Kind::File | Kind::Module => note.field("path").map(str::to_owned),
            _ => Path::new(rel)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_lowercase),
        };
        let Some(key) = key else { continue };
        let rank = Rank::of(note.status());
        let slot = seen.entry(kind).or_default().entry(key).or_insert(rank);
        *slot = (*slot).max(rank);
    }

    let mut expected: BTreeMap<Kind, Vec<(String, String)>> = BTreeMap::new();
    let mut want = |kind: Kind, name: String, key: String| {
        expected.entry(kind).or_default().push((name, key));
    };
    for file in &inventory.files {
        want(Kind::File, file.path.clone(), file.path.clone());
    }
    for module in &inventory.modules {
        want(Kind::Module, module.path.clone(), module.path.clone());
    }
    for command in &inventory.commands {
        let title = title_for(Kind::Command, &Source::Command(&command.name));
        want(Kind::Command, command.name.clone(), title.to_lowercase());
    }
    for table in &inventory.settings {
        let title = title_for(
            Kind::Setting,
            &Source::Setting {
                table: &table.table,
                file: &table.file,
            },
        );
        want(Kind::Setting, title.clone(), title.to_lowercase());
    }
    for screen in &inventory.screens {
        let title = title_for(
            Kind::Screen,
            &Source::Screen {
                label: &screen.name,
                dialog: screen.kind == ScreenKind::Dialog,
            },
        );
        want(Kind::Screen, title.clone(), title.to_lowercase());
    }
    for program in &inventory.programs {
        let title = title_for(Kind::Program, &Source::Name(&program.name));
        want(Kind::Program, program.name.clone(), title.to_lowercase());
    }
    for agent in &inventory.agents {
        let title = title_for(Kind::Agent, &Source::Name(&agent.id));
        want(Kind::Agent, agent.id.clone(), title.to_lowercase());
    }

    let mut report = CoverageReport::default();
    for (kind, mut items) in expected {
        items.sort();
        items.dedup();
        let have = seen.get(&kind);
        let mut row = KindCoverage {
            kind,
            expected: items.len(),
            written: 0,
            brief: 0,
            stub: 0,
            missing: Vec::new(),
        };
        for (name, key) in items {
            match have.and_then(|map| map.get(&key)) {
                Some(Rank::Written) => row.written += 1,
                Some(Rank::Brief) => row.brief += 1,
                Some(Rank::Stub) => row.stub += 1,
                Some(Rank::Removed) | None => row.missing.push(name),
            }
        }
        report.kinds.push(row);
    }
    report
}

/// How well a note covers its subject; later variants win when two notes share a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Removed,
    Stub,
    Brief,
    Written,
}

impl Rank {
    fn of(status: Option<&str>) -> Self {
        match status {
            Some("written") => Self::Written,
            Some("brief") => Self::Brief,
            Some("removed") => Self::Removed,
            _ => Self::Stub,
        }
    }
}

impl Vault {
    /// Reads every note of the vault and compares them with `inventory`.
    pub fn coverage(&self, inventory: &Inventory) -> Result<CoverageReport> {
        let mut files = Vec::new();
        list_markdown(&self.root, &self.root, &mut files);
        files.sort();
        let mut notes = Vec::new();
        for file in files {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let Ok(rel) = file.strip_prefix(self.root.as_path()) else {
                continue;
            };
            notes.push((rel.to_string_lossy().replace('\\', "/"), Note::parse(&text)));
        }
        Ok(coverage(inventory, &notes))
    }
}

// ---------------------------------------------------------------------------------------------
// Fact check
// ---------------------------------------------------------------------------------------------

/// What a mention got wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FactKind {
    /// An identifier or path the inventory does not know.
    MissingIdentifier,
    /// A `[table]` or `path#anchor` whose section the inventory does not know.
    MissingSection,
}

/// One mention that does not hold: `mentions missing X` in the lint output.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FactIssue {
    pub kind: FactKind,
    /// 1-based line in the note.
    pub line: usize,
    /// The mention as written in the note (never a line that holds a likely secret).
    pub token: String,
}

/// Common standard-library names that are never in the inventory.
const STD_NAMES: [&str; 24] = [
    "Vec",
    "String",
    "Option",
    "Result",
    "HashMap",
    "HashSet",
    "BTreeMap",
    "BTreeSet",
    "PathBuf",
    "OsStr",
    "OsString",
    "Box",
    "Arc",
    "Rc",
    "RefCell",
    "Mutex",
    "RwLock",
    "Default",
    "Debug",
    "Clone",
    "PartialEq",
    "Serialize",
    "Deserialize",
    "VecDeque",
];

/// What the inventory knows, indexed for lookups.
struct Known<'a> {
    files: BTreeSet<&'a str>,
    idents: BTreeSet<&'a str>,
    roots: BTreeSet<&'a str>,
    tables: BTreeSet<&'a str>,
    /// File path -> names defined in it.
    defined: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl<'a> Known<'a> {
    fn new(inv: &'a Inventory) -> Self {
        let mut known = Self {
            files: BTreeSet::new(),
            idents: BTreeSet::new(),
            roots: BTreeSet::from(["crate", "self", "super"]),
            tables: BTreeSet::new(),
            defined: BTreeMap::new(),
        };
        for file in &inv.files {
            known.files.insert(file.path.as_str());
            if let Some(stem) = Path::new(&file.path).file_stem().and_then(|s| s.to_str()) {
                known.idents.insert(stem);
                known.roots.insert(stem);
            }
            let names = known.defined.entry(file.path.as_str()).or_default();
            for item in &file.defines {
                names.insert(item.name.as_str());
            }
            for item in &file.outline {
                names.insert(item.name.as_str());
            }
            known.idents.extend(names.iter().copied());
        }
        for krate in &inv.crates {
            for name in [&krate.name, &krate.ident] {
                known.idents.insert(name);
                known.roots.insert(name);
            }
        }
        for module in &inv.modules {
            if let Some(last) = module.path.rsplit('/').next() {
                known.idents.insert(last);
                known.roots.insert(last);
            }
            known.idents.insert(module.title.as_str());
        }
        for command in &inv.commands {
            known.idents.extend(command.name.split_whitespace());
            for option in &command.options {
                known.idents.insert(option.name.trim_start_matches('-'));
            }
        }
        for table in &inv.settings {
            known.tables.insert(table.table.as_str());
            known.idents.extend(table.table.split('.'));
            known
                .idents
                .extend(table.keys.iter().map(|key| key.name.as_str()));
        }
        known
            .idents
            .extend(inv.screens.iter().map(|s| s.name.as_str()));
        known
            .idents
            .extend(inv.programs.iter().map(|p| p.name.as_str()));
        known
            .idents
            .extend(inv.agents.iter().map(|a| a.id.as_str()));
        known
    }

    fn has_path(&self, path: &str) -> bool {
        let path = path.trim_matches('/');
        let dir = format!("{path}/");
        let tail = format!("/{path}");
        self.files.iter().any(|f| {
            *f == path
                || f.ends_with(&tail)
                || f.starts_with(&dir)
                || f.contains(&format!("/{dir}"))
        })
    }

    fn has_ident(&self, name: &str) -> bool {
        self.idents.contains(name) || STD_NAMES.contains(&name)
    }
}

/// Checks the prose of a note against `inventory`. Front matter, generated regions and fenced
/// code are skipped. See [`fact_check_with`] for a fallback probe.
pub fn fact_check(text: &str, inventory: &Inventory) -> Vec<FactIssue> {
    fact_check_with(text, inventory, &|_| false)
}

/// Like [`fact_check`]; a mention the inventory does not know is still accepted when
/// `probe(token)` is true (the caller can search the workspace, e.g. `git grep -F -q`).
///
/// Mentions checked, each inline-code span on its own:
/// - a path (contains `/` or ends with `.rs`) must be a tracked file or folder; `path#anchor`
///   also needs `anchor` to be defined in that file (else a missing section);
/// - `[table]` must be a settings table (else a missing section);
/// - a `snake_case`, `CamelCase`, `name()` or `a::b::name` token must be a known name; `::`
///   paths that start outside the workspace (`std::`, other crates) are left alone.
///
/// Lines that [`scan_secrets`] flags are skipped, so a secret pasted in code is never echoed.
pub fn fact_check_with(
    text: &str,
    inventory: &Inventory,
    probe: &dyn Fn(&str) -> bool,
) -> Vec<FactIssue> {
    let known = Known::new(inventory);
    let secret_lines: BTreeSet<usize> = scan_secrets(text).iter().map(|f| f.line).collect();
    let skip_until = frontmatter_range(text).map_or(0, |(_, body)| text[..body].lines().count());
    let mut issues = Vec::new();
    let mut fenced = false;
    let mut region = false;
    let mut ticks = None;
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        if number <= skip_until {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("<!-- roomia:gen") {
            region = true;
            continue;
        }
        if trimmed.starts_with("<!-- roomia:end") {
            region = false;
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || region || secret_lines.contains(&number) {
            continue;
        }
        for span in code_spans(line, &mut ticks) {
            if let Some(kind) = judge(&span, &known, probe) {
                issues.push(FactIssue {
                    kind,
                    line: number,
                    token: span,
                });
            }
        }
    }
    issues.sort();
    issues.dedup();
    issues
}

/// The inline-code spans of one line. `open` carries an unclosed run length across lines.
fn code_spans(line: &str, open: &mut Option<usize>) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < bytes.len() && bytes[end] == b'`' {
            end += 1;
        }
        match *open {
            Some(n) if n == end - i => {
                spans.push(line[start..i].trim().to_owned());
                *open = None;
            }
            Some(_) => {}
            None => {
                *open = Some(end - i);
                start = end;
            }
        }
        i = end;
    }
    // A span that runs on to the next line is not a single identifier; drop it.
    *open = None;
    spans
}

fn judge(span: &str, known: &Known, probe: &dyn Fn(&str) -> bool) -> Option<FactKind> {
    if span.is_empty() || span.contains(char::is_whitespace) || span.contains("://") {
        return None;
    }
    // `[table]` names a settings section.
    if let Some(table) = span.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let table = table.trim_matches(['[', ']']);
        let shaped = table.len() >= 2
            && table
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        return (shaped && !known.tables.contains(table) && !probe(span))
            .then_some(FactKind::MissingSection);
    }
    let name = span.split_once('(').map_or(span, |(head, _)| head);
    if let Some((path, anchor)) = name.split_once('#') {
        if !is_path(path) {
            return None;
        }
        if !known.has_path(path) {
            return (!probe(path)).then_some(FactKind::MissingIdentifier);
        }
        let found = known
            .defined
            .iter()
            .filter(|(file, _)| **file == path || file.ends_with(&format!("/{path}")))
            .any(|(_, names)| names.contains(anchor));
        return (!anchor.is_empty() && !found && !probe(anchor))
            .then_some(FactKind::MissingSection);
    }
    if is_path(name) {
        return (!known.has_path(name) && !probe(name)).then_some(FactKind::MissingIdentifier);
    }
    if let Some((first, _)) = name.split_once("::") {
        if !known.roots.contains(first) {
            return None;
        }
        let last = name.rsplit("::").next().unwrap_or(name);
        return (is_identifier(last) && !known.has_ident(last) && !probe(last))
            .then_some(FactKind::MissingIdentifier);
    }
    (is_identifier(name) && !known.has_ident(name) && !probe(name))
        .then_some(FactKind::MissingIdentifier)
}

/// A path to a workspace file or folder, not a vault note, URL, home or absolute path.
fn is_path(token: &str) -> bool {
    let has_shape = token.contains('/') || token.ends_with(".rs");
    has_shape
        && !token.ends_with(".md")
        && !token.starts_with(['/', '~', '$', '<', '-'])
        && !token.contains(['*', '<', '>', '{', '=', ':'])
        && Kind::ALL.iter().all(|kind| {
            kind.folder().is_empty() || !token.starts_with(&format!("{}/", kind.folder()))
        })
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
}

/// `snake_case` (has an underscore) or `CamelCase` (two or more humps).
fn is_identifier(token: &str) -> bool {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if token.len() < 3 || !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    if first.is_ascii_lowercase() {
        token.contains('_') && !token.ends_with('_')
    } else if first.is_ascii_uppercase() {
        token.chars().any(|c| c.is_ascii_lowercase())
            && token.chars().skip(1).any(|c| c.is_ascii_uppercase())
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::inventory::{FileEntry, ItemEntry, ItemKind, SettingTable};

    fn item(name: &str) -> ItemEntry {
        ItemEntry {
            kind: ItemKind::Fn,
            name: name.into(),
            visibility: "pub".into(),
            signature: String::new(),
            doc: None,
            start_line: 1,
            end_line: 1,
        }
    }

    fn inventory() -> Inventory {
        let file = |path: &str, names: &[&str]| FileEntry {
            path: path.into(),
            lines: 10,
            lang: "rust".into(),
            defines: names.iter().map(|n| item(n)).collect(),
            ..FileEntry::default()
        };
        Inventory {
            files: vec![
                file("crates/core/src/lint.rs", &["run_lint", "LintReport"]),
                file("crates/core/src/coverage.rs", &["scan_secrets"]),
                file("crates/core/src/extra.rs", &[]),
            ],
            settings: vec![SettingTable {
                file: "room.toml".into(),
                table: "vault".into(),
                source: "crates/core/src/config.rs".into(),
                keys: Vec::new(),
            }],
            ..Inventory::default()
        }
    }

    /// The fixture: one note with a missing identifier, a missing section and a secret.
    const BAD_NOTE: &str = "---\ntype: file\npath: crates/core/src/lint.rs\nstatus: written\n---\n\
        Lint checks.\n\n\
        It calls `run_lint` and `run_audit()` and `LintReport`.\n\
        See `crates/core/src/lint.rs#run_lint` and `crates/core/src/lint.rs#Nowhere`.\n\
        Settings live in `[vault]` and `[ghost]`; `std::fs::read_to_string` is std.\n\
        ```\nignored_in_fence\n```\n\
        <!-- roomia:gen defines -->\n- `generated_only_name`\n<!-- roomia:end defines -->\n\
        The api token is sk-abcdefghijklmnopqrstuvwxyz0123 and `leaky_name_here` too.\n";

    #[test]
    fn fact_check_finds_missing_identifier_and_section() {
        let issues = fact_check(BAD_NOTE, &inventory());
        let got: Vec<(FactKind, usize, &str)> = issues
            .iter()
            .map(|i| (i.kind, i.line, i.token.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (FactKind::MissingIdentifier, 8, "run_audit()"),
                (
                    FactKind::MissingSection,
                    9,
                    "crates/core/src/lint.rs#Nowhere"
                ),
                (FactKind::MissingSection, 10, "[ghost]"),
            ],
            "{issues:?}"
        );
    }

    #[test]
    fn fact_check_accepts_what_the_probe_knows_and_skips_secret_lines() {
        let issues = fact_check_with(BAD_NOTE, &inventory(), &|name| name == "run_audit");
        assert!(issues.iter().all(|i| i.token != "run_audit()"));
        // `leaky_name_here` shares a line with a secret, so it is never echoed.
        assert!(issues.iter().all(|i| i.token != "leaky_name_here"));
    }

    #[test]
    fn scan_secrets_reports_kind_and_line_without_the_secret() {
        let text = "fine\n\
            key = sk-ant-api03-abcdefghijklmnop\n\
            export GH=ghp_abcdefghijklmnopqrstuvwxyz0123456789\n\
            aws AKIAABCDEFGHIJKLMNOP\n\
            -----BEGIN RSA PRIVATE KEY-----\n\
            slack xoxb-1234567890-abcdef\n\
            the secret is 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\n\
            a plain value, and a hash 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b\n";
        let found = scan_secrets(text);
        let got: Vec<(SecretKind, usize)> = found.iter().map(|f| (f.kind, f.line)).collect();
        assert_eq!(
            got,
            [
                (SecretKind::AnthropicKey, 2),
                (SecretKind::GithubToken, 3),
                (SecretKind::AwsKey, 4),
                (SecretKind::PrivateKey, 5),
                (SecretKind::SlackToken, 6),
                (SecretKind::LongToken, 7),
            ]
        );
        let shown = format!("{found:?}");
        assert!(!shown.contains("abcdefghijkl") && !shown.contains("9f86d081"));
    }

    #[test]
    fn redact_secrets_replaces_flagged_lines_and_keeps_the_rest() {
        let text = "fine\nkey = sk-abcdefghijklmnopqrstuvwxyz0123456789\nnext\n";
        assert_eq!(redact_secrets(text), "fine\n[redacted: api-key]\nnext\n");
        assert_eq!(redact_secrets("no secrets\n"), "no secrets\n");
        // A line without a trailing newline stays one line.
        assert_eq!(
            redact_secrets("a\nghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            "a\n[redacted: github-token]"
        );
    }

    #[test]
    fn scan_secrets_ignores_plain_prose_and_paths() {
        let text = "The key idea is simple.\n\
            See crates/roomia-core/src/vault/coverage_module_1/key\n\
            task-sk-learn and a sk-short value\n";
        assert!(scan_secrets(text).is_empty());
    }

    fn note(ty: &str, extra: &str) -> Note {
        Note::parse(&format!("---\ntype: {ty}\n{extra}---\nBody\n"))
    }

    #[test]
    fn coverage_counts_written_and_brief_but_not_stub() {
        let inv = inventory();
        let notes = vec![
            (
                "files/Lint.md".to_owned(),
                note("file", "path: crates/core/src/lint.rs\nstatus: written\n"),
            ),
            (
                "files/Cov.md".to_owned(),
                note("file", "path: crates/core/src/coverage.rs\nstatus: brief\n"),
            ),
            (
                "files/Extra.md".to_owned(),
                note("file", "path: crates/core/src/extra.rs\nstatus: stub\n"),
            ),
            (
                "settings/vault.md".to_owned(),
                note("setting", "status: removed\n"),
            ),
            (
                "knowledge/old.md".to_owned(),
                note("how", "path: crates/core/src/extra.rs\nstatus: written\n"),
            ),
        ];
        let report = coverage(&inv, &notes);
        let files = &report.kinds[0];
        assert_eq!(files.kind, Kind::File);
        assert_eq!(
            (files.expected, files.written, files.brief, files.stub),
            (3, 1, 1, 1)
        );
        assert!(files.missing.is_empty());
        assert!((files.ratio() - 2.0 / 3.0).abs() < 1e-9);
        let settings = &report.kinds[1];
        assert_eq!(settings.kind, Kind::Setting);
        assert_eq!(settings.missing, ["vault (room.toml)"]);
        assert_eq!(
            (report.expected(), report.covered(), report.missing()),
            (4, 2, 1)
        );
        assert!(!report.meets(0.5));
    }

    #[test]
    fn coverage_meets_the_bar_when_nothing_is_missing() {
        let inv = inventory();
        let notes = vec![
            (
                "a.md".to_owned(),
                note("file", "path: crates/core/src/lint.rs\nstatus: written\n"),
            ),
            (
                "b.md".to_owned(),
                note(
                    "file",
                    "path: crates/core/src/coverage.rs\nstatus: written\n",
                ),
            ),
            (
                "c.md".to_owned(),
                note("file", "path: crates/core/src/extra.rs\nstatus: brief\n"),
            ),
            (
                "vault (room.toml).md".to_owned(),
                note("setting", "status: written\n"),
            ),
        ];
        let report = coverage(&inv, &notes);
        assert!(report.meets(0.95), "{report:?}");
    }

    #[test]
    fn coverage_counts_each_source_once_and_ignores_unlisted_files() {
        let mut inv = inventory();
        let repeated = inv.files[0].clone();
        inv.files.push(repeated);
        let file_note = |rel: &str, path: &str, status: &str| {
            let extra = format!("path: {path}\nstatus: {status}\n");
            (rel.to_owned(), note("file", &extra))
        };
        // Several notes of one source: the best status counts, whatever the order.
        let mut notes = vec![
            file_note("a.md", "crates/core/src/lint.rs", "stub"),
            file_note("b.md", "crates/core/src/lint.rs", "written"),
            file_note("c.md", "crates/core/src/lint.rs", "brief"),
            file_note("d.md", "crates/core/src/coverage.rs", "removed"),
            file_note("e.md", "crates/core/src/coverage.rs", "brief"),
            // Not in the inventory, as a skipped file: it adds nothing.
            file_note("f.md", "crates/core/src/skipped.bin", "written"),
        ];
        for _ in 0..2 {
            let report = coverage(&inv, &notes);
            let files = &report.kinds[0];
            assert_eq!(
                (files.expected, files.written, files.brief, files.stub),
                (3, 1, 1, 0)
            );
            assert_eq!(files.missing, ["crates/core/src/extra.rs"]);
            assert_eq!(files.covered(), 2);
            notes.reverse();
        }
    }
}
