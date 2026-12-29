//! The automatic linker: term table, matching, plan and apply.
//!
//! [`term_table`] turns every note into the forms that name it (title, aliases and forms generated
//! by kind). [`plan`] finds those forms in the unprotected text of one note and lists the edits;
//! [`apply`] writes them. Front matter, fenced code, headings, existing links, URLs, comments,
//! generated regions and inline code (unless it is exactly a file, command or setting form) are
//! never changed, and user notes are never edited at all. Links written by a run are protected on
//! the next run, so `link(link(x)) == link(x)`.

// Ingest and `roomia vault link` drive the linker; the lint dry run and scaffold arrive later.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    ops::Range,
    path::Path,
};

use anyhow::Result;
use serde::Deserialize;

use super::{
    CODE_WRITER, Vault, atomic_write,
    lint::list_markdown,
    list_notes,
    note::{Note, frontmatter_range, wikilinks},
    pages::{WIKI_FOLDER, page_key},
};

/// The vault file that lists linker exceptions.
pub(crate) const EXCEPTIONS_FILE: &str = "exceptions.md";

/// One note as a link target. `kind` is the note's `type:` read as a string.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Target {
    /// The file stem; this is what a `[[link]]` points at.
    pub title: String,
    pub aliases: Vec<String>,
    pub kind: String,
    /// The note's path inside the vault, such as `files/vault.rs.md`.
    pub path: String,
    /// Source paths, for file notes.
    pub paths: Vec<String>,
    /// Setting keys, for setting notes.
    pub keys: Vec<String>,
    /// `exact` makes every form of the note case-sensitive.
    pub link_case: Option<String>,
    /// A code-made note that lists the notes sharing a name; it wins a form claimed by several.
    pub disambiguation: bool,
}

impl Target {
    /// Reads a target from a parsed note at `path` (relative to the vault).
    pub(crate) fn from_note(path: &str, note: &Note) -> Self {
        let owned = |items: Vec<&str>| items.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let mut paths = owned(note.list("path"));
        if paths.is_empty() {
            paths = note
                .paths()
                .into_iter()
                .map(|anchor| anchor.split('#').next().unwrap_or_default().to_owned())
                .filter(|anchor| !anchor.is_empty() && !anchor.ends_with('/'))
                .collect();
        }
        Self {
            title: stem(path).to_owned(),
            aliases: owned(note.list("aliases")),
            kind: note.note_type().unwrap_or_default().to_owned(),
            path: path.to_owned(),
            paths,
            keys: owned(note.keys()),
            link_case: note.field("link_case").map(str::to_owned),
            disambiguation: note.field("disambiguation") == Some("true"),
        }
    }

    /// File, command and setting forms may be linked when they are a whole inline code span.
    fn links_from_code(&self) -> bool {
        matches!(self.kind.as_str(), "file" | "command" | "setting")
    }
}

/// What `exceptions.md` says about one form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Exception {
    /// `form`: never linked.
    Never,
    /// `form -> note`: linked only to this note, whatever else claims it.
    Only(String),
}

/// The rules in `exceptions.md`, keyed by the case-folded form.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Exceptions {
    rules: BTreeMap<String, (String, Exception)>,
}

impl Exceptions {
    /// Reads one rule per line: `form` or `form -> note`. Front matter, blank lines, headings and
    /// HTML comments are skipped; a list marker, surrounding backticks and `[[ ]]` are dropped.
    pub(crate) fn parse(text: &str) -> Self {
        let body = frontmatter_range(text).map_or(0, |(_, body)| body);
        let mut rules = BTreeMap::new();
        for line in text[body..].lines() {
            let line = line.trim();
            let line = line
                .strip_prefix("- ")
                .or_else(|| line.strip_prefix("* "))
                .unwrap_or(line)
                .trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("<!--") {
                continue;
            }
            let (form, rule) = match line.split_once("->") {
                Some((form, note)) => {
                    let note = note.trim();
                    let note = note
                        .strip_prefix("[[")
                        .and_then(|rest| rest.strip_suffix("]]"))
                        .unwrap_or(note);
                    (form.trim(), Exception::Only(note.trim().to_owned()))
                }
                None => (line, Exception::Never),
            };
            let form = form
                .strip_prefix('`')
                .and_then(|rest| rest.strip_suffix('`'))
                .unwrap_or(form);
            if !form.is_empty() {
                rules.insert(fold(form), (form.to_owned(), rule));
            }
        }
        Self { rules }
    }
}

/// A form claimed by several notes and so left unlinked; lint lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ambiguous {
    pub form: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resolution {
    Note(usize),
    /// Ambiguous or an exception: matched (so no shorter form links inside it) but not linked.
    Blocked,
}

#[derive(Clone, Debug)]
struct Form {
    folded: String,
    /// The spellings an `exact` form accepts.
    texts: BTreeSet<String>,
    exact: bool,
    /// Matches only as a whole inline code span (`[merge]`).
    code_only: bool,
    resolution: Resolution,
}

/// Every form that names a note, ready for matching.
#[derive(Clone, Debug, Default)]
pub(crate) struct Terms {
    targets: Vec<Target>,
    forms: Vec<Form>,
    by_folded: HashMap<String, usize>,
    /// Case-folded first token to forms, longest first.
    by_token: HashMap<String, Vec<usize>>,
    by_path: HashMap<String, usize>,
    names: Names,
    ambiguous: Vec<Ambiguous>,
}

impl Terms {
    #[cfg(test)]
    /// Forms claimed by several notes, sorted by form.
    pub(crate) fn ambiguous(&self) -> &[Ambiguous] {
        &self.ambiguous
    }

    pub(crate) fn targets(&self) -> &[Target] {
        &self.targets
    }

    /// The note an explicit link names, see [`Names::named`].
    pub(crate) fn named(&self, link: &str) -> Option<&Target> {
        self.names.named(link).map(|at| &self.targets[at])
    }

    /// The notes the `[[links]]` already in `text` name, with each link's offset. Links in
    /// headings, code and comments name nothing.
    pub(crate) fn linked(&self, text: &str) -> Vec<(usize, &Target)> {
        Layout::scan(text)
            .links
            .into_iter()
            .filter_map(|link| Some((link.start, self.named(&text[link])?)))
            .collect()
    }

    /// The note a whole `name` stands for, as the linker would link it: `None` when no note
    /// claims it, several do, or an exception blocks it.
    pub(crate) fn resolve(&self, name: &str) -> Option<&Target> {
        let name = name.trim();
        let form = &self.forms[*self.by_folded.get(&fold(name))?];
        let Resolution::Note(target) = form.resolution else {
            return None;
        };
        (!form.exact || form.texts.contains(name)).then(|| &self.targets[target])
    }

    /// True when some note (or an exception) claims `name` as a form, linked or not.
    pub(crate) fn claims(&self, name: &str) -> bool {
        self.by_folded.contains_key(&fold(name.trim()))
    }

    fn matches_at(&self, form: usize, text: &str, start: usize, end: usize) -> Option<usize> {
        let form = &self.forms[form];
        let rest = &text[start..end];
        if form.exact {
            return form
                .texts
                .iter()
                .rev()
                .find(|spelling| rest.starts_with(spelling.as_str()))
                .map(String::len);
        }
        let mut wanted = form.folded.chars().peekable();
        for (offset, c) in rest.char_indices() {
            if wanted.peek().is_none() {
                return Some(offset);
            }
            for lower in c.to_lowercase() {
                if wanted.next() != Some(lower) {
                    return None;
                }
            }
        }
        wanted.peek().is_none().then_some(rest.len())
    }
}

struct Claim {
    text: String,
    target: usize,
    exact: bool,
    code_only: bool,
}

