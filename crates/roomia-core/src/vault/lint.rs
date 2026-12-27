//! `roomia vault lint`: read-only checks over every markdown note in the vault.
//!
//! Every `*.md` below the vault root is checked, except dot folders such as `.git/`,
//! `.drafts/` and `.trash/`. `user/` notes take part like any other; lint only reads, so
//! nothing in the vault is ever touched. `index.md` and `log/` count for the link graph.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;

use super::{
    Vault,
    coverage::{Finding, native_kind, scan_secrets},
    note::{Note, SUMMARY_CHARS, frontmatter_range},
    schema::{Kind, Ownership},
};

/// The text a stub's summary carries until someone describes the subject.
const PLACEHOLDER_SUMMARY: &str = "not described yet";

/// What [`Vault::lint`] found. Lists are sorted; paths are relative to the vault root.
#[derive(Debug, Default, serde::Serialize)]
pub struct LintReport {
    /// Markdown notes scanned.
    pub notes: usize,
    /// `(note, target)` pairs: a `[[wikilink]]` that resolves to no note.
    pub broken_links: Vec<(String, String)>,
    /// Notes with no links in and no links out.
    pub orphans: Vec<String>,
    /// Notes no other note links to.
    pub uncited: Vec<String>,
    /// `(name, notes)`: a title, summary, alias or stem shared by two or more notes,
    /// compared case-insensitively (`name` is the folded key).
    pub duplicates: Vec<(String, Vec<String>)>,
    /// Notes whose body after the front matter has no summary line.
    pub missing_summary: Vec<String>,
    /// Connected components of the undirected link graph over all notes.
    pub components: usize,
    /// Every component but the largest, each a sorted list of note paths.
    pub smaller_components: Vec<Vec<String>>,
    /// `(note, property)`: a property the note's kind requires and the note lacks. Only notes
    /// whose `type` is one of the new kinds are checked (not the legacy names); sessions, days
    /// and maps are written by code and skipped.
    pub missing_properties: Vec<(String, String)>,
    /// Job notes with a missing or blank `parent_session`.
    pub empty_parent_session: Vec<String>,
    /// `(note, section)`: a hand-written section the kind requires and the note lacks.
    pub missing_sections: Vec<(String, String)>,
    /// `(note, status)`: a `status` the kind does not allow.
    pub bad_status: Vec<(String, String)>,
    /// Notes whose `summary` is over [`SUMMARY_CHARS`] characters.
    pub long_summary: Vec<String>,
    /// `(note, property)`: a `[[wikilink]]` in a property that is not quoted. YAML reads an
    /// unquoted `[[x]]` as a nested list, so Obsidian and the parser lose the link.
    pub unquoted_links: Vec<(String, String)>,
    /// Likely secrets: the note and the finding (kind and line only, never the secret).
    pub secrets: Vec<(String, Finding)>,
}

impl LintReport {
    /// Whether `--strict` fails: any check non-empty or not exactly one component.
    pub fn failed(&self) -> bool {
        !self.missing_properties.is_empty()
            || !self.empty_parent_session.is_empty()
            || !self.missing_sections.is_empty()
            || !self.bad_status.is_empty()
            || !self.long_summary.is_empty()
            || !self.unquoted_links.is_empty()
            || !self.secrets.is_empty()
            || !self.broken_links.is_empty()
            || !self.orphans.is_empty()
            || !self.uncited.is_empty()
            || !self.duplicates.is_empty()
            || !self.missing_summary.is_empty()
            || self.components != 1
    }
}

/// A note as lint sees it: the parsed fields plus its raw wikilink targets.
struct Scanned {
    note: Note,
    /// The `[[target]]` texts in order, without repeats.
    targets: Vec<String>,
    /// The body after the front matter holds at least one non-empty line.
    has_summary: bool,
}

