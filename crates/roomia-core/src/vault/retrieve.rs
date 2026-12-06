//! Retrieval of vault pointers for a job: candidate paths, prefix matching, ranking, caps and
//! prompt formatting.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt::Write as _,
    path::Path,
};

use anyhow::Result;

use super::{Found, Vault, index, note::Note, stale::Project};

/// Maximum standing (`scope: room`) rules injected into a job prompt and allowed in the vault.
pub const MAX_ROOM_RULES: usize = 3;
/// Maximum matched notes (by path, then by `keys`) injected into a job prompt.
pub const MAX_POINTER_MATCHES: usize = 5;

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

impl Vault {
    /// Selects up to [`MAX_ROOM_RULES`] standing rules (`scope: room`) plus up to
    /// [`MAX_POINTER_MATCHES`] matched notes for a job with `task` text and `candidate_paths`.
    pub fn pointers(&self, task: &str, candidate_paths: &[String]) -> Result<Pointers> {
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
            if !super::is_active_note(rel, note, &superseded) {
                continue;
            }
            let Some(entry) = index.notes.get(rel) else {
                continue;
            };
            if is_room_rule(note) {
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
            let remaining = MAX_POINTER_MATCHES - matches.len();
            let chosen: BTreeSet<&str> = rules
                .iter()
                .chain(matches.iter())
                .map(|found| found.path.as_str())
                .collect();
            let mut key_matches = Vec::new();
            for (rel, note) in &notes {
                if chosen.contains(rel.as_str()) || !super::is_active_note(rel, note, &superseded) {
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

        if serde_json::to_string(&index)? != before {
            self.save_index(&index)?;
        }

        Ok(format_pointers(&rules, &matches))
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

fn is_room_rule(note: &Note) -> bool {
    !note.belongs_to_user() && note.note_type() == Some("rule") && note.scope() == Some("room")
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

fn format_pointers(rules: &[Found], matches: &[Found]) -> Pointers {
    if rules.is_empty() && matches.is_empty() {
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

    let lines = shown.len();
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
    let canonical_ws = workspace.canonicalize().ok();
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