/// Builds the term table over every note, user notes included.
pub(crate) fn term_table(targets: Vec<Target>, exceptions: &Exceptions) -> Terms {
    let names = Names::new(targets.iter().map(|target| {
        let aliases = target.aliases.iter().map(String::as_str).collect();
        (target.path.as_str(), aliases)
    }));
    let mut groups: BTreeMap<String, Vec<Claim>> = BTreeMap::new();
    for claim in claims(&targets) {
        groups.entry(fold(&claim.text)).or_default().push(claim);
    }
    for (folded, (form, rule)) in &exceptions.rules {
        if let Exception::Only(note) = rule
            && let Some(target) = names.named(note)
        {
            let claims = groups.entry(folded.clone()).or_default();
            if !claims.iter().any(|claim| claim.target == target) {
                claims.push(Claim {
                    text: form.clone(),
                    target,
                    exact: code_like(form) || forces_exact(&targets[target]),
                    code_only: false,
                });
            }
        }
    }

    let mut terms = Terms {
        by_path: targets
            .iter()
            .enumerate()
            .map(|(index, target)| (normalize(&target.path), index))
            .collect(),
        ..Terms::default()
    };
    for (folded, claims) in groups {
        let owners: BTreeSet<usize> = claims.iter().map(|claim| claim.target).collect();
        let resolution = match exceptions.rules.get(&folded).map(|rule| &rule.1) {
            Some(Exception::Never) => Resolution::Blocked,
            Some(Exception::Only(note)) => names
                .named(note)
                .map_or(Resolution::Blocked, Resolution::Note),
            None if owners.len() == 1 => Resolution::Note(claims[0].target),
            None => {
                let pages: Vec<usize> = owners
                    .iter()
                    .copied()
                    .filter(|&owner| targets[owner].disambiguation)
                    .collect();
                let concepts: Vec<usize> = owners
                    .iter()
                    .copied()
                    .filter(|&owner| targets[owner].kind == "concept")
                    .collect();
                if let [page] = pages[..] {
                    Resolution::Note(page)
                } else if let [concept] = concepts[..] {
                    Resolution::Note(concept)
                } else {
                    terms.ambiguous.push(Ambiguous {
                        form: claims[0].text.clone(),
                        notes: owners.iter().map(|&o| targets[o].title.clone()).collect(),
                    });
                    Resolution::Blocked
                }
            }
        };
        let kept: Vec<&Claim> = match resolution {
            Resolution::Note(target) => claims.iter().filter(|c| c.target == target).collect(),
            Resolution::Blocked => claims.iter().collect(),
        };
        let form = Form {
            texts: kept.iter().map(|claim| claim.text.clone()).collect(),
            exact: kept.iter().all(|claim| claim.exact),
            code_only: kept.iter().all(|claim| claim.code_only),
            folded: folded.clone(),
            resolution,
        };
        let id = terms.forms.len();
        if !form.code_only
            && let Some(token) = first_token(&folded)
        {
            terms.by_token.entry(token).or_default().push(id);
        }
        terms.by_folded.insert(folded, id);
        terms.forms.push(form);
    }
    for ids in terms.by_token.values_mut() {
        ids.sort_by(|&a, &b| {
            let (a, b) = (&terms.forms[a].folded, &terms.forms[b].folded);
            b.len().cmp(&a.len()).then_with(|| a.cmp(b))
        });
    }
    terms.targets = targets;
    terms.names = names;
    terms
}

fn claims(targets: &[Target]) -> Vec<Claim> {
    // Which file notes claim each path suffix; a suffix is a form only when one note claims it.
    let mut suffix_owners: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for (index, target) in targets.iter().enumerate() {
        if target.kind == "file" {
            for path in &target.paths {
                for suffix in suffixes(path) {
                    suffix_owners.entry(suffix).or_default().insert(index);
                }
            }
        }
    }

    let mut claims = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        let exact = forces_exact(target);
        let mut push = |text: String, code_only: bool| {
            if !text.trim().is_empty() {
                claims.push(Claim {
                    exact: exact || code_like(&text),
                    text,
                    target: index,
                    code_only,
                });
            }
        };
        push(target.title.clone(), false);
        for alias in &target.aliases {
            if target.kind == "file" && !code_like(alias) {
                // Test-folder file notes never own a generic alias; a bare lower-case stem
                // (`view`, `grid`) matches only as inline code, never as plain English.
                if in_test_folder(target) {
                    continue;
                }
                if alias.chars().all(|c| is_token_char(c) && !c.is_uppercase()) {
                    push(alias.clone(), true);
                    continue;
                }
            }
            push(alias.clone(), false);
        }
        match target.kind.as_str() {
            "file" => {
                for path in &target.paths {
                    for suffix in suffixes(path) {
                        if suffix_owners.get(&suffix).is_some_and(|o| o.len() == 1) {
                            push(suffix, false);
                        }
                    }
                    for module in module_paths(path) {
                        push(module, false);
                    }
                }
            }
            "setting" => {
                let table = target
                    .title
                    .split_once(" (")
                    .map_or(target.title.as_str(), |(table, _)| table)
                    .trim();
                for key in &target.keys {
                    push(format!("{table}.{key}"), false);
                }
                push(format!("[{table}]"), true);
            }
            "session" => {
                if let Some(id) = target
                    .title
                    .strip_prefix("Job ")
                    .and_then(|rest| rest.split_whitespace().next())
                {
                    push(id.to_owned(), false);
                    push(format!("Job {id}"), false);
                }
            }
            "concept" => push(plural(&target.title), false),
            _ => {}
        }
    }
    claims
}

/// True when a file note describes a file under a test folder.
fn in_test_folder(target: &Target) -> bool {
    target.paths.iter().any(|path| {
        normalize(path)
            .split('/')
            .any(|part| matches!(part, "tests" | "test" | "fixtures"))
    })
}

/// The folded name in `folder/title#heading|label`.
fn link_name(link: &str) -> String {
    // A table cell escapes the pipe as `\|`.
    let name = link.split(['|', '#']).next().unwrap_or(link);
    fold(&normalize(name.trim().trim_end_matches('\\').trim()))
}

/// Notes by the names an explicit link can use, all folded. The linker, lint and the app resolve
/// `[[links]]` through this, so a name opens the same note everywhere.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names {
    /// Vault paths without `.md`.
    paths: HashMap<String, usize>,
    titles: HashMap<String, usize>,
    aliases: HashMap<String, usize>,
    /// Titles that several notes have.
    shared: BTreeSet<String>,
}