impl Vault {
    /// Lints every markdown note in the vault without writing anything.
    pub fn lint(&self) -> Result<LintReport> {
        let _lock = self.exists().then(|| self.lock()).transpose()?;
        let mut files = Vec::new();
        list_markdown(&self.root, &self.root, &mut files);
        files.sort();

        let mut extra = LintReport::default();
        let mut notes: BTreeMap<String, Scanned> = BTreeMap::new();
        for file in files {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let Some(rel) = file
                .strip_prefix(self.root.as_path())
                .ok()
                .and_then(|rel| rel.to_str())
                .map(|rel| rel.replace('\\', "/"))
            else {
                continue;
            };
            let body = match frontmatter_range(&text) {
                Some((_, start)) => &text[start..],
                None => text.as_str(),
            };
            let checks = check_note(&rel, &text, body);
            extra.missing_properties.extend(checks.missing_properties);
            extra
                .empty_parent_session
                .extend(checks.empty_parent_session);
            extra.missing_sections.extend(checks.missing_sections);
            extra.bad_status.extend(checks.bad_status);
            extra.long_summary.extend(checks.long_summary);
            extra.unquoted_links.extend(checks.unquoted_links);
            extra.secrets.extend(checks.secrets);
            notes.insert(
                rel,
                Scanned {
                    note: Note::parse(&text),
                    targets: link_targets(body),
                    has_summary: body.lines().any(|line| !line.trim().is_empty()),
                },
            );
        }

        // Link targets resolve like Obsidian: by vault-relative path without `.md`, by file
        // stem or by an `aliases:` entry, all case-insensitive.
        let mut paths: HashMap<String, String> = HashMap::new();
        let mut names: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (rel, scanned) in &notes {
            let bare = rel.strip_suffix(".md").unwrap_or(rel);
            paths.insert(bare.to_lowercase(), rel.clone());
            if let Some(stem) = Path::new(rel)
                .file_stem()
                .and_then(OsStr::to_str)
                .map(str::to_lowercase)
                .filter(|stem| !stem.is_empty())
            {
                names.entry(stem).or_default().insert(rel.clone());
            }
            for alias in scanned.note.list("aliases") {
                let alias = alias.trim().to_lowercase();
                if !alias.is_empty() {
                    names.entry(alias).or_default().insert(rel.clone());
                }
            }
        }

        let mut broken_links = Vec::new();
        let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (rel, scanned) in &notes {
            for target in &scanned.targets {
                match resolve(target, &paths, &names) {
                    Some(other) if other != *rel => {
                        edges.entry(rel.clone()).or_default().insert(other);
                    }
                    Some(_) => {}
                    None => broken_links.push((rel.clone(), target.clone())),
                }
            }
        }

        let mut cited = BTreeSet::new();
        for targets in edges.values() {
            cited.extend(targets.iter().cloned());
        }
        let mut orphans = Vec::new();
        let mut uncited = Vec::new();
        for rel in notes.keys() {
            if cited.contains(rel) {
                continue;
            }
            uncited.push(rel.clone());
            if edges.get(rel).is_none_or(BTreeSet::is_empty) {
                orphans.push(rel.clone());
            }
        }

        let mut holders: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // Summaries a map carries: notes may share them with the map on purpose.
        let map_summaries: BTreeSet<String> = notes
            .values()
            .filter(|scanned| scanned.note.note_type() == Some("map"))
            .filter_map(|scanned| scanned.note.field("summary"))
            .map(|summary| summary.trim().to_lowercase())
            .collect();
        for (rel, scanned) in &notes {
            let mut idents = BTreeSet::new();
            if let Some(stem) = Path::new(rel)
                .file_stem()
                .and_then(OsStr::to_str)
                .map(str::to_lowercase)
            {
                idents.insert(stem);
            }
            if let Some(title) = scanned.note.field("title") {
                let name = title.trim().to_lowercase();
                if !name.is_empty() {
                    idents.insert(name);
                }
            }
            // A placeholder summary (`x: not described yet`) says nothing, so sharing it is not
            // a duplicate; a summary shared with a map is deliberate.
            if let Some(summary) = scanned.note.field("summary") {
                let name = summary.trim().to_lowercase();
                if !name.is_empty()
                    && !name.contains(PLACEHOLDER_SUMMARY)
                    && !map_summaries.contains(&name)
                {
                    idents.insert(name);
                }
            }
            for alias in scanned.note.list("aliases") {
                let name = alias.trim().to_lowercase();
                if !name.is_empty() {
                    idents.insert(name);
                }
            }
            for name in idents {
                holders.entry(name).or_default().insert(rel.clone());
            }
        }
        let duplicates = holders
            .into_iter()
            .filter(|(_, notes)| notes.len() > 1)
            .map(|(name, notes)| (name, notes.into_iter().collect()))
            .collect();

        let missing_summary = notes
            .iter()
            .filter(|(_, scanned)| !scanned.has_summary)
            .map(|(rel, _)| rel.clone())
            .collect();

        // The undirected link graph over every note; isolated notes are their own component.
        let mut adjacent: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for rel in notes.keys() {
            adjacent.entry(rel.clone()).or_default();
        }
        for (source, targets) in &edges {
            for target in targets {
                adjacent
                    .get_mut(source)
                    .expect("edge source is a note")
                    .insert(target.clone());
                adjacent
                    .get_mut(target)
                    .expect("edge target is a note")
                    .insert(source.clone());
            }
        }
        let mut seen = BTreeSet::new();
        let mut components: Vec<Vec<String>> = Vec::new();
        for start in notes.keys() {
            if !seen.insert(start.clone()) {
                continue;
            }
            let mut component = Vec::new();
            let mut stack = vec![start.clone()];
            while let Some(node) = stack.pop() {
                component.push(node.clone());
                for next in &adjacent[&node] {
                    if seen.insert(next.clone()) {
                        stack.push(next.clone());
                    }
                }
            }
            component.sort();
            components.push(component);
        }
        components.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a[0].cmp(&b[0])));
        let mut smaller_components: Vec<Vec<String>> = components.iter().skip(1).cloned().collect();
        smaller_components.sort_by(|a, b| a[0].cmp(&b[0]));

        extra.missing_properties.sort();
        extra.empty_parent_session.sort();
        extra.missing_sections.sort();
        extra.bad_status.sort();
        extra.long_summary.sort();
        extra.unquoted_links.sort();
        extra.secrets.sort();

        Ok(LintReport {
            notes: notes.len(),
            broken_links,
            orphans,
            uncited,
            duplicates,
            missing_summary,
            components: components.len(),
            smaller_components,
            ..extra
        })
    }
}

