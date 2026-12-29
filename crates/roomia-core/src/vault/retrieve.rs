//! Retrieval: vault pointers for a job (candidate paths, prefix matching, term matches from the
//! task text, the recent-failure line, `[proposed]` and `[unverified]` markers, ranking, caps and
//! prompt formatting), `roomia vault find TERM` and `roomia vault log`.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt::Write as _,
    fs,
    path::Path,
};

use anyhow::Result;
use chrono::{DateTime, Duration, FixedOffset, Local};

use super::{
    Found, Vault, index,
    link::{self, EXCEPTIONS_FILE, Exceptions, Target, Terms},
    note::Note,
    schema::{Kind, Ownership},
    stale::{Project, Staleness},
};

/// Maximum standing (`scope: room`) rules injected into a job prompt and allowed in the vault.
pub const MAX_ROOM_RULES: usize = 3;
/// Maximum matched notes (by path, then by terms in the task, then by `keys`) injected into a job
/// prompt.
pub const MAX_POINTER_MATCHES: usize = 5;
/// Days a failed, blocked or timed-out session on a path in scope stays in the pointers.
pub const FAILURE_DAYS: i64 = 14;
/// The most bytes `roomia vault find` prints.
pub const FIND_BYTES: usize = 600;
/// The most notes `roomia vault find` lists.
pub const FIND_HITS: usize = 5;
/// Session outcomes the recent-failure line reports.
const FAILED_OUTCOMES: [&str; 3] = ["failed", "blocked", "timeout"];
/// The longest error text on the recent-failure line, in characters.
const FAILURE_ERROR_CHARS: usize = 160;

const HEADER: &str = "Vault (open a note only if it matters; run `roomia vault notes PATH` before editing outside these paths):";

/// The formatted vault pointer block for a job prompt and its metrics metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pointers {
    /// Formatted header and bullet lines, empty when nothing matched and no standing rule exists.
    pub block: String,
    /// Vault-relative paths of the notes shown, in prompt order.
    pub shown: Vec<String>,
    pub lines: usize,
    pub tokens: usize,
    pub stale: usize,
}

/// One note `roomia vault find` lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindHit {
    /// The note's path inside the vault.
    pub path: String,
    pub kind: String,
    pub status: Option<String>,
    /// The staleness label when the note's anchors may be out of date.
    pub stale: Option<&'static str>,
    pub summary: String,
    /// `[proposed]`, `[unverified]` or both, space-separated; empty when neither applies.
    pub markers: String,
    /// The first section of the body as one line.
    pub section: String,
}

/// What `roomia vault log` filters on; `None` lets everything through.
#[derive(Clone, Debug, Default)]
pub struct LogFilter<'a> {
    /// Agent id, account or leader of the session.
    pub agent: Option<&'a str>,
    /// A note name or any form of it (path, alias, term), resolved through the term table.
    pub about: Option<&'a str>,
    pub outcome: Option<&'a str>,
    /// `YYYY-MM-DD`; sessions started on or after it.
    pub since: Option<&'a str>,
}

/// One session `roomia vault log` lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRow {
    /// The session note's title, such as `Job ab12c (2026-12-07)`.
    pub title: String,
    pub path: String,
    /// `YYYY-MM-DD HH:MM` when known, else the note's date.
    pub when: String,
    /// The account, else the agent, else the leader.
    pub who: String,
    pub outcome: String,
    pub summary: String,
    started: String,
}

impl Vault {
    /// Selects up to [`MAX_ROOM_RULES`] standing rules (`scope: room`) plus up to
    /// [`MAX_POINTER_MATCHES`] matched notes for a job with `task` text and `candidate_paths`:
    /// path matches first, then notes the task names through the term table, then `keys`. A
    /// failed, blocked or timed-out session from the last [`FAILURE_DAYS`] days that touched a
    /// candidate path adds one `Failed here:` line. Proposed decisions are shown, marked.
    pub fn pointers(&self, task: &str, candidate_paths: &[String]) -> Result<Pointers> {
        self.pointers_at(task, candidate_paths, Local::now().fixed_offset())
    }