impl Names {
    /// Indexes notes given as vault path (with `.md`) and aliases; [`Names::named`] answers with
    /// a note's position in `notes`. Of several notes with one title (the file stem) or alias the
    /// shallowest, then alphabetically first, wins.
    pub fn new<'a>(notes: impl IntoIterator<Item = (&'a str, Vec<&'a str>)>) -> Self {
        let notes: Vec<_> = notes.into_iter().collect();
        let mut order: Vec<usize> = (0..notes.len()).collect();
        order.sort_by_key(|&at| (notes[at].0.matches('/').count(), notes[at].0));
        let mut names = Self::default();
        for at in order {
            let (path, aliases) = &notes[at];
            let title = fold(stem(path));
            let path = fold(&normalize(path));
            if let Some(path) = path.strip_suffix(".md") {
                names.paths.insert(path.to_owned(), at);
            }
            match names.titles.entry(title) {
                Entry::Occupied(entry) => {
                    names.shared.insert(entry.key().clone());
                }
                Entry::Vacant(entry) => {
                    entry.insert(at);
                }
            }
            for alias in aliases {
                let alias = fold(alias.trim());
                if !alias.is_empty() {
                    names.aliases.entry(alias).or_insert(at);
                }
            }
        }
        names
    }

    /// The note a link (`folder/title#heading|label`, without the brackets) names: a vault path
    /// first, then a title, then an alias, ignoring case. A path never falls back to a note in
    /// another folder.
    pub fn named(&self, link: &str) -> Option<usize> {
        let name = link_name(link);
        // A file note for `notes.md` has the stem `notes.md`, so the full name is tried last.
        let bare = name.strip_suffix(".md").unwrap_or(&name);
        [bare, name.as_str()].into_iter().find_map(|key| {
            [&self.paths, &self.titles, &self.aliases]
                .into_iter()
                .find_map(|map| map.get(key).copied())
        })
    }

    /// The note an existing link in a text already mentions. A path that is not a vault path
    /// (such as a source path) still counts for its file name when only one note has it.
    fn mentioned(&self, link: &str) -> Option<usize> {
        self.named(link).or_else(|| {
            let name = link_name(link);
            let title = stem(&name);
            let only = !self.shared.contains(title);
            self.titles.get(title).copied().filter(|_| only)
        })
    }
}

fn forces_exact(target: &Target) -> bool {
    target.link_case.as_deref() == Some("exact")
}

/// Code-like forms (with `_ . / :` or an inner capital) match case-sensitively.
fn code_like(form: &str) -> bool {
    let mut previous: Option<char> = None;
    for c in form.chars() {
        if matches!(c, '_' | '.' | '/' | ':')
            || (c.is_uppercase() && previous.is_some_and(char::is_alphanumeric))
        {
            return true;
        }
        previous = Some(c);
    }
    false
}

fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn first_token(folded: &str) -> Option<String> {
    let token: String = folded.chars().take_while(|&c| is_token_char(c)).collect();
    (!token.is_empty()).then_some(token)
}

fn normalize(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".md").unwrap_or(name)
}

/// The full path and every shorter path suffix, down to the bare file name.
fn suffixes(path: &str) -> Vec<String> {
    let path = normalize(path);
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    (0..parts.len())
        .map(|start| parts[start..].join("/"))
        .collect()
}

/// `crate::vault::lint` and `vault::lint` for `.../src/vault/lint.rs`. A one-segment path
/// (`vault`) is left out: it is an ordinary word.
fn module_paths(path: &str) -> Vec<String> {
    let path = normalize(path);
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let Some(src) = parts.iter().rposition(|&part| part == "src") else {
        return Vec::new();
    };
    let mut segments: Vec<&str> = parts[src + 1..].to_vec();
    let Some(last) = segments.pop().and_then(|name| name.strip_suffix(".rs")) else {
        return Vec::new();
    };
    if last != "mod" {
        segments.push(last);
    }
    let valid = |segment: &&str| segment.chars().all(is_token_char) && !segment.is_empty();
    if segments.is_empty() || segments == ["lib"] || segments == ["main"] {
        return Vec::new();
    }
    if !segments.iter().all(valid) {
        return Vec::new();
    }
    let module = segments.join("::");
    let mut forms = vec![format!("crate::{module}")];
    if segments.len() > 1 {
        forms.push(module);
    }
    forms
}

/// The English plural of the last word: `chairs`, `policies`, `boxes`.
fn plural(title: &str) -> String {
    let lower = fold(title);
    let before_y = lower.strip_suffix('y').and_then(|rest| rest.chars().last());
    if before_y.is_some_and(|c| c.is_alphabetic() && !"aeiou".contains(c)) {
        format!("{}ies", &title[..title.len() - 1])
    } else if ["s", "x", "z", "ch", "sh"]
        .iter()
        .any(|end| lower.ends_with(end))
    {
        format!("{title}es")
    } else {
        format!("{title}s")
    }
}

/// One planned link: the text at `range` becomes `replacement`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Edit {
    pub range: Range<usize>,
    pub target: String,
    /// The target's vault path; titles can be shared.
    pub path: String,
    pub surface: String,
    pub replacement: String,
}

/// The links one run would add to one note, in text order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinkPlan {
    pub edits: Vec<Edit>,
}

impl LinkPlan {
    pub(crate) fn len(&self) -> usize {
        self.edits.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }
}

/// True for notes code never writes: anything under `user/` or without `writer`.
pub(crate) fn is_user_note(path: &str, text: &str) -> bool {
    normalize(path).starts_with("user/") || Note::parse(text).belongs_to_user()
}

/// Lists the links to add to the note at `path` (relative to the vault) holding `text`.
pub(crate) fn plan(terms: &Terms, path: &str, text: &str) -> LinkPlan {
    let path = normalize(path);
    if path == EXCEPTIONS_FILE || is_user_note(&path, text) {
        return LinkPlan::default();
    }

    // The note's own names are never linked.
    let own_target = terms.by_path.get(&path).copied();
    let mut own_names: BTreeSet<String> = BTreeSet::from([fold(stem(&path))]);
    own_names.extend(Note::parse(text).list("aliases").into_iter().map(fold));
    if let Some(target) = own_target {
        let target = &terms.targets[target];
        own_names.insert(fold(&target.title));
        own_names.extend(target.aliases.iter().map(|alias| fold(alias)));
    }
    let linkable = |form: usize, surface: &str| match terms.forms[form].resolution {
        Resolution::Note(target) => {
            (Some(target) != own_target && !own_names.contains(&fold(surface))).then_some(target)
        }
        Resolution::Blocked => None,
    };

    let layout = Layout::scan(text);
    let mut found: Vec<(Range<usize>, usize)> = Vec::new();

    for code in &layout.code {
        let content = &text[code.inner.clone()];
        let Some(&form) = terms.by_folded.get(&fold(content)) else {
            continue;
        };
        let spelled = !terms.forms[form].exact || terms.forms[form].texts.contains(content);
        if let Some(target) = linkable(form, content)
            && spelled
            && terms.targets[target].links_from_code()
        {
            found.push((code.outer.clone(), target));
        }
    }

    let mut start = 0;
    while start < text.len() {
        if layout.protected[start] {
            start += 1;
            continue;
        }
        let end = (start..text.len())
            .find(|&at| layout.protected[at])
            .unwrap_or(text.len());
        match_run(terms, text, start..end, &mut |range, form| {
            if let Some(target) = linkable(form, &text[range.clone()]) {
                found.push((range, target));
            }
        });
        start = end;
    }

    found.sort_by_key(|(range, _)| range.start);
    // Only the first mention of a note is linked; notes the text already links count as seen.
    let mut seen: BTreeSet<usize> = wikilinks(text)
        .iter()
        .filter_map(|link| terms.names.mentioned(link))
        .collect();
    found.retain(|&(_, target)| seen.insert(target));
    let edits = found
        .into_iter()
        .map(|(range, target)| {
            let title = terms.targets[target].title.clone();
            let surface = match layout.code.iter().find(|code| code.outer == range) {
                Some(code) => text[code.inner.clone()].to_owned(),
                None => text[range.clone()].to_owned(),
            };
            // A bare name shared by two notes would open the wrong one, so it gets its folder.
            let shared = terms.names.shared.contains(&fold(&title));
            let name = match terms.targets[target].path.strip_suffix(".md") {
                Some(path) if shared => path,
                _ => title.as_str(),
            };
            let replacement = if surface == name {
                format!("[[{name}]]")
            } else if layout.in_table(range.start) {
                format!("[[{name}\\|{surface}]]")
            } else {
                format!("[[{name}|{surface}]]")
            };
            Edit {
                range,
                target: title,
                path: terms.targets[target].path.clone(),
                surface,
                replacement,
            }
        })
        .collect();
    LinkPlan { edits }
}