/// The per-note checks added for the new kinds; results are not sorted yet.
fn check_note(rel: &str, text: &str, body: &str) -> LintReport {
    let mut out = LintReport::default();
    let note = Note::parse(text);
    let own = |name: &str| (rel.to_owned(), name.to_owned());

    if let Some((block, _)) = frontmatter_range(text) {
        for key in unquoted_link_keys(&text[block]) {
            out.unquoted_links.push(own(&key));
        }
    }
    for finding in scan_secrets(text) {
        out.secrets.push((rel.to_owned(), finding));
    }
    if note
        .summary()
        .is_some_and(|summary| summary.chars().count() > SUMMARY_CHARS)
    {
        out.long_summary.push(rel.to_owned());
    }

    if note.kind() == Some(Kind::Session)
        && note.job().is_some()
        && note
            .field("parent_session")
            .is_none_or(|parent| parent.trim().is_empty())
    {
        out.empty_parent_session.push(rel.to_owned());
    }

    let Some(kind) = native_kind(&note) else {
        return out;
    };
    if matches!(kind, Kind::Session | Kind::Day | Kind::Map) {
        return out;
    }
    let front = note.frontmatter.as_ref();
    // Properties that may legitimately be empty: no aliases yet, no author kept yet, not yet
    // verified.
    let may_be_empty = ["aliases", "authors", "verified_by"];
    for name in kind.required_properties() {
        let present = front.and_then(|f| f.get(name)).is_some();
        let filled = may_be_empty.contains(&name) || !note.list(name).is_empty();
        if !present || !filled {
            out.missing_properties.push(own(name));
        }
    }
    if let Some(status) = note.status()
        && !kind.statuses().is_empty()
        && !kind.statuses().contains(&status)
    {
        out.bad_status.push(own(status));
    }
    if kind.ownership() != Ownership::Code {
        let headings = headings(body);
        for section in kind.sections().iter().filter(|s| !s.generated) {
            if !headings.contains(&section.name.to_lowercase()) {
                out.missing_sections.push(own(section.name));
            }
        }
    }
    out
}