    fn pointers_at(
        &self,
        task: &str,
        candidate_paths: &[String],
        now: DateTime<FixedOffset>,
    ) -> Result<Pointers> {
        if !self.exists() {
            return Ok(Pointers::default());
        }
        let _lock = self.lock()?;
        let project = Project::open(&self.workspace);
        let mut index = self.load_index();
        let before = serde_json::to_string(&index)?;
        let (notes, superseded) = self.prepare_index(&mut index, &project)?;
        let key = project.cache_key();

        let queries = normalize_queries(candidate_paths);
        let mut rules = Vec::new();
        let mut path_matches: Vec<Found> = Vec::new();

        for (rel, note) in &notes {
            if !is_pointed(rel, note, &superseded) {
                continue;
            }
            let Some(entry) = index.notes.get(rel) else {
                continue;
            };
            if is_room_rule(note) && super::is_active_note(rel, note, &superseded) {
                let state = super::cached_note_state(&mut index.cache, &project, rel, entry, &key);
                rules.push(Found {
                    path: rel.clone(),
                    note: note.clone(),
                    state,
                    by_folder: false,
                });
                continue;
            }
            let by_folder = queries
                .iter()
                .filter_map(|query| super::matches(&entry.anchors, query))
                .reduce(|acc, next| acc && next);
            if let Some(by_folder) = by_folder {
                let state = super::cached_note_state(&mut index.cache, &project, rel, entry, &key);
                path_matches.push(Found {
                    path: rel.clone(),
                    note: note.clone(),
                    state,
                    by_folder,
                });
            }
        }

        rules.sort_by(|a, b| {
            a.state
                .is_stale()
                .cmp(&b.state.is_stale())
                .then(b.note.created().cmp(&a.note.created()))
                .then(a.path.cmp(&b.path))
        });
        rules.truncate(MAX_ROOM_RULES);

        sort_matches(&mut path_matches);
        path_matches.truncate(MAX_POINTER_MATCHES);

        let mut matches = path_matches;
        if matches.len() < MAX_POINTER_MATCHES {
            let terms = terms_of(&notes);
            let chosen: BTreeSet<String> = rules
                .iter()
                .chain(matches.iter())
                .map(|found| found.path.clone())
                .collect();
            let mut term_matches = Vec::new();
            for rel in mentions(&terms, task) {
                if term_matches.len() + matches.len() >= MAX_POINTER_MATCHES {
                    break;
                }
                let Some(note) = notes.get(&rel) else {
                    continue;
                };
                if chosen.contains(&rel)
                    || !is_pointed(&rel, note, &superseded)
                    || note.belongs_to_user()
                    || !is_reference_kind(note)
                {
                    continue;
                }
                let Some(entry) = index.notes.get(&rel) else {
                    continue;
                };
                let state = super::cached_note_state(&mut index.cache, &project, &rel, entry, &key);
                term_matches.push(Found {
                    path: rel,
                    note: note.clone(),
                    state,
                    by_folder: false,
                });
            }
            matches.extend(term_matches);
        }
        if matches.len() < MAX_POINTER_MATCHES {
            let remaining = MAX_POINTER_MATCHES - matches.len();
            let chosen: BTreeSet<&str> = rules
                .iter()
                .chain(matches.iter())
                .map(|found| found.path.as_str())
                .collect();
            let mut key_matches = Vec::new();
            for (rel, note) in &notes {
                if chosen.contains(rel.as_str()) || !is_pointed(rel, note, &superseded) {
                    continue;
                }
                let Some(entry) = index.notes.get(rel) else {
                    continue;
                };
                if note.belongs_to_user() && entry.anchors.is_empty() {
                    continue;
                }
                if note
                    .keys()
                    .into_iter()
                    .any(|kw| !kw.trim().is_empty() && has_whole_word(task, kw.trim()))
                {
                    let state =
                        super::cached_note_state(&mut index.cache, &project, rel, entry, &key);
                    key_matches.push(Found {
                        path: rel.clone(),
                        note: note.clone(),
                        state,
                        by_folder: false,
                    });
                }
            }
            sort_matches(&mut key_matches);
            key_matches.truncate(remaining);
            matches.extend(key_matches);
        }

        let failure = recent_failure(&notes, &queries, now);

        if serde_json::to_string(&index)? != before {
            self.save_index(&index)?;
        }

        Ok(format_pointers(&rules, &matches, failure.as_deref()))
    }

    /// The notes `roomia vault find TERM` lists, best first, at most [`FIND_HITS`]: notes the
    /// term names through the term table, then notes whose title, aliases or summary contain it,
    /// then notes whose body does (case-insensitive). Session and day notes only come through
    /// the term table; `roomia vault log` lists those.
    pub fn find(&self, term: &str) -> Result<Vec<FindHit>> {
        self.find_up_to(term, FIND_HITS)
    }

    /// [`Vault::find`] without the [`FIND_HITS`] cap: every match, in the same order.
    pub fn find_all(&self, term: &str) -> Result<Vec<FindHit>> {
        self.find_up_to(term, usize::MAX)
    }

    fn find_up_to(&self, term: &str, limit: usize) -> Result<Vec<FindHit>> {
        let term = term.trim();
        if !self.exists() || term.is_empty() {
            return Ok(Vec::new());
        }
        let _lock = self.lock()?;
        let project = Project::open(&self.workspace);
        let mut index = self.load_index();
        let before = serde_json::to_string(&index)?;
        let (notes, _) = self.prepare_index(&mut index, &project)?;
        let key = project.cache_key();
        let terms = terms_of(&notes);

        let mut chosen: Vec<String> = mentions(&terms, term)
            .into_iter()
            .filter(|rel| notes.contains_key(rel))
            .collect();
        let needle = term.to_lowercase();
        let mut named = Vec::new();
        let mut in_body = Vec::new();
        for (rel, note) in &notes {
            if chosen.contains(rel)
                || rel == EXCEPTIONS_FILE
                || matches!(note.kind(), Some(Kind::Session | Kind::Day))
            {
                continue;
            }
            let title = Path::new(rel)
                .file_stem()
                .and_then(OsStr::to_str)
                .unwrap_or_default();
            let in_name = std::iter::once(title)
                .chain(note.aliases())
                .chain(note.summary())
                .any(|text| text.to_lowercase().contains(&needle));
            if in_name {
                named.push(rel.clone());
            } else if note.body.to_lowercase().contains(&needle) {
                in_body.push(rel.clone());
            }
        }
        // Retired notes go last in each group.
        for group in [&mut named, &mut in_body] {
            group.sort_by_key(|rel| !notes.get(rel).is_some_and(super::is_active));
        }
        chosen.extend(named);
        chosen.extend(in_body);
        chosen.truncate(limit);

        let mut hits = Vec::with_capacity(chosen.len());
        for rel in chosen {
            let Some(note) = notes.get(&rel) else {
                continue;
            };
            let stale = index.notes.get(&rel).and_then(|entry| {
                if entry.anchors.is_empty() {
                    return None;
                }
                let state = super::cached_note_state(&mut index.cache, &project, &rel, entry, &key);
                state.is_stale().then(|| state.label())
            });
            let found = Found {
                path: rel.clone(),
                note: note.clone(),
                state: Staleness::Fresh,
                by_folder: false,
            };
            hits.push(FindHit {
                kind: found.kind().to_owned(),
                status: note.status().map(str::to_owned),
                stale,
                summary: found.summary(),
                markers: markers(note).join(" "),
                section: first_section(note),
                path: rel,
            });
        }
        if serde_json::to_string(&index)? != before {
            self.save_index(&index)?;
        }
        Ok(hits)
    }