/// Writes a plan made by [`plan`] for this same `text`.
pub(crate) fn apply(text: &str, plan: &LinkPlan) -> String {
    let mut out = String::with_capacity(text.len() + plan.edits.len() * 8);
    let mut at = 0;
    for edit in &plan.edits {
        out.push_str(&text[at..edit.range.start]);
        out.push_str(&edit.replacement);
        at = edit.range.end;
    }
    out.push_str(&text[at..]);
    out
}

#[cfg(test)]
/// `apply(text, plan(...))`.
pub(crate) fn link(terms: &Terms, path: &str, text: &str) -> String {
    apply(text, &plan(terms, path, text))
}

/// Turns the links that open no note into links to wiki pages, or into code spans.
#[derive(Debug, Default)]
pub(super) struct Repair {
    names: Names,
    /// The wiki's file pages: folded path below `wiki/files/` (no `.md`) to the page's vault path
    /// without `.md`.
    pages: BTreeMap<String, String>,
    /// The folded vault path (no `.md`) of every wiki page: a link by that path opens it.
    wiki: BTreeSet<String>,
}

impl Repair {
    /// Indexes the vault under `root`. `coming` are notes about to be written, which count as
    /// existing.
    pub(super) fn read(root: &Path, coming: &[&str]) -> Self {
        let mut files = Vec::new();
        list_markdown(root, root, &mut files);
        let mut notes: Vec<(String, Note)> = files
            .iter()
            .filter_map(|file| {
                let rel = file.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
                let text = std::fs::read_to_string(file).ok()?;
                Some((rel, Note::parse(&text)))
            })
            .collect();
        notes.extend(
            coming
                .iter()
                .map(|rel| ((*rel).to_owned(), Note::parse(""))),
        );
        let mut wiki = Vec::new();
        list_wiki(&root.join(WIKI_FOLDER), WIKI_FOLDER, &mut wiki);
        Self::new(&notes, &wiki)
    }

    fn new(notes: &[(String, Note)], wiki: &[String]) -> Self {
        let names = Names::new(
            notes
                .iter()
                .map(|(rel, note)| (rel.as_str(), note.list("aliases"))),
        );
        let prefix = format!("{WIKI_FOLDER}/files/");
        let pages = wiki
            .iter()
            .filter_map(|rel| {
                let page = rel.strip_suffix(".md")?;
                Some((fold(page.strip_prefix(&prefix)?), page.to_owned()))
            })
            .collect();
        let wiki = wiki
            .iter()
            .filter_map(|rel| rel.strip_suffix(".md").map(fold))
            .collect();
        Self { names, pages, wiki }
    }

    /// The link from a touched file to its own wiki page, when it has one.
    pub(super) fn page(&self, path: &str) -> Option<String> {
        let page = self.pages.get(&fold(&page_key(&normalize(path))))?;
        let label = path.replace('[', "(").replace(']', ")");
        Some(format!("[[{page}|{label}]]"))
    }

    /// The page a link target means: a source path, a shorter end of one that only one page has,
    /// or a page name of an older wiki.
    fn covering(&self, target: &str) -> Option<&str> {
        let mut name = target.split('#').next().unwrap_or_default();
        name = name.trim().trim_end_matches('\\').trim();
        if let Some((path, lines)) = name.rsplit_once(':')
            && !lines.is_empty()
            && lines.chars().all(|c| c.is_ascii_digit() || c == '-')
        {
            name = path;
        }
        let name = normalize(name);
        let mut name = name.as_str();
        for folder in [WIKI_FOLDER, "files"] {
            name = name
                .strip_prefix(folder)
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(name);
        }
        [Some(name), name.strip_suffix(".md")]
            .into_iter()
            .flatten()
            .filter(|name| !name.is_empty())
            .find_map(|name| {
                let key = fold(&page_key(name));
                if let Some(page) = self.pages.get(&key) {
                    return Some(page.as_str());
                }
                let end = format!("/{key}");
                let mut found = self.pages.iter().filter(|(path, _)| path.ends_with(&end));
                let (_, page) = found.next()?;
                found.next().is_none().then_some(page.as_str())
            })
    }

    /// `text` with every broken link of its body repaired, and how many there were. Links are
    /// found as lint finds them: not in fenced code or inline code spans.
    pub(super) fn text(&self, text: &str) -> (String, usize) {
        let body = frontmatter_range(text).map_or(0, |(_, body)| body);
        let mut out = text[..body].to_owned();
        let (mut fenced, mut code, mut count) = (false, None, 0);
        for line in text[body..].split_inclusive('\n') {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                fenced = !fenced;
                out.push_str(line);
            } else if fenced {
                out.push_str(line);
            } else {
                count += self.line(line, &mut code, &mut out);
            }
        }
        (out, count)
    }

    fn line(&self, line: &str, code: &mut Option<usize>, out: &mut String) -> usize {
        let table = line.trim_start().starts_with('|');
        let mut count = 0;
        let mut at = 0;
        while let Some(c) = line[at..].chars().next() {
            let rest = &line[at..];
            if c == '`' {
                let ticks = rest.len() - rest.trim_start_matches('`').len();
                match *code {
                    Some(open) if open == ticks => *code = None,
                    Some(_) => {}
                    None => *code = Some(ticks),
                }
                out.push_str(&rest[..ticks]);
                at += ticks;
                continue;
            }
            if code.is_none()
                && let Some(inner) = rest
                    .strip_prefix("[[")
                    .and_then(|rest| rest.split_once("]]"))
                    .map(|(inner, _)| inner)
            {
                let end = at + inner.len() + 4;
                match self.replacement(inner, table) {
                    Some(replacement) => {
                        // An embed of nothing is not left as `!` before the replacement.
                        if out.ends_with('!') {
                            out.pop();
                        }
                        out.push_str(&replacement);
                        count += 1;
                    }
                    None => out.push_str(&line[at..end]),
                }
                at = end;
                continue;
            }
            out.push(c);
            at += c.len_utf8();
        }
        count
    }

    /// What replaces `[[inner]]`; `None` when the link opens something or cannot be rewritten.
    fn replacement(&self, inner: &str, table: bool) -> Option<String> {
        let (target, label) = match inner.split_once('|') {
            Some((target, label)) => (target.trim_end_matches('\\'), Some(label)),
            None => (inner, None),
        };
        let name = target.split('#').next().unwrap_or_default().trim();
        if name.is_empty() || self.names.named(inner).is_some() || inner.contains('`') {
            return None;
        }
        let path = link_name(inner);
        if self
            .wiki
            .contains(path.strip_suffix(".md").unwrap_or(&path))
        {
            return None;
        }
        let label = label.unwrap_or(target).trim();
        Some(match self.covering(target) {
            Some(page) => {
                let pipe = if table { "\\|" } else { "|" };
                format!("[[{page}{pipe}{label}]]")
            }
            None => format!("`{label}`"),
        })
    }
}

/// The non-empty pages below `folder`, whose vault path is `rel`.
fn list_wiki(folder: &Path, rel: &str, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let rel = format!("{rel}/{name}");
        if kind.is_dir() {
            list_wiki(&entry.path(), &rel, out);
        } else if kind.is_file()
            && name.ends_with(".md")
            && entry.metadata().is_ok_and(|meta| meta.len() > 0)
        {
            out.push(rel);
        }
    }
}

/// True for the notes whose broken links are repaired: those roomia wrote, decisions aside.
fn repairable(path: &str, text: &str) -> bool {
    path != EXCEPTIONS_FILE
        && !path.starts_with("user/")
        && !path.starts_with("decisions/")
        && Note::parse(text).writer() == Some(CODE_WRITER)
}