/// The lower-cased heading texts of `body`, outside fenced code, without emphasis marks.
fn headings(body: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut fenced = false;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced && trimmed.starts_with('#') {
            let text = trimmed.trim_start_matches('#').trim();
            let text = text.trim_matches(['*', '_', ' ']);
            out.insert(text.to_lowercase());
        }
    }
    out
}

/// The property keys whose values hold a `[[` outside quotes. List items (`- [[x]]`) count for
/// the key above them.
fn unquoted_link_keys(block: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut current = String::new();
    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let value = if let Some(item) = trimmed.strip_prefix("- ") {
            item
        } else if let Some((key, value)) = trimmed.split_once(':')
            && !line.starts_with(char::is_whitespace)
        {
            current = key.trim().to_owned();
            value
        } else {
            continue;
        };
        if has_bare_link(value) && !keys.contains(&current) {
            keys.push(current.clone());
        }
    }
    keys
}

/// Whether `value` holds `[[` outside single or double quotes.
fn has_bare_link(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate() {
        match (quote, b) {
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            (None, b'#') if i == 0 || bytes[i - 1] == b' ' => return false,
            (None, b'[') if bytes.get(i + 1) == Some(&b'[') => return true,
            _ => {}
        }
    }
    false
}

/// The note `target` points at: a vault-relative path without `.md` first, then a file stem or
/// `aliases:` entry; the shallowest match, then the alphabetically first, wins.
fn resolve(
    target: &str,
    paths: &HashMap<String, String>,
    names: &HashMap<String, BTreeSet<String>>,
) -> Option<String> {
    let key = target.trim().to_lowercase();
    let bare = key.strip_suffix(".md").unwrap_or(&key);
    if let Some(rel) = paths.get(bare) {
        return Some(rel.clone());
    }
    let shallowest = |name: &str| {
        names.get(name).and_then(|candidates| {
            candidates
                .iter()
                .min_by_key(|rel| (rel.matches('/').count(), rel.as_str()))
                .cloned()
        })
    };
    // A file note for `notes.md` is `files/notes.md.md` with stem `notes.md`, so the full target
    // is tried last, after the usual `.md`-less lookups.
    shallowest(bare).or_else(|| {
        if bare.len() == key.len() {
            None
        } else {
            shallowest(&key).or_else(|| paths.get(&key).cloned())
        }
    })
}

/// The `[[wikilink]]` targets in `body`, in order and without repeats, skipping fenced code
/// blocks and inline code spans.
fn link_targets(body: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut fenced = false;
    let mut code = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        scan_line(line, &mut targets, &mut code);
    }
    targets
}