    /// The session notes under `sessions/` that pass `filter`, newest first.
    pub fn log(&self, filter: &LogFilter<'_>) -> Result<Vec<LogRow>> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        super::list_notes(
            &self.root,
            &self.root.join(Kind::Session.folder()),
            &mut files,
        );
        let about = filter
            .about
            .map(str::trim)
            .filter(|about| !about.is_empty())
            .map(|about| self.about_needles(about));
        let mut rows = Vec::new();
        for rel in files {
            let Ok(text) = fs::read_to_string(self.root.join(&rel)) else {
                continue;
            };
            let note = Note::parse(&text);
            if note.kind() != Some(Kind::Session) {
                continue;
            }
            let field = |key: &str| note.field(key).unwrap_or_default().trim().to_owned();
            if let Some(agent) = filter
                .agent
                .map(str::trim)
                .filter(|agent| !agent.is_empty())
                && !["agent", "account", "leader"]
                    .iter()
                    .any(|key| field(key).eq_ignore_ascii_case(agent))
            {
                continue;
            }
            let outcome = field("outcome");
            if let Some(wanted) = filter.outcome.map(str::trim).filter(|o| !o.is_empty())
                && !outcome.eq_ignore_ascii_case(wanted)
            {
                continue;
            }
            let title = Path::new(&rel)
                .file_stem()
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned();
            let started = ["started", "ended"]
                .iter()
                .map(|key| field(key))
                .find(|value| !value.is_empty())
                .unwrap_or_default();
            let date = started
                .get(..10)
                .map(str::to_owned)
                .or_else(|| session_date(&title))
                .or_else(|| note.created().map(str::to_owned))
                .unwrap_or_default();
            if let Some(since) = filter
                .since
                .map(str::trim)
                .filter(|since| !since.is_empty())
                && date.as_str() < since
            {
                continue;
            }
            if let Some(needles) = &about {
                let lower = text.to_lowercase();
                if !needles.iter().any(|needle| lower.contains(needle.as_str())) {
                    continue;
                }
            }
            let when = match started.get(11..16) {
                Some(time) if started.len() > 16 => format!("{date} {time}"),
                _ => date,
            };
            let who = ["account", "agent", "leader"]
                .iter()
                .map(|key| field(key))
                .find(|value| !value.is_empty())
                .unwrap_or_default();
            rows.push(LogRow {
                title,
                path: rel,
                when,
                who,
                outcome,
                summary: note.summary().unwrap_or_default().to_owned(),
                started,
            });
        }
        rows.sort_by(|a, b| {
            b.started
                .cmp(&a.started)
                .then(b.when.cmp(&a.when))
                .then(b.title.cmp(&a.title))
        });
        Ok(rows)
    }

    /// Lowercase texts a session mentioning `about` contains: the text itself, and for each note
    /// the term table resolves it to, `[[Title`, its aliases and its source paths.
    fn about_needles(&self, about: &str) -> Vec<String> {
        let mut files = Vec::new();
        super::list_notes(&self.root, &self.root, &mut files);
        let notes: BTreeMap<String, Note> = files
            .into_iter()
            .filter_map(|rel| {
                let text = fs::read_to_string(self.root.join(&rel)).ok()?;
                Some((rel, Note::parse(&text)))
            })
            .collect();
        let terms = terms_of(&notes);
        let mut needles = vec![about.to_lowercase()];
        for rel in mentions(&terms, about) {
            let Some(target) = terms.targets().iter().find(|target| target.path == rel) else {
                continue;
            };
            // A bare `[[Title` belongs to one note only; the others are linked by path.
            if terms.named(&target.title).map(|named| &named.path) == Some(&target.path) {
                needles.push(format!("[[{}", target.title.to_lowercase()));
            }
            let path = target.path.strip_suffix(".md").unwrap_or(&target.path);
            needles.push(format!("[[{}", path.to_lowercase()));
            needles.extend(target.aliases.iter().map(|alias| alias.to_lowercase()));
            needles.extend(target.paths.iter().map(|path| path.to_lowercase()));
        }
        needles.retain(|needle| needle.chars().count() >= 2);
        needles.sort();
        needles.dedup();
        needles
    }

    /// Number of `proposed` decisions waiting for the leader, for the briefing.
    pub fn proposed_decisions_count(&self) -> Result<usize> {
        if !self.exists() {
            return Ok(0);
        }
        let mut index = self.load_index();
        let notes = self.scan(&mut index)?;
        let superseded = super::superseded_stems(&notes);
        Ok(notes
            .iter()
            .filter(|(rel, note)| {
                let stem = Path::new(rel.as_str()).file_stem().and_then(OsStr::to_str);
                !note.belongs_to_user()
                    && note.kind() == Some(Kind::Decision)
                    && note.status() == Some("proposed")
                    && !stem.is_some_and(|stem| superseded.contains(stem))
            })
            .count())
    }

    /// Active standing rules (`type: rule`, `scope: room`) currently in the vault.
    pub fn active_room_rules_count(&self) -> Result<usize> {
        if !self.exists() {
            return Ok(0);
        }
        let mut index = self.load_index();
        let notes = self.scan(&mut index)?;
        Ok(room_rules_count(&notes))
    }

    pub(super) fn check_room_rule_update(&self, path: &str, updated: &Note) -> Result<()> {
        let mut notes = self.scan(&mut self.load_index())?;
        let before = room_rules_count(&notes);
        notes.insert(path.to_owned(), updated.clone());
        let after = room_rules_count(&notes);
        anyhow::ensure!(
            after <= MAX_ROOM_RULES || after <= before,
            "cannot add another room rule: {MAX_ROOM_RULES} standing rules already exist (retire or supersede one first)"
        );
        Ok(())
    }
    /// Counts active notes anchored to any of `changed_paths` that were not in `shown` (excluding
    /// notes filed by `exclude_job`).
    pub fn misses(
        &self,
        changed_paths: &[String],
        shown: &[String],
        exclude_job: &str,
    ) -> Result<usize> {
        if !self.exists() || changed_paths.is_empty() {
            return Ok(0);
        }
        let _lock = self.lock()?;
        let project = Project::open(&self.workspace);
        let mut index = self.load_index();
        let before = serde_json::to_string(&index)?;
        let (notes, superseded) = self.prepare_index(&mut index, &project)?;

        let queries = normalize_queries(changed_paths);
        let shown_set: BTreeSet<&str> = shown.iter().map(String::as_str).collect();
        let mut missed = BTreeSet::new();

        for (rel, note) in &notes {
            if shown_set.contains(rel.as_str())
                || note.job() == Some(exclude_job)
                || !super::is_active_note(rel, note, &superseded)
            {
                continue;
            }
            let Some(entry) = index.notes.get(rel) else {
                continue;
            };
            if queries
                .iter()
                .any(|query| super::matches(&entry.anchors, query).is_some())
            {
                missed.insert(rel.as_str());
            }
        }

        if serde_json::to_string(&index)? != before {
            self.save_index(&index)?;
        }
        Ok(missed.len())
    }

    fn prepare_index(
        &self,
        index: &mut index::VaultIndex,
        project: &Project,
    ) -> Result<(BTreeMap<String, Note>, BTreeSet<String>)> {
        let notes = self.scan(index)?;
        let key = project.cache_key();
        if index.cache.key != key {
            index.cache.key.clone_from(&key);
            index.cache.states.clear();
        }
        if key.is_some() {
            let mut memo = super::stale::Renames::new();
            for entry in index.notes.values_mut() {
                if !entry.anchors.is_empty() && entry.followed != key {
                    project.follow(entry, &mut memo);
                    entry.followed.clone_from(&key);
                }
            }
        }
        let superseded = super::superseded_stems(&notes);
        Ok((notes, superseded))
    }
}