/// What one linker run changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkRun {
    /// Vault-relative paths that gained or repaired links, in vault order.
    pub changed: Vec<String>,
    /// Links added or repaired across every changed note.
    pub added: usize,
}

impl Vault {
    /// The term table over every note (user notes included, `exceptions.md` aside) and the
    /// note texts it was built from.
    pub(super) fn link_terms(&self) -> Result<(Terms, Vec<(String, String)>)> {
        let mut files = Vec::new();
        list_notes(&self.root, &self.root, &mut files);
        files.sort();
        let mut notes = Vec::with_capacity(files.len());
        for rel in files {
            if let Ok(text) = std::fs::read_to_string(self.root.join(&rel)) {
                notes.push((rel, text));
            }
        }
        let exceptions = std::fs::read_to_string(self.root.join(EXCEPTIONS_FILE))
            .map(|text| Exceptions::parse(&text))
            .unwrap_or_default();
        let targets = notes
            .iter()
            .filter(|(rel, _)| rel != EXCEPTIONS_FILE)
            .map(|(rel, text)| Target::from_note(rel, &Note::parse(text)))
            .collect();
        Ok((term_table(targets, &exceptions), notes))
    }

    /// Runs the linker without taking the vault lock; the caller holds it. `only` limits the
    /// run to those vault-relative paths, `None` covers every note. With `write` the edits are
    /// saved and committed as `roomia` with the `Roomia-Kind: link` trailer; without it only
    /// the would-be changes are counted (`roomia vault link` without `--apply`).
    pub(crate) fn link_locked(&self, only: Option<&[String]>, write: bool) -> Result<LinkRun> {
        self.link_run(only, write, None)
    }

    fn link_run(
        &self,
        only: Option<&[String]>,
        write: bool,
        repair: Option<&Repair>,
    ) -> Result<LinkRun> {
        let (terms, notes) = self.link_terms()?;
        let wanted: Option<BTreeSet<&str>> =
            only.map(|paths| paths.iter().map(String::as_str).collect());
        let mut run = LinkRun::default();
        let mut edits = Vec::new();
        for (rel, text) in &notes {
            if wanted
                .as_ref()
                .is_some_and(|wanted| !wanted.contains(rel.as_str()))
            {
                continue;
            }
            let (text, repaired) = match repair {
                Some(repair) if repairable(rel, text) => repair.text(text),
                _ => (text.clone(), 0),
            };
            let planned = plan(&terms, rel, &text);
            if planned.is_empty() && repaired == 0 {
                continue;
            }
            run.added += repaired + planned.len();
            run.changed.push(rel.clone());
            edits.push((rel.clone(), apply(&text, &planned)));
        }
        if write && !edits.is_empty() {
            for (rel, text) in &edits {
                atomic_write(&self.root.join(rel), text.as_bytes())?;
            }
            let paths: Vec<&str> = edits.iter().map(|(rel, _)| rel.as_str()).collect();
            self.commit_paths_kind(CODE_WRITER, "Link vault notes", &paths, Some("link"))?;
        }
        Ok(run)
    }

    /// [`Vault::link_locked`] under the vault lock, also repairing the broken links of the notes
    /// roomia wrote; does nothing without a vault.
    pub fn link(&self, only: Option<&[String]>, write: bool) -> Result<LinkRun> {
        if !self.exists() {
            return Ok(LinkRun::default());
        }
        let _lock = self.lock()?;
        let repair = Repair::read(&self.root, &[]);
        self.link_run(only, write, Some(&repair))
    }
}

/// Finds forms in one unprotected run, longest form first at each token start.
fn match_run(
    terms: &Terms,
    text: &str,
    run: Range<usize>,
    found: &mut impl FnMut(Range<usize>, usize),
) {
    let mut at = run.start;
    while at < run.end {
        let c = text[at..].chars().next().unwrap_or_default();
        let starts_token =
            is_token_char(c) && !text[..at].chars().next_back().is_some_and(is_token_char);
        if !starts_token {
            at += c.len_utf8();
            continue;
        }
        let token_end = text[at..run.end]
            .char_indices()
            .find(|&(_, c)| !is_token_char(c))
            .map_or(run.end, |(offset, _)| at + offset);
        let mut next = token_end;
        if boundary_before(text, at)
            && let Some(candidates) = terms.by_token.get(&fold(&text[at..token_end]))
        {
            for &form in candidates {
                if let Some(len) = terms.matches_at(form, text, at, run.end)
                    && boundary_after(text, at + len)
                {
                    found(at..at + len, form);
                    next = at + len;
                    break;
                }
            }
        }
        at = next;
    }
}

fn blocks_boundary(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '/')
}

fn boundary_before(text: &str, at: usize) -> bool {
    let mut before = text[..at].chars().rev();
    match before.next() {
        None => true,
        Some('.') => !before.next().is_some_and(char::is_alphanumeric),
        Some(c) => !blocks_boundary(c),
    }
}

fn boundary_after(text: &str, at: usize) -> bool {
    let mut after = text[at..].chars();
    match after.next() {
        None => true,
        Some('.') => !after.next().is_some_and(char::is_alphanumeric),
        Some(c) => !blocks_boundary(c),
    }
}

struct CodeSpan {
    outer: Range<usize>,
    inner: Range<usize>,
}

/// Which bytes the linker must not touch, the inline code spans it may replace, and the lines of
/// Markdown tables.
struct Layout {
    protected: Vec<bool>,
    code: Vec<CodeSpan>,
    tables: Vec<Range<usize>>,
    /// The insides of the `[[links]]`.
    links: Vec<Range<usize>>,
}

enum Block {
    Normal,
    Fence { mark: char, len: usize },
    Comment,
    Region(String),
}

impl Layout {
    fn scan(text: &str) -> Self {
        let mut layout = Self {
            protected: vec![false; text.len()],
            code: Vec::new(),
            tables: Vec::new(),
            links: Vec::new(),
        };
        let body = frontmatter_range(text).map_or(0, |(_, body)| body);
        layout.protect(0..body);

        // (start, end without the line break)
        let mut lines = Vec::new();
        let mut at = body;
        for line in text[body..].split_inclusive('\n') {
            let content = line.trim_end_matches(['\n', '\r']);
            lines.push((at, at + content.len()));
            at += line.len();
        }

        let mut block = Block::Normal;
        let mut in_table = false;
        for (index, &(start, end)) in lines.iter().enumerate() {
            let line = &text[start..end];
            match &block {
                Block::Fence { mark, len } => {
                    layout.protect(start..end);
                    if closes_fence(container_content(line), *mark, *len) {
                        block = Block::Normal;
                    }
                    continue;
                }
                Block::Region(name) => {
                    layout.protect(start..end);
                    if line.contains(&format!("<!-- roomia:end {name} -->")) {
                        block = Block::Normal;
                    }
                    continue;
                }
                Block::Comment => match line.find("-->") {
                    Some(close) => {
                        layout.protect(start..start + close + 3);
                        block = Block::Normal;
                        layout.scan_inline(text, start + close + 3..end, &mut block);
                        continue;
                    }
                    None => {
                        layout.protect(start..end);
                        continue;
                    }
                },
                Block::Normal => {}
            }

            let content = container_content(line);
            if let Some((mark, len)) = opens_fence(content) {
                layout.protect(start..end);
                block = Block::Fence { mark, len };
                in_table = false;
                continue;
            }
            if let Some(name) = content
                .strip_prefix("<!-- roomia:gen ")
                .and_then(|rest| rest.split_whitespace().next())
            {
                layout.protect(start..end);
                if !line.contains(&format!("<!-- roomia:end {name} -->")) {
                    block = Block::Region(name.to_owned());
                }
                continue;
            }
            let next = lines.get(index + 1).map(|&(s, e)| &text[s..e]);
            if is_atx_heading(content)
                || (!line.trim().is_empty() && next.is_some_and(is_setext_underline))
            {
                layout.protect(start..end);
                in_table = false;
                continue;
            }

            if in_table && (line.trim().is_empty() || !line.contains('|')) {
                in_table = false;
            }
            if !in_table && line.contains('|') && next.is_some_and(is_delimiter_row) {
                in_table = true;
            }
            if in_table {
                layout.tables.push(start..end);
            }
            layout.scan_inline(text, start..end, &mut block);
        }
        layout
    }