/// Scans one line for `[[target]]`, `[[target|label]]` and `[[target#heading]]`, ignoring
/// runs of backticks that open or close an inline code span (`code` carries across lines).
fn scan_line(line: &str, targets: &mut Vec<String>, code: &mut Option<usize>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'`' => {
                let mut end = i + 1;
                while end < bytes.len() && bytes[end] == b'`' {
                    end += 1;
                }
                let ticks = end - i;
                match *code {
                    Some(open) if open == ticks => *code = None,
                    Some(_) => {}
                    None => *code = Some(ticks),
                }
                i = end;
            }
            b'[' if code.is_none() && bytes.get(i + 1) == Some(&b'[') => {
                if let Some(close) = line[i + 2..].find("]]") {
                    let inner = &line[i + 2..i + 2 + close];
                    let target = inner.split(['|', '#']).next().unwrap_or_default().trim();
                    if !target.is_empty() && !targets.iter().any(|seen| seen == target) {
                        targets.push(target.to_owned());
                    }
                    i += 2 + close + 2;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

/// Every `*.md` below `dir`, skipping dot folders (`.git`, `.drafts`, `.trash`) and the
/// top-level templates and wiki folders, whose files are templates and pages, not notes.
pub(super) fn list_markdown(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let templates = dir == root && name == super::schema::TEMPLATES_FOLDER;
            let wiki = dir == root && name == super::pages::WIKI_FOLDER;
            if !name.starts_with('.') && !templates && !wiki {
                list_markdown(root, &path, out);
            }
        } else if kind.is_file()
            && !(dir == root
                && matches!(
                    path.file_name().and_then(OsStr::to_str),
                    Some("Guide.md" | "Start.md")
                ))
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::coverage::SecretKind;

    fn vault_with(notes: &[(&str, &str)]) -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room folder");
        let vault = Vault::init(&room, &workspace).expect("vault init");
        for (rel, text) in notes {
            let path = vault.root.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            fs::write(path, text).expect("write note");
        }
        (dir, vault)
    }

    const FILE_NOTE: &str = "---\ntype: file\nsummary: Lint checks\naliases: []\nwriter: roomia\n\
        authors: []\ncreated: 2026-12-07\nchecked: abc123\nstatus: written\nverified_by: []\n\
        path: src/lint.rs\nmodule: \"[[Vault]]\"\nlines: 10\nlang: rust\n---\nLint checks\n\n\
        ## Where it lives\nHere.\n\n## What it does\nChecks.\n\n## How it works\nSlowly.\n\n\
        ## How to change it safely\nCarefully.\n\n## Cautions\nNone.\n\n## Related\n[[Vault]]\n";

    #[test]
    fn complete_new_kind_note_passes_the_new_checks() {
        let (_dir, vault) = vault_with(&[("files/Lint.md", FILE_NOTE)]);
        let report = vault.lint().expect("lint");
        assert!(
            report.missing_properties.is_empty(),
            "{:?}",
            report.missing_properties
        );
        assert!(
            report.missing_sections.is_empty(),
            "{:?}",
            report.missing_sections
        );
        assert!(report.bad_status.is_empty());
        assert!(report.unquoted_links.is_empty());
        assert!(report.secrets.is_empty());
    }

    #[test]
    fn reports_missing_property_section_and_bad_status() {
        let text = FILE_NOTE
            .replace("lines: 10\n", "")
            .replace("## Cautions\nNone.\n\n", "")
            .replace("status: written", "status: finished");
        let (_dir, vault) = vault_with(&[("files/Lint.md", &text)]);
        let report = vault.lint().expect("lint");
        assert_eq!(
            report.missing_properties,
            [("files/Lint.md".into(), "lines".into())]
        );
        assert_eq!(
            report.missing_sections,
            [("files/Lint.md".into(), "Cautions".into())]
        );
        assert_eq!(
            report.bad_status,
            [("files/Lint.md".into(), "finished".into())]
        );
        assert!(report.failed());
    }

    #[test]
    fn reports_only_job_notes_with_missing_or_blank_parent_session() {
        let (_dir, vault) = vault_with(&[
            (
                "sessions/empty.md",
                "---\ntype: session\njob: a\nparent_session:\n---\nEmpty parent.\n",
            ),
            (
                "sessions/blank.md",
                "---\ntype: session\njob: b\nparent_session: '  '\n---\nBlank parent.\n",
            ),
            (
                "sessions/missing.md",
                "---\ntype: session\njob: c\n---\nMissing parent.\n",
            ),
            (
                "sessions/assigned.md",
                "---\ntype: session\njob: d\nparent_session: run-1\n---\nAssigned parent.\n",
            ),
            (
                "sessions/leader.md",
                "---\ntype: session\nnumber: 1\n---\nLeader session.\n",
            ),
            ("files/Lint.md", FILE_NOTE),
        ]);
        let report = vault.lint().expect("lint");
        assert_eq!(
            report.empty_parent_session,
            [
                "sessions/blank.md",
                "sessions/empty.md",
                "sessions/missing.md"
            ]
        );
    }

    #[test]
    fn empty_parent_session_fails_strict_lint_on_its_own() {
        let mut report = LintReport {
            components: 1,
            ..LintReport::default()
        };
        assert!(!report.failed());
        report.empty_parent_session.push("sessions/empty.md".into());
        assert!(report.failed());
    }

    #[test]
    fn unquoted_wikilink_in_a_property_is_reported() {
        let text = FILE_NOTE
            .replace("module: \"[[Vault]]\"", "module: [[Vault]]")
            .replace(
                "authors: []",
                "authors:\n  - [[Someone]]\n  - \"[[Quoted]]\"",
            );
        let (_dir, vault) = vault_with(&[("files/Lint.md", &text)]);
        let report = vault.lint().expect("lint");
        assert_eq!(
            report.unquoted_links,
            [
                ("files/Lint.md".into(), "authors".into()),
                ("files/Lint.md".into(), "module".into())
            ]
        );
        assert!(has_bare_link("[[a]]"));
        assert!(!has_bare_link("\"[[a]]\""));
        assert!(!has_bare_link("'[[a]]'"));
        assert!(!has_bare_link("plain # [[comment]]"));
    }

    #[test]
    fn placeholder_and_map_summaries_are_not_duplicates() {
        let stub = |name: &str| {
            FILE_NOTE
                .replace(
                    "summary: Lint checks",
                    &format!("summary: \"{name}: not described yet\""),
                )
                .replace("Lint checks\n\n##", "x\n\n##")
        };
        let map = "---\ntype: map\nsummary: Files named a.rs.\nwriter: roomia\n---\n# a.rs\n";
        let shares = FILE_NOTE.replace("summary: Lint checks", "summary: Files named a.rs.");
        let (_dir, vault) = vault_with(&[
            ("files/One.md", &stub(".gitignore")),
            ("files/Two.md", &stub(".gitignore")),
            ("files/a.rs.md", map),
            ("files/Three.md", &shares),
        ]);
        let report = vault.lint().expect("lint");
        assert!(report.duplicates.is_empty(), "{:?}", report.duplicates);
    }

    #[test]
    fn real_shared_summaries_are_still_duplicates() {
        let (_dir, vault) = vault_with(&[("files/One.md", FILE_NOTE), ("files/Two.md", FILE_NOTE)]);
        let report = vault.lint().expect("lint");
        assert!(
            report
                .duplicates
                .iter()
                .any(|(name, _)| name == "lint checks"),
            "{:?}",
            report.duplicates
        );
    }

    #[test]
    fn long_summary_and_secret_are_reported_with_line_only() {
        let summary = "s".repeat(121);
        let text = FILE_NOTE
            .replace("summary: Lint checks", &format!("summary: {summary}"))
            .replace("Slowly.", "The key is sk-abcdefghijklmnopqrstuvwxyz0123.");
        let (_dir, vault) = vault_with(&[("files/Lint.md", &text)]);
        let report = vault.lint().expect("lint");
        assert_eq!(report.long_summary, ["files/Lint.md"]);
        assert_eq!(report.secrets.len(), 1);
        assert_eq!(report.secrets[0].1.kind, SecretKind::ApiKey);
        assert!(!format!("{report:?}").contains("abcdefghijkl"));
    }

    #[test]
    fn legacy_types_are_not_held_to_the_new_schema() {
        let (_dir, vault) = vault_with(&[(
            "knowledge/a.md",
            "---\ntype: how\nsummary: Old\nstatus: active\nwriter: codex\n---\nOld note.\n",
        )]);
        let report = vault.lint().expect("lint");
        assert!(report.missing_properties.is_empty());
        assert!(report.missing_sections.is_empty());
        assert!(report.bad_status.is_empty());
    }
}