/// A standing rule: an old `rule`, or a `decision` the leader accepted, with `scope: room`. A
/// proposed (or rejected) decision is never a rule.
pub(super) fn is_room_rule(note: &Note) -> bool {
    !note.belongs_to_user()
        && note.scope() == Some("room")
        && match note.note_type() {
            Some("rule") => note.status() != Some("proposed"),
            Some("decision") => note.status() == Some("accepted"),
            _ => false,
        }
}

fn room_rules_count(notes: &BTreeMap<String, Note>) -> usize {
    let superseded = super::superseded_stems(notes);
    notes
        .iter()
        .filter(|(rel, note)| super::is_active_note(rel, note, &superseded) && is_room_rule(note))
        .count()
}

fn sort_matches(matches: &mut [Found]) {
    matches.sort_by(|a, b| {
        super::type_rank(&a.note)
            .cmp(&super::type_rank(&b.note))
            .then(a.by_folder.cmp(&b.by_folder))
            .then(a.state.is_stale().cmp(&b.state.is_stale()))
            .then(b.note.created().cmp(&a.note.created()))
            .then(a.path.cmp(&b.path))
    });
}

/// Active, or a proposed note nothing supersedes: proposed decisions are shown, marked.
fn is_pointed(rel: &str, note: &Note, superseded: &BTreeSet<String>) -> bool {
    if super::is_active_note(rel, note, superseded) {
        return true;
    }
    let stem = Path::new(rel).file_stem().and_then(OsStr::to_str);
    note.status() == Some("proposed") && !stem.is_some_and(|stem| superseded.contains(stem))
}

/// Notes worth pointing at from a task's words: not sessions, days, agent pages or maps.
fn is_reference_kind(note: &Note) -> bool {
    !matches!(
        note.kind(),
        Some(Kind::Session | Kind::Day | Kind::Agent | Kind::Map)
    )
}

/// `proposed` for a proposed note; `unverified` for a collective note (file, module, command,
/// setting, screen, program, concept) whose `verified_by` is empty.
fn markers(note: &Note) -> Vec<&'static str> {
    let mut out = Vec::new();
    if note.status() == Some("proposed") {
        out.push("[proposed]");
    }
    // Only the new type names: an old `how` reads as a concept but never had a reviewer.
    let kind = note
        .note_type()
        .and_then(|name| Kind::ALL.into_iter().find(|kind| kind.name() == name));
    let unverified = note
        .field("verified_by")
        .is_none_or(|by| by.trim().is_empty())
        && note.list("verified_by").is_empty();
    if !note.belongs_to_user()
        && kind.is_some_and(|kind| kind.ownership() == Ownership::Collective)
        && unverified
    {
        out.push("[unverified]");
    }
    out
}

/// The term table over `notes` and the vault's `exceptions.md`.
fn terms_of(notes: &BTreeMap<String, Note>) -> Terms {
    let exceptions = notes
        .get(EXCEPTIONS_FILE)
        .map(|note| Exceptions::parse(&note.render()))
        .unwrap_or_default();
    let targets = notes
        .iter()
        .filter(|(rel, _)| rel.as_str() != EXCEPTIONS_FILE)
        .map(|(rel, note)| Target::from_note(rel, note))
        .collect();
    link::term_table(targets, &exceptions)
}