    fn protect(&mut self, range: Range<usize>) {
        self.protected[range].fill(true);
    }

    fn in_table(&self, at: usize) -> bool {
        self.tables.iter().any(|line| line.contains(&at))
    }

    /// Protects the inline constructs of one line: code spans, comments, links, URLs and tags.
    fn scan_inline(&mut self, text: &str, range: Range<usize>, block: &mut Block) {
        let bytes = text.as_bytes();
        let end = range.end;
        let mut at = range.start;
        while at < end {
            let rest = &text[at..end];
            let previous = text[..at].chars().next_back();
            match bytes[at] {
                b'\\' => {
                    at += 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
                }
                b'`' => {
                    let run = rest.bytes().take_while(|&b| b == b'`').count();
                    match closing_backticks(&text[at + run..end], run) {
                        Some(offset) => {
                            let close = at + run + offset;
                            let outer = at..close + run;
                            let mut inner = at + run..close;
                            let content = &text[inner.clone()];
                            if content.len() > 2
                                && content.starts_with(' ')
                                && content.ends_with(' ')
                            {
                                inner = inner.start + 1..inner.end - 1;
                            }
                            self.protect(outer.clone());
                            self.code.push(CodeSpan { outer, inner });
                            at = close + run;
                        }
                        None => at += run,
                    }
                }
                b'<' if rest.starts_with("<!--") => match rest[4..].find("-->") {
                    Some(close) => {
                        self.protect(at..at + 4 + close + 3);
                        at += 4 + close + 3;
                    }
                    None => {
                        self.protect(at..end);
                        *block = Block::Comment;
                        return;
                    }
                },
                b'!' | b'[' => {
                    let open = if bytes[at] == b'!' { at + 1 } else { at };
                    if open >= end || bytes[open] != b'[' {
                        at += 1;
                        continue;
                    }
                    if text[open..end].starts_with("[[") {
                        match text[open + 2..end].find("]]") {
                            Some(close) => {
                                let stop = open + 2 + close + 2;
                                self.protect(at..stop);
                                self.links.push(open + 2..stop - 2);
                                at = stop;
                            }
                            None => at = open + 2,
                        }
                        continue;
                    }
                    match matching(bytes, open, end, b'[', b']') {
                        Some(close) => {
                            // `[text](url)` and `[text][label]` are protected whole.
                            let mut stop = close + 1;
                            let tail = match bytes.get(stop) {
                                Some(b'(') if stop < end => matching(bytes, stop, end, b'(', b')'),
                                Some(b'[') if stop < end => matching(bytes, stop, end, b'[', b']'),
                                _ => None,
                            };
                            if let Some(tail) = tail {
                                stop = tail + 1;
                            }
                            self.protect(at..stop);
                            at = stop;
                        }
                        None => at = open + 1,
                    }
                }
                b'#' if !previous.is_some_and(|c| !c.is_whitespace())
                    && rest[1..].chars().next().is_some_and(is_token_char) =>
                {
                    let stop = rest[1..]
                        .char_indices()
                        .find(|&(_, c)| !(is_token_char(c) || matches!(c, '-' | '/')))
                        .map_or(end, |(offset, _)| at + 1 + offset);
                    self.protect(at..stop);
                    at = stop;
                }
                b if b.is_ascii_alphabetic() && !previous.is_some_and(char::is_alphanumeric) => {
                    match url_len(rest) {
                        Some(len) => {
                            self.protect(at..at + len);
                            at += len;
                        }
                        None => at += 1,
                    }
                }
                _ => at += rest.chars().next().map_or(1, char::len_utf8),
            }
        }
    }
}

/// The line without leading blanks and blockquote markers.
fn container_content(line: &str) -> &str {
    let mut content = line.trim_start();
    while let Some(rest) = content.strip_prefix('>') {
        content = rest.trim_start();
    }
    content
}

fn opens_fence(content: &str) -> Option<(char, usize)> {
    let mark = content.chars().next().filter(|&c| c == '`' || c == '~')?;
    let len = content.chars().take_while(|&c| c == mark).count();
    if len < 3 || (mark == '`' && content[len..].contains('`')) {
        return None;
    }
    Some((mark, len))
}

fn closes_fence(content: &str, mark: char, len: usize) -> bool {
    let run = content.chars().take_while(|&c| c == mark).count();
    run >= len && content[run..].trim().is_empty()
}

fn is_atx_heading(content: &str) -> bool {
    let hashes = content.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && content[hashes..]
            .chars()
            .next()
            .is_none_or(|c| c == ' ' || c == '\t')
}

fn is_setext_underline(line: &str) -> bool {
    let content = line.trim();
    let leading = line.len() - line.trim_start().len();
    leading <= 3
        && !content.is_empty()
        && (content.bytes().all(|b| b == b'=') || content.bytes().all(|b| b == b'-'))
}

fn is_delimiter_row(line: &str) -> bool {
    let row = line.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let row = row.strip_suffix('|').unwrap_or(row);
    !row.is_empty()
        && row.split('|').all(|cell| {
            let cell = cell.trim();
            let cell = cell.strip_prefix(':').unwrap_or(cell);
            let cell = cell.strip_suffix(':').unwrap_or(cell);
            !cell.is_empty() && cell.bytes().all(|b| b == b'-')
        })
}

/// The offset of the next run of exactly `run` backticks.
fn closing_backticks(rest: &str, run: usize) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'`' {
            let len = bytes[at..].iter().take_while(|&&b| b == b'`').count();
            if len == run {
                return Some(at);
            }
            at += len;
        } else {
            at += 1;
        }
    }
    None
}

