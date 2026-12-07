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
    note::{Note, frontmatter_range},
};

/// What [`Vault::lint`] found. Lists are sorted; paths are relative to the vault root.
#[derive(Debug, Default)]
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
}

impl LintReport {
    /// Whether `--strict` fails: any of checks 1-5 non-empty or not exactly one component.
    pub fn failed(&self) -> bool {
        !self.broken_links.is_empty()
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
        for (rel, scanned) in &notes {
            let mut idents = BTreeSet::new();
            if let Some(stem) = Path::new(rel)
                .file_stem()
                .and_then(OsStr::to_str)
                .map(str::to_lowercase)
            {
                idents.insert(stem);
            }
            for field in [scanned.note.field("title"), scanned.note.field("summary")]
                .into_iter()
                .flatten()
            {
                let name = field.trim().to_lowercase();
                if !name.is_empty() {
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

        Ok(LintReport {
            notes: notes.len(),
            broken_links,
            orphans,
            uncited,
            duplicates,
            missing_summary,
            components: components.len(),
            smaller_components,
        })
    }
}

/// The note `target` points at: a vault-relative path without `.md` first, then a file stem or
/// `aliases:` entry; the shallowest match, then the alphabetically first, wins.
fn resolve(
    target: &str,
    paths: &HashMap<String, String>,
    names: &HashMap<String, BTreeSet<String>>,
) -> Option<String> {
    let key = target.trim().to_lowercase();
    let key = key.strip_suffix(".md").unwrap_or(&key);
    if let Some(rel) = paths.get(key) {
        return Some(rel.clone());
    }
    names.get(key).and_then(|candidates| {
        candidates
            .iter()
            .min_by_key(|rel| (rel.matches('/').count(), rel.as_str()))
            .cloned()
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
/// top-level templates folder, whose files are templates, not notes.
fn list_markdown(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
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
            if !name.starts_with('.') && !templates {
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