/// Vault paths of the notes `text` names through the term table or an explicit `[[link]]`, in
/// order of first mention. Matching follows the linker: headings, fenced code and inline code
/// (unless it is exactly a file, command or setting form) name nothing.
fn mentions(terms: &Terms, text: &str) -> Vec<String> {
    // The linker leaves notes without a writer alone, so the text goes in as a roomia note.
    let wrapped = format!("---\nwriter: {}\n---\n{text}", super::CODE_WRITER);
    let mut found: Vec<(usize, String)> = link::plan(terms, "", &wrapped)
        .edits
        .into_iter()
        .map(|edit| (edit.range.start, edit.path))
        .collect();
    found.extend(
        terms
            .linked(&wrapped)
            .into_iter()
            .map(|(at, target)| (at, target.path.clone())),
    );
    found.sort();
    let mut out: Vec<String> = Vec::new();
    for (_, path) in found {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// `Failed here: [[Job x (date)]]: <error>` for the newest failed, blocked or timed-out job
/// session started in the last [`FAILURE_DAYS`] days whose changed files or task touch one of
/// `queries` (normalized workspace paths, a folder covering what is under it).
fn recent_failure(
    notes: &BTreeMap<String, Note>,
    queries: &[String],
    now: DateTime<FixedOffset>,
) -> Option<String> {
    if queries.is_empty() {
        return None;
    }
    let oldest = now - Duration::days(FAILURE_DAYS);
    let mut best: Option<(DateTime<FixedOffset>, String, String)> = None;
    for (rel, note) in notes {
        if note.kind() != Some(Kind::Session) || note.job().is_none() {
            continue;
        }
        let outcome = note.field("outcome").unwrap_or_default().trim();
        if !FAILED_OUTCOMES.contains(&outcome) {
            continue;
        }
        let Some(started) = note
            .field("started")
            .and_then(|text| DateTime::parse_from_rfc3339(text.trim()).ok())
        else {
            continue;
        };
        if started < oldest || started > now + Duration::days(1) {
            continue;
        }
        if best.as_ref().is_some_and(|(at, _, _)| *at >= started) {
            continue;
        }
        let touched = session_paths(note);
        let hit = touched.iter().any(|path| {
            queries.iter().any(|query| {
                path == query || super::under(path, query) || super::under(query, path)
            })
        });
        if !hit {
            continue;
        }
        let title = Path::new(rel)
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
            .to_owned();
        let error = session_error(note).unwrap_or_else(|| outcome.to_owned());
        best = Some((started, title, error));
    }
    best.map(|(_, title, error)| {
        format!(
            "Failed here: [[{title}]]: {}",
            clip_chars(&error, FAILURE_ERROR_CHARS)
        )
    })
}

/// Workspace paths a job session touched: its `- Changed:` files and the paths in its task
/// quote.
fn session_paths(note: &Note) -> Vec<String> {
    let mut out = Vec::new();
    let mut task = String::new();
    for line in note.body.lines() {
        if let Some(files) = line.strip_prefix("- Changed:") {
            out.extend(
                files
                    .split(',')
                    .filter_map(|file| index::normalize(file.trim()))
                    .filter(|file| !file.is_empty()),
            );
        } else if let Some(quoted) = line.strip_prefix('>') {
            task.push_str(quoted);
            task.push('\n');
        }
    }
    // Paths without a slash or extension only count when they exist; a session has no
    // workspace to check, so only clear path shapes count.
    out.extend(extract_paths(&task, Path::new("/nonexistent-workspace")));
    out
}

/// The first line of the session's `- Error:` (else `- Violation:`) header detail.
fn session_error(note: &Note) -> Option<String> {
    for label in ["- Error:", "- Violation:", "- Merge:"] {
        if let Some(text) = note
            .body
            .lines()
            .find_map(|line| line.strip_prefix(label))
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_owned());
        }
    }
    None
}

/// The date in a session title such as `Job ab12c (2026-12-07)`.
fn session_date(title: &str) -> Option<String> {
    title
        .rsplit_once(" (")
        .and_then(|(_, date)| date.strip_suffix(')'))
        .filter(|date| date.len() == 10)
        .map(str::to_owned)
}