/// The index of the bracket closing the one at `open`, skipping escapes.
fn matching(bytes: &[u8], open: usize, end: usize, left: u8, right: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut at = open;
    while at < end {
        match bytes[at] {
            b'\\' => at += 1,
            b if b == left => depth += 1,
            b if b == right => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// The length of a bare URL (`scheme://...` up to the next blank or `<`, `>`) at the start.
fn url_len(rest: &str) -> Option<usize> {
    let scheme = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
        .count();
    let after = rest[scheme..].strip_prefix("://")?;
    let tail = after
        .char_indices()
        .find(|&(_, c)| c.is_whitespace() || c == '<' || c == '>')
        .map_or(after.len(), |(offset, _)| offset);
    (tail > 0).then_some(scheme + 3 + tail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/vault/fixtures/link");

    const CASES: [&str; 10] = [
        "ambiguous-form",
        "existing-link",
        "fenced-block",
        "heading",
        "inline-code-file-name",
        "path-vs-suffix",
        "plural-concept",
        "self-link",
        "user-note",
        "vault-rs-bak",
    ];

    fn fixture(name: &str) -> String {
        fs::read_to_string(format!("{FIXTURES}/{name}"))
            .unwrap_or_else(|error| panic!("fixture {name}: {error}"))
    }

    fn fixture_terms() -> Terms {
        let targets: Vec<Target> = serde_json::from_str(&fixture("notes.json")).unwrap();
        term_table(targets, &Exceptions::default())
    }

    /// The vault path a case stands for: the note of that title in `notes.json`, if any.
    fn case_path(terms: &Terms, name: &str) -> String {
        terms
            .targets()
            .iter()
            .find(|target| target.title == name)
            .map_or_else(|| format!("knowledge/{name}.md"), |t| t.path.clone())
    }

    fn check_case(name: &str) {
        let terms = fixture_terms();
        let input = fixture(&format!("{name}.in.md"));
        let expected = fixture(&format!("{name}.out.md"));
        let linked = link(&terms, &case_path(&terms, name), &input);
        assert_eq!(linked, expected, "linker case {name}");
    }

    macro_rules! fixture_cases {
        ($($test:ident => $name:literal,)*) => {
            $(#[test]
            fn $test() {
                check_case($name);
            })*
        };
    }

    fixture_cases! {
        case_ambiguous_form => "ambiguous-form",
        case_existing_link => "existing-link",
        case_fenced_block => "fenced-block",
        case_heading => "heading",
        case_inline_code_file_name => "inline-code-file-name",
        case_path_vs_suffix => "path-vs-suffix",
        case_plural_concept => "plural-concept",
        case_self_link => "self-link",
        case_user_note => "user-note",
        case_vault_rs_bak => "vault-rs-bak",
    }

    #[test]
    fn every_fixture_case_has_a_test() {
        let mut on_disk: Vec<String> = fs::read_dir(FIXTURES)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(".in.md").map(str::to_owned)
            })
            .collect();
        on_disk.sort();
        assert_eq!(on_disk, CASES);
    }

    /// Fixture inputs, expected outputs, and every input under another path and joined together.
    fn idempotence_inputs(terms: &Terms) -> Vec<(String, String)> {
        let mut inputs = Vec::new();
        let mut joined = String::from("---\nwriter: claude\n---\n");
        for name in CASES {
            let input = fixture(&format!("{name}.in.md"));
            let output = fixture(&format!("{name}.out.md"));
            let body = frontmatter_range(&input).map_or(0, |(_, body)| body);
            joined.push_str(&input[body..]);
            inputs.push((case_path(terms, name), input.clone()));
            inputs.push((case_path(terms, name), output));
            inputs.push(("knowledge/other.md".to_owned(), input));
        }
        inputs.push(("knowledge/joined.md".to_owned(), joined));
        inputs
    }

    #[test]
    fn linking_twice_changes_nothing() {
        let terms = fixture_terms();
        for (path, input) in idempotence_inputs(&terms) {
            let once = link(&terms, &path, &input);
            let twice = link(&terms, &path, &once);
            assert_eq!(twice, once, "second run changed {path}:\n{input}");
            assert!(plan(&terms, &path, &once).is_empty(), "{path}");
        }
    }

    #[test]
    fn user_notes_are_never_edited() {
        let terms = fixture_terms();
        for name in CASES {
            let input = fixture(&format!("{name}.in.md"));
            for path in [format!("user/{name}.md"), format!("./user/sub/{name}.md")] {
                assert!(plan(&terms, &path, &input).is_empty(), "{path}");
                assert_eq!(link(&terms, &path, &input), input, "{path}");
            }
            // The same text without `writer` belongs to the user wherever it lives.
            let without_writer: String = input
                .split_inclusive('\n')
                .filter(|line| !line.starts_with("writer:"))
                .collect();
            let path = format!("knowledge/{name}.md");
            assert_eq!(
                link(&terms, &path, &without_writer),
                without_writer,
                "{name}"
            );
            assert!(is_user_note(&path, &without_writer));
        }
    }

    fn target(title: &str, kind: &str) -> Target {
        Target {
            title: title.to_owned(),
            kind: kind.to_owned(),
            path: format!("{kind}s/{title}.md"),
            ..Target::default()
        }
    }

    const NOTE: &str = "---\nwriter: claude\n---\n";

    #[test]
    fn table_links_escape_the_pipe() {
        let terms = fixture_terms();
        let text = format!(
            "{NOTE}| File | Role |\n|---|:-:|\n| lint.rs | the chair |\n\nAfter: lint.rs\n"
        );
        let linked = link(&terms, "knowledge/t.md", &text);
        assert_eq!(
            linked,
            format!(
                "{NOTE}| File | Role |\n|---|:-:|\n| [[vault-lint.rs\\|lint.rs]] | the \
                 [[Chair\\|chair]] |\n\nAfter: lint.rs\n"
            )
        );
        assert_eq!(link(&terms, "knowledge/t.md", &linked), linked);
    }

    #[test]
    fn setting_forms_and_backtick_only_table_names() {
        let mut merge = target("merge (room.toml)", "setting");
        merge.keys = vec!["sandbox_tests".to_owned()];
        let terms = term_table(vec![merge], &Exceptions::default());
        let text = format!("{NOTE}Set merge.sandbox_tests in `[merge]`; [merge] and merge stay.\n");
        assert_eq!(
            link(&terms, "knowledge/s.md", &text),
            format!(
                "{NOTE}Set [[merge (room.toml)|merge.sandbox_tests]] in `[merge]`; \
                 [merge] and merge stay.\n"
            )
        );
        // Without an earlier mention the code form is the first one and links.
        let text = format!("{NOTE}Use `[merge]`; [merge] and merge stay.\n");
        assert_eq!(
            link(&terms, "knowledge/s.md", &text),
            format!("{NOTE}Use [[merge (room.toml)|[merge]]]; [merge] and merge stay.\n")
        );
    }

    #[test]
    fn disambiguation_page_wins_a_shared_form_and_exceptions_apply() {
        let mut lead_codex = target("lead.rs (codex)", "file");
        lead_codex.aliases = vec!["leader file".to_owned()];
        let mut lead_claude = target("lead.rs (claude_code)", "file");
        lead_claude.aliases = vec!["leader file".to_owned()];
        let mut page = target("leader file", "map");
        page.disambiguation = true;
        let chair = target("Chair", "concept");
        let plan_concept = Target {
            link_case: Some("exact".to_owned()),
            ..target("Plan", "concept")
        };
        let exceptions = Exceptions::parse(
            "---\ntype: map\n---\n# Exceptions\n- chairs\n- `seat` -> [[Chair]]\n",
        );
        let terms = term_table(
            vec![lead_codex, lead_claude, page, chair, plan_concept],
            &exceptions,
        );
        assert!(terms.ambiguous().is_empty());
        let text = format!("{NOTE}The leader file, a seat, two chairs, a Plan to plan.\n");
        assert_eq!(
            link(&terms, "knowledge/d.md", &text),
            format!(
                "{NOTE}The [[leader file]], a [[Chair|seat]], two chairs, a [[Plan]] to plan.\n"
            )
        );
    }

    /// `concepts/Chair.md` and `knowledge/Chair.md`; only the second is also called `seat`.
    fn same_named_terms(exceptions: &str) -> Terms {
        let mut other = target("Chair", "knowledge");
        other.path = "knowledge/Chair.md".to_owned();
        other.aliases = vec!["seat".to_owned()];
        let mut concept = target("Chair", "concept");
        concept.path = "concepts/Chair.md".to_owned();
        term_table(vec![concept, other], &Exceptions::parse(exceptions))
    }

    #[test]
    fn same_named_notes_get_path_qualified_links() {
        let terms = same_named_terms("");
        let text = format!("{NOTE}A chair and a seat.\n\n| Role |\n|---|\n| none |\n");
        let linked = link(&terms, "knowledge/n.md", &text);
        assert_eq!(
            linked,
            format!(
                "{NOTE}A [[concepts/Chair|chair]] and a [[knowledge/Chair|seat]].\n\n\
                 | Role |\n|---|\n| none |\n"
            )
        );
        assert_eq!(link(&terms, "knowledge/n.md", &linked), linked);
        let table = format!("{NOTE}| Role |\n|---|\n| seat |\n");
        let linked = link(&terms, "knowledge/n.md", &table);
        assert_eq!(
            linked,
            format!("{NOTE}| Role |\n|---|\n| [[knowledge/Chair\\|seat]] |\n")
        );
        assert_eq!(link(&terms, "knowledge/n.md", &linked), linked);
    }

    #[test]
    fn existing_links_count_only_for_the_note_they_name() {
        let terms = same_named_terms("");
        let concept = "[[concepts/Chair|chair]]";
        let other = "[[knowledge/Chair|seat]]";
        for (existing, chair, seat) in [
            ("[[knowledge/Chair#Limits|here]]", concept, "seat"),
            ("[[concepts/Chair.md]]", "chair", other),
            ("[[Chair#Limits]]", "chair", other),
            ("[[seat|here]]", concept, "seat"),
            ("[[archive/Chair]]", concept, other),
        ] {
            let text = format!("{NOTE}{existing}: a chair and a seat.\n");
            assert_eq!(
                link(&terms, "knowledge/n.md", &text),
                format!("{NOTE}{existing}: a {chair} and a {seat}.\n"),
                "{existing}"
            );
        }
    }

    #[test]
    fn exceptions_follow_an_explicit_path() {
        let terms =
            same_named_terms("bench -> [[knowledge/Chair#Limits]]\nstool -> archive/Chair\n");
        let text = format!("{NOTE}A bench and a stool.\n");
        assert_eq!(
            link(&terms, "knowledge/n.md", &text),
            format!("{NOTE}A [[knowledge/Chair|bench]] and a stool.\n")
        );
    }

    #[test]
    fn file_forms_include_module_paths_and_skip_shared_suffixes() {
        let terms = fixture_terms();
        let text = format!(
            "{NOTE}See vault::lint, crate::vault::lint and crate::vault; mod.rs is shared.\n"
        );
        assert_eq!(
            link(&terms, "knowledge/m.md", &text),
            format!(
                "{NOTE}See [[vault-lint.rs|vault::lint]], crate::vault::lint \
                 and crate::vault; mod.rs is shared.\n"
            )
        );
        let ambiguous: Vec<&str> = terms.ambiguous().iter().map(|a| a.form.as_str()).collect();
        assert_eq!(ambiguous, ["crate::vault", "room lock"]);
    }

    #[test]
    fn comments_regions_tags_and_multiline_blocks_stay_untouched() {
        let terms = fixture_terms();
        let text = format!(
            "{NOTE}<!-- roomia:gen files -->\nvault.rs\n<!-- roomia:end files -->\n\
             a <!-- chair\nvault.rs --> chair #chair\nSetext chair\n---\n> ```\n> chair\n> ```\n"
        );
        assert_eq!(
            link(&terms, "knowledge/c.md", &text),
            format!(
                "{NOTE}<!-- roomia:gen files -->\nvault.rs\n<!-- roomia:end files -->\n\
                 a <!-- chair\nvault.rs --> [[Chair|chair]] #chair\nSetext chair\n---\n> ```\n> chair\n> ```\n"
            )
        );
    }

    #[test]
    fn broken_links_become_page_links_or_code() {
        let notes = [("concepts/Chair.md".to_owned(), Note::parse(""))];
        let wiki = [
            "wiki/files/crates/a/src/unix.rs.md".to_owned(),
            "wiki/files/crates/a/src/lib.rs.md".to_owned(),
            "wiki/files/crates/b/src/lib.rs.md".to_owned(),
        ];
        let repair = Repair::new(&notes, &wiki);
        let text = format!(
            "{NOTE}[[Chair]] [[crates/a/src/unix.rs]] [[src/unix.rs:12|here]] \
             [[wiki/crates/a/src/unix.rs]]\n[[full/path]] [[lib.rs]] `[[full/path]]`\n\
             | [[unix.rs]] |\n```\n[[full/path]]\n```\n"
        );
        let page = "wiki/files/crates/a/src/unix.rs";
        let (repaired, count) = repair.text(&text);
        assert_eq!(
            repaired,
            format!(
                "{NOTE}[[Chair]] [[{page}|crates/a/src/unix.rs]] [[{page}|here]] \
                 [[{page}|wiki/crates/a/src/unix.rs]]\n`full/path` `lib.rs` `[[full/path]]`\n\
                 | [[{page}\\|unix.rs]] |\n```\n[[full/path]]\n```\n"
            )
        );
        assert_eq!(count, 6);
        assert_eq!(repair.text(&repaired), (repaired.clone(), 0));
        assert_eq!(
            repair.page("crates/a/src/unix.rs"),
            Some(format!("[[{page}|crates/a/src/unix.rs]]"))
        );
        assert_eq!(repair.page("src/unix.rs"), None);
    }

    #[test]
    fn only_roomia_notes_are_repaired() {
        let roomia = "---\nwriter: roomia\n---\n";
        assert!(repairable("sessions/2026-12/Job a.md", roomia));
        assert!(!repairable("user/a.md", roomia));
        assert!(!repairable("decisions/a.md", roomia));
        assert!(!repairable("knowledge/a.md", NOTE));
        assert!(!repairable("knowledge/a.md", "no front matter\n"));
    }

    #[test]
    fn plan_lists_each_edit() {
        let terms = fixture_terms();
        let text = format!("{NOTE}chairs and `merge_queue.rs`\n");
        let plan = plan(&terms, "knowledge/p.md", &text);
        let summary: Vec<(&str, &str, &str)> = plan
            .edits
            .iter()
            .map(|e| {
                (
                    e.target.as_str(),
                    e.surface.as_str(),
                    e.replacement.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("Chair", "chairs", "[[Chair|chairs]]"),
                ("merge_queue.rs", "merge_queue.rs", "[[merge_queue.rs]]"),
            ]
        );
        assert_eq!(plan.len(), 2);
    }

    /// T30 pilot cases: first mention only, shared and test-folder aliases, no self links.
    #[test]
    fn pilot_cases() {
        let dir = format!("{FIXTURES}/pilot");
        let read = |name: &str| fs::read_to_string(format!("{dir}/{name}")).unwrap();
        let targets: Vec<Target> = serde_json::from_str(&read("notes.json")).unwrap();
        let terms = term_table(targets, &Exceptions::default());
        for (case, path) in [
            ("first-mention", "knowledge/first-mention.md"),
            ("ambiguous-alias", "knowledge/ambiguous-alias.md"),
            ("own-note", "files/grid.rs.md"),
        ] {
            let input = read(&format!("{case}.in.md"));
            let once = link(&terms, path, &input);
            assert_eq!(once, read(&format!("{case}.out.md")), "case {case}");
            assert_eq!(link(&terms, path, &once), once, "idempotent {case}");
        }
    }

    #[test]
    fn concept_wins_and_test_notes_own_no_generic_alias() {
        let dir = format!("{FIXTURES}/pilot");
        let targets: Vec<Target> =
            serde_json::from_str(&fs::read_to_string(format!("{dir}/notes.json")).unwrap())
                .unwrap();
        let terms = term_table(targets, &Exceptions::default());
        assert_eq!(
            terms.resolve("view").map(|t| t.title.as_str()),
            Some("View")
        );
        assert!(terms.resolve("cells").is_none());
        assert!(terms.ambiguous().is_empty());
    }
}