/// The first section of a note's body as one line: the text under its first `##` heading, else
/// the first paragraph after the summary line. Generated-region markers and comments are
/// dropped.
fn first_section(note: &Note) -> String {
    let lines: Vec<&str> = note.body.lines().map(str::trim).collect();
    let summary = note.summary().unwrap_or_default().trim();
    let keep = |line: &str| {
        !line.is_empty() && !line.starts_with("<!--") && !line.starts_with("```") && line != summary
    };
    let mut text: Vec<&str> = Vec::new();
    match lines.iter().position(|line| line.starts_with("## ")) {
        Some(start) => {
            for &line in &lines[start + 1..] {
                if line.starts_with('#') {
                    break;
                }
                if keep(line) {
                    text.push(line);
                }
            }
        }
        None => {
            for &line in &lines {
                if line.starts_with('#') || !keep(line) {
                    if text.is_empty() {
                        continue;
                    }
                    break;
                }
                text.push(line);
            }
        }
    }
    text.join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// At most `max` characters of `text`, on one line, with `…` when cut.
fn clip_chars(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// At most `max` bytes of `text` on a character boundary, with `…` when cut.
fn clip_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let ellipsis = '…'.len_utf8();
    if max < ellipsis {
        return String::new();
    }
    let mut end = max - ellipsis;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", text[..end].trim_end())
}

/// What `roomia vault find TERM` prints, at most [`FIND_BYTES`] bytes: per note one line with
/// path, type, status, staleness, markers and summary, then as much of its first section as the
/// budget leaves, indented.
pub fn format_find(term: &str, hits: &[FindHit]) -> String {
    if hits.is_empty() {
        let line = format!(
            "No vault note matches {}. Try `grep -ril` in the vault.",
            term.trim()
        );
        return clip_bytes(&line, FIND_BYTES - 1) + "\n";
    }
    let heads: Vec<String> = hits
        .iter()
        .map(|hit| {
            let mut tags = vec![hit.kind.clone()];
            tags.extend(hit.status.clone());
            tags.extend(hit.stale.map(str::to_owned));
            let mut head = format!("- {} ({})", hit.path, tags.join(", "));
            if !hit.markers.is_empty() {
                head.push(' ');
                head.push_str(&hit.markers);
            }
            if !hit.summary.is_empty() {
                head.push_str(": ");
                head.push_str(&hit.summary);
            }
            head.push('\n');
            head
        })
        .collect();
    // Keep as many heads as fit, then share what is left among their sections.
    let mut kept = 0;
    let mut used = 0;
    for head in &heads {
        if used + head.len() > FIND_BYTES {
            break;
        }
        used += head.len();
        kept += 1;
    }
    if kept == 0 {
        return clip_bytes(heads[0].trim_end(), FIND_BYTES - 1) + "\n";
    }
    let with_section = hits[..kept]
        .iter()
        .filter(|hit| !hit.section.is_empty())
        .count();
    // Each section costs two spaces of indent and a newline besides its text.
    let share = (FIND_BYTES - used)
        .checked_div(with_section)
        .unwrap_or(0)
        .saturating_sub(3);
    let mut out = String::with_capacity(FIND_BYTES);
    for (head, hit) in heads.iter().zip(hits).take(kept) {
        out.push_str(head);
        if share >= 24 && !hit.section.is_empty() {
            let _ = writeln!(out, "  {}", clip_bytes(&hit.section, share));
        }
    }
    out
}

/// What `roomia vault log` prints: one line per session, newest first.
pub fn format_log(rows: &[LogRow]) -> String {
    if rows.is_empty() {
        return "No sessions match.\n".to_owned();
    }
    let mut out = String::new();
    for row in rows {
        let _ = write!(
            out,
            "- {} {} {} [[{}]]",
            row.when, row.who, row.outcome, row.title
        );
        if !row.summary.is_empty() {
            let _ = write!(out, ": {}", row.summary);
        }
        out.push('\n');
    }
    out
}

fn format_pointers(rules: &[Found], matches: &[Found], failure: Option<&str>) -> Pointers {
    if rules.is_empty() && matches.is_empty() && failure.is_none() {
        return Pointers::default();
    }
    let mut block = String::from(HEADER);
    let mut shown = Vec::with_capacity(rules.len() + matches.len());
    let mut stale = 0;

    for found in rules.iter().chain(matches.iter()) {
        let _ = write!(
            block,
            "\n- {} {}: {}",
            found.kind(),
            found.path,
            found.summary()
        );
        for marker in markers(&found.note) {
            block.push(' ');
            block.push_str(marker);
        }
        if found.state.is_stale() {
            stale += 1;
            let slug = Path::new(&found.path)
                .file_stem()
                .and_then(OsStr::to_str)
                .unwrap_or("note");
            let _ = write!(
                block,
                " [maybe outdated: roomia note ok {slug} if still true]"
            );
        }
        shown.push(found.path.clone());
    }
    let mut lines = shown.len();
    if let Some(failure) = failure {
        let _ = write!(block, "\n- {failure}");
        lines += 1;
    }

    let tokens = block.len().div_ceil(4);
    Pointers {
        block,
        shown,
        lines,
        tokens,
        stale,
    }
}

fn normalize_queries(paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in paths {
        let base = raw.split('#').next().unwrap_or_default().trim();
        if let Some(norm) = index::normalize(base)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
    }
    out
}

/// Extracts workspace-relative path candidates from task text.
pub fn extract_paths(task: &str, workspace: &Path) -> Vec<String> {
    let canonical_ws = roomia_platform::fs::canonicalize(workspace).ok();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for token in task.split_whitespace() {
        let trimmed = trim_token(token);
        if trimmed.is_empty() || trimmed.contains("://") || trimmed.contains('@') {
            continue;
        }
        let without_anchor = trimmed.split('#').next().unwrap_or_default();
        let without_line = strip_line_suffix(without_anchor);
        let had_slash = without_line.ends_with('/');
        let rel = if Path::new(without_line).is_absolute() {
            let p = Path::new(without_line);
            let stripped = p.strip_prefix(workspace).ok().or_else(|| {
                canonical_ws
                    .as_deref()
                    .and_then(|ws| p.strip_prefix(ws).ok())
            });
            let Some(stripped) = stripped else {
                continue;
            };
            stripped.to_string_lossy().into_owned()
        } else {
            without_line.to_owned()
        };

        let Some(norm) = index::normalize(&rel) else {
            continue;
        };
        if norm.is_empty() {
            continue;
        }
        if !looks_like_path(&norm, had_slash, workspace) {
            continue;
        }
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    out
}

fn trim_token(token: &str) -> &str {
    const TRIM: &[char] = &[
        '`', '"', '\'', '(', ')', '[', ']', '{', '}', '<', '>', ',', '.', ';', ':', '!', '?',
    ];
    token.trim_matches(TRIM)
}

fn strip_line_suffix(s: &str) -> &str {
    if let Some((prefix, rest)) = s.rsplit_once(':')
        && !prefix.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        if let Some((p2, r2)) = prefix.rsplit_once(':')
            && !p2.is_empty()
            && r2.bytes().all(|b| b.is_ascii_digit())
        {
            return p2;
        }
        return prefix;
    }
    s
}

fn looks_like_path(norm: &str, had_slash: bool, workspace: &Path) -> bool {
    if norm.contains('/') {
        return had_slash
            || norm.matches('/').count() >= 2
            || has_file_extension(norm)
            || workspace.join(norm).exists();
    }
    has_file_extension(norm)
}

fn has_file_extension(norm: &str) -> bool {
    let name = norm.rsplit('/').next().unwrap_or(norm);
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && (1..=6).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && ext.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Case-insensitive whole-word match in `haystack`.
pub fn has_whole_word(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let hay = haystack.to_lowercase();
    let needle = word.to_lowercase();
    let mut start = 0;
    while let Some(idx) = hay[start..].find(&needle) {
        let abs = start + idx;
        let end = abs + needle.len();
        let before_ok = hay[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = hay[end..].chars().next().is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len().max(1);
    }
    false
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{ChangedPath, JobNote};

    #[test]
    fn mentions_name_the_linked_note_among_shared_titles() {
        let target = |path: &str, alias: &str| {
            let text = format!("---\naliases: [{alias}]\n---\n");
            Target::from_note(path, &Note::parse(&text))
        };
        let terms = link::term_table(
            vec![
                target("concepts/Chair.md", "stool"),
                target("knowledge/Chair.md", "seat"),
            ],
            &Exceptions::default(),
        );
        assert_eq!(mentions(&terms, "Fix the seat"), ["knowledge/Chair.md"]);
        assert_eq!(
            mentions(&terms, "See [[knowledge/Chair|it]], then the stool"),
            ["knowledge/Chair.md", "concepts/Chair.md"]
        );
        assert!(mentions(&terms, "`[[knowledge/Chair]]` [[files/Chair]]").is_empty());
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        vault: Vault,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room");
        fs::create_dir_all(workspace.join("src")).expect("src");
        fs::write(workspace.join("src/merge_queue.rs"), "fn lock() {}\n").expect("source");
        let vault = Vault::init(&room, &workspace).expect("vault");
        Fixture { _dir: dir, vault }
    }

    impl Fixture {
        fn note(&self, rel: &str, text: &str) {
            let path = self.vault.root().join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            fs::write(path, text).expect("write note");
        }

        /// Records a finished job through the real session writer.
        fn job(&self, id: &str, account: &str, status: &str, started: &str, changed: &[&str]) {
            let changes: Vec<ChangedPath> = changed
                .iter()
                .map(|path| {
                    serde_json::from_value(serde_json::json!({ "path": path, "needle": null }))
                        .expect("changed path")
                })
                .collect();
            let started = time(started);
            let failed = status != "merged";
            self.vault
                .record_job(&JobNote {
                    id,
                    agent: "claude",
                    account,
                    model: Some("opus"),
                    effort: None,
                    role: None,
                    status,
                    seconds: 30,
                    plan: None,
                    merge_commit: None,
                    at: started,
                    reply: "Done: tried.\nLeft: nothing.",
                    changes: &changes,
                    checked: None,
                    ingest: false,
                    task: "Tidy the code.",
                    error: failed.then_some("cargo test failed: 2 tests\nmore detail"),
                    violation: None,
                    workspace_warning: None,
                    merge: None,
                    chair: None,
                    parent_session: None,
                    plan_task: None,
                    tokens: None,
                    attempt: 1,
                    started,
                    finished: started,
                    report: true,
                    not_landed: false,
                    conversation: None,
                })
                .expect("record job");
        }
    }

    fn time(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).expect("time")
    }

    const CONCEPT: &str = "---\ntype: concept\nsummary: Lands finished jobs one at a time.\n\
        aliases: []\nwriter: roomia\ncreated: 2026-12-01\nstatus: written\nverified_by:\n---\n\
        Lands finished jobs one at a time.\n\n## What it is\nThe queue that rebases and merges \
        each finished job.\n\n## How it works\nOne lock.\n";

    #[test]
    fn a_proposed_room_decision_is_never_a_rule_until_accepted() {
        let fx = fixture();
        let note = |status: &str| {
            format!(
                "---\ntype: decision\nsummary: Never push to main.\nscope: room\n\
                 writer: claude2\nstatus: {status}\ncreated: 2026-12-01\n---\nNever push.\n"
            )
        };
        let rule_shown = |fx: &Fixture| {
            fx.vault
                .pointers_at("Unrelated words.", &[], time("2026-12-07T12:00:00+01:00"))
                .expect("pointers")
                .shown
                .contains(&"decisions/Never push.md".to_owned())
        };
        fx.note("decisions/Never push.md", &note("proposed"));
        assert!(!rule_shown(&fx));
        assert_eq!(fx.vault.active_room_rules_count().expect("count"), 0);
        assert_eq!(fx.vault.proposed_decisions_count().expect("count"), 1);
        fx.note("decisions/Never push.md", &note("accepted"));
        assert!(rule_shown(&fx));
        assert_eq!(fx.vault.active_room_rules_count().expect("count"), 1);
        assert_eq!(fx.vault.proposed_decisions_count().expect("count"), 0);
    }

    #[test]
    fn a_task_naming_merge_queue_gets_that_pointer_marked_unverified() {
        let fx = fixture();
        fx.note("concepts/Merge queue.md", CONCEPT);
        fx.note(
            "concepts/Chair.md",
            "---\ntype: concept\nsummary: A seat.\nwriter: roomia\nstatus: written\n\
             verified_by: claude2\n---\nA seat.\n",
        );
        fx.note(
            "decisions/One queue per room.md",
            "---\ntype: decision\nsummary: One queue per room.\npaths: [src/merge_queue.rs]\n\
             writer: claude2\nstatus: proposed\ncreated: 2026-12-01\n---\nOne queue per room.\n",
        );
        let pointers = fx
            .vault
            .pointers_at(
                "Fix the deadlock in the Merge Queue, then ask the chair.",
                &["src/merge_queue.rs".to_owned()],
                time("2026-12-07T12:00:00+01:00"),
            )
            .expect("pointers");
        assert_eq!(
            pointers.shown,
            [
                "decisions/One queue per room.md",
                "concepts/Merge queue.md",
                "concepts/Chair.md"
            ]
        );
        assert!(pointers.block.contains(
            "\n- decision decisions/One queue per room.md: One queue per room. [proposed]"
        ));
        assert!(pointers.block.contains(
            "\n- concept concepts/Merge queue.md: Lands finished jobs one at a time. [unverified]"
        ));
        assert!(
            pointers
                .block
                .contains("\n- concept concepts/Chair.md: A seat.\n")
                || pointers
                    .block
                    .ends_with("\n- concept concepts/Chair.md: A seat.")
        );
        assert!(!pointers.block.contains("Failed here"));

        let none = fx
            .vault
            .pointers_at("Tidy the docs.", &[], time("2026-12-07T12:00:00+01:00"))
            .expect("pointers");
        assert_eq!(none, Pointers::default());
    }

    #[test]
    fn a_failed_session_on_the_path_adds_the_line() {
        let fx = fixture();
        let now = time("2026-12-07T12:00:00+01:00");
        // Old failure (outside 14 days), a newer failure elsewhere, a merged job on the path.
        fx.job(
            "old01",
            "codex",
            "failed",
            "2026-11-01T10:00:00+01:00",
            &["src/merge_queue.rs"],
        );
        fx.job(
            "else1",
            "codex",
            "failed",
            "2026-12-06T10:00:00+01:00",
            &["app/view.rs"],
        );
        fx.job(
            "good1",
            "codex",
            "merged",
            "2026-12-06T11:00:00+01:00",
            &["src/merge_queue.rs"],
        );
        let quiet = fx
            .vault
            .pointers_at("Tidy.", &["src/merge_queue.rs".to_owned()], now)
            .expect("pointers");
        assert!(!quiet.block.contains("Failed here"), "{}", quiet.block);

        fx.job(
            "bad01",
            "claude2",
            "failed",
            "2026-12-05T09:00:00+01:00",
            &["src/merge_queue.rs"],
        );
        fx.job(
            "bad02",
            "claude2",
            "timeout",
            "2026-12-06T09:00:00+01:00",
            &["src/merge_queue.rs"],
        );
        let pointers = fx
            .vault
            .pointers_at("Tidy.", &["src/merge_queue.rs".to_owned()], now)
            .expect("pointers");
        assert_eq!(
            pointers.block,
            format!(
                "{HEADER}\n- Failed here: [[Job bad02 (2026-12-06)]]: cargo test failed: 2 tests"
            )
        );
        assert_eq!(pointers.lines, 1);
        assert!(pointers.shown.is_empty());

        // A folder in scope covers the file the job changed.
        let folder = fx
            .vault
            .pointers_at("Tidy.", &["src".to_owned()], now)
            .expect("pointers");
        assert!(folder.block.contains("[[Job bad02 (2026-12-06)]]"));
    }

    #[test]
    fn find_lists_the_named_note_first_within_600_bytes() {
        let fx = fixture();
        fx.note("concepts/Merge queue.md", CONCEPT);
        let long = "queue ".repeat(60);
        for n in 0..8 {
            fx.note(
                &format!("knowledge/queue-{n}.md"),
                &format!(
                    "---\ntype: how\nsummary: Queue tip number {n} with a fairly long summary to \
                     fill the budget quickly.\nwriter: codex\nstatus: active\n---\n{long}\n"
                ),
            );
        }
        let named = fx.vault.find("merge queues").expect("find");
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].path, "concepts/Merge queue.md");
        assert_eq!(named[0].markers, "[unverified]");
        assert_eq!(
            named[0].section,
            "The queue that rebases and merges each finished job."
        );
        assert_eq!(
            format_find("merge queues", &named),
            "- concepts/Merge queue.md (concept, written) [unverified]: Lands finished jobs one \
             at a time.\n  The queue that rebases and merges each finished job.\n"
        );

        let hits = fx.vault.find("queue").expect("find");
        assert_eq!(hits.len(), FIND_HITS);
        assert_eq!(hits[0].path, "concepts/Merge queue.md");
        let out = format_find("queue", &hits);
        assert!(out.len() <= FIND_BYTES, "{} bytes:\n{out}", out.len());
        assert!(out.starts_with(
            "- concepts/Merge queue.md (concept, written) [unverified]: Lands finished jobs"
        ));

        let fallback = fx.vault.find("tip number 3").expect("find");
        assert_eq!(fallback[0].path, "knowledge/queue-3.md");
        let none = fx.vault.find("zebra").expect("find");
        assert!(none.is_empty());
        assert!(format_find("zebra", &none).starts_with("No vault note matches zebra."));
    }

    #[test]
    fn log_filters_by_agent_outcome_about_and_since() {
        let fx = fixture();
        fx.note("concepts/Merge queue.md", CONCEPT);
        fx.job(
            "a1",
            "claude2",
            "failed",
            "2026-12-01T10:00:00+01:00",
            &["src/merge_queue.rs"],
        );
        fx.job(
            "a2",
            "claude2",
            "merged",
            "2026-12-02T10:00:00+01:00",
            &["src/other.rs"],
        );
        fx.job(
            "a3",
            "codex",
            "failed",
            "2026-12-03T10:00:00+01:00",
            &["src/other.rs"],
        );
        fx.job(
            "a4",
            "claude2",
            "failed",
            "2026-12-04T10:00:00+01:00",
            &["src/other.rs"],
        );

        let titles = |filter: LogFilter<'_>| -> Vec<String> {
            fx.vault
                .log(&filter)
                .expect("log")
                .into_iter()
                .map(|row| row.title)
                .collect()
        };
        assert_eq!(titles(LogFilter::default()).len(), 4);
        assert_eq!(
            titles(LogFilter {
                agent: Some("claude2"),
                outcome: Some("failed"),
                ..LogFilter::default()
            }),
            ["Job a4 (2026-12-04)", "Job a1 (2026-12-01)"]
        );
        assert_eq!(
            titles(LogFilter {
                agent: Some("claude2"),
                outcome: Some("failed"),
                since: Some("2026-12-02"),
                ..LogFilter::default()
            }),
            ["Job a4 (2026-12-04)"]
        );
        assert_eq!(
            titles(LogFilter {
                about: Some("src/merge_queue.rs"),
                ..LogFilter::default()
            }),
            ["Job a1 (2026-12-01)"]
        );

        let rows = fx
            .vault
            .log(&LogFilter {
                agent: Some("codex"),
                ..LogFilter::default()
            })
            .expect("log");
        assert_eq!(
            format_log(&rows),
            "- 2026-12-03 10:00 codex failed [[Job a3 (2026-12-03)]]: \
             Error: cargo test failed: 2 tests. tried.\n"
        );
    }
}
