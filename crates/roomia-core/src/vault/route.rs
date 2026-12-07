//! Routed facts and candidates (vault plan §2.6).
//!
//! Each `Learned:` line of a job's report written as `name: fact` (or `[[name]] fact`) is
//! resolved through the linker's term table:
//!
//! - a **known name** gets the fact in its *From sessions* region as
//!   `- DATE [[Job ID (DATE)]]: fact` and joins the refresh queue (`vault-queue.json`);
//! - `name: wrong: …` marks the note `outdated` with that reason, as `roomia note mark` does, and
//!   queues it just below the person's own marks;
//! - an **unknown name that looks like a term** (≤40 characters, no sentence punctuation) goes to
//!   `vault-candidates.json`; when a second session names it, it becomes a concept stub holding
//!   both facts, so one stray phrase makes no junk stub;
//! - anything else stays in the session note only.
//!
//! Routing runs inside ingest, under the vault lock, and commits as the job's account.

use std::{collections::BTreeMap, fs, io, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{
    CODE_WRITER, Stamp, Vault, atomic_write, coverage, generated,
    job::JobNote,
    link::{Target, Terms, is_user_note},
    note::{Frontmatter, Note, Value, replace_field},
    session,
    write::{NoteActor, append_comment, comment_line, single_line},
};

/// The heading and region name that collect routed facts.
pub(crate) const FROM_SESSIONS: &str = "From sessions";
/// Unknown terms named by one session, in the room folder.
pub(crate) const CANDIDATES_FILE: &str = "vault-candidates.json";
/// Notes waiting for a refresh, in the room folder (§6.4).
pub(crate) const QUEUE_FILE: &str = "vault-queue.json";
/// The longest name that can become a candidate.
const TERM_CHARS: usize = 40;
/// How many distinct sessions must name a candidate before it gets a stub.
const STUB_SESSIONS: usize = 2;

/// Refresh queue priorities, most urgent first (§6.4). The person's marks and staleness are
/// queued by `after_landing` (T23).
#[allow(dead_code)]
pub(crate) const PRIORITY_MARKED: u8 = 0;
pub(crate) const PRIORITY_CONTRADICTED: u8 = 1;
#[allow(dead_code)]
pub(crate) const PRIORITY_STALE: u8 = 2;
pub(crate) const PRIORITY_FACTS: u8 = 3;
pub(crate) const PRIORITY_STUB: u8 = 4;

/// One `Learned:` line read as a routable fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Learned<'a> {
    Fact { name: &'a str, fact: &'a str },
    Wrong { name: &'a str, reason: &'a str },
}

impl<'a> Learned<'a> {
    fn name(self) -> &'a str {
        match self {
            Self::Fact { name, .. } | Self::Wrong { name, .. } => name,
        }
    }
}

/// Reads `name: fact`, `[[name]] fact`, `name: wrong: what is true`. `None` for any other line.
pub(crate) fn parse_learned(line: &str) -> Option<Learned<'_>> {
    let line = line.trim();
    let (name, rest) = if let Some(after) = line.strip_prefix("[[") {
        let (inner, rest) = after.split_once("]]")?;
        let name = inner.split(['|', '#']).next().unwrap_or_default();
        let rest = rest.trim_start();
        (name, rest.strip_prefix(':').unwrap_or(rest))
    } else {
        line.split_once(": ")?
    };
    let name = name.trim().trim_matches(['*', '`']).trim();
    let rest = rest.trim();
    if name.is_empty() || rest.is_empty() || name.contains("[[") {
        return None;
    }
    let lower = rest.get(..6).map(str::to_ascii_lowercase);
    if lower.as_deref() == Some("wrong:") {
        let reason = rest[6..].trim();
        return (!reason.is_empty()).then_some(Learned::Wrong { name, reason });
    }
    Some(Learned::Fact { name, fact: rest })
}

/// A name that could be a vault term: short, and not a sentence.
pub(crate) fn looks_like_term(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > TERM_CHARS {
        return false;
    }
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        let sentence = match c {
            '!' | '?' | ';' | ',' | '"' => true,
            // `merge_queue.rs` is a term; `it works.` is not.
            '.' => chars.peek().is_none_or(|next| next.is_whitespace()),
            _ => false,
        };
        if sentence {
            return false;
        }
    }
    true
}

/// Kinds whose notes code keeps entirely (or that are maps); facts are not routed to them.
fn routable(target: &Target, text: &str) -> bool {
    !matches!(
        target.kind.as_str(),
        "session" | "day" | "map" | "agent" | ""
    ) && !target.path.starts_with("log/")
        && !target.path.starts_with("templates/")
        && !is_user_note(&target.path, text)
}

/// Adds `line` to the note's *From sessions* region, creating the section (before `Related`, or
/// at the end) when it is missing. A line already there is not added twice.
pub(crate) fn add_from_sessions(text: &str, line: &str) -> String {
    let current = generated::get_region(text, FROM_SESSIONS);
    if current.is_some_and(|body| body.lines().any(|existing| existing == line)) {
        return text.to_owned();
    }
    let base = if current.is_some() {
        text.to_owned()
    } else {
        insert_section(text)
    };
    let body = match current.map(str::trim_end).filter(|body| !body.is_empty()) {
        Some(body) => format!("{body}\n{line}"),
        None => line.to_owned(),
    };
    generated::set_region(&base, FROM_SESSIONS, &body)
}

fn insert_section(text: &str) -> String {
    let section = format!(
        "## {FROM_SESSIONS}\n\n{}\n{}\n",
        generated::begin_marker(FROM_SESSIONS),
        generated::end_marker(FROM_SESSIONS)
    );
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_end() == "## Related" {
            return format!("{}{section}\n{}", &text[..offset], &text[offset..]);
        }
        offset += line.len();
    }
    let mut out = text.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(&section);
    out
}

/// One unknown term and the sessions that named it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Candidate {
    pub name: String,
    pub sessions: Vec<String>,
    /// The *From sessions* lines the stub will start with.
    pub facts: Vec<String>,
}

/// One note waiting for a refresh. Fields other passes add are kept.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub(crate) struct QueueEntry {
    pub path: String,
    pub priority: u8,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    pub at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Adds `entry` to `queue`; a note already queued keeps its most urgent entry.
pub(crate) fn enqueue(queue: &mut Vec<QueueEntry>, entry: QueueEntry) {
    match queue.iter_mut().find(|queued| queued.path == entry.path) {
        Some(queued) if entry.priority < queued.priority => {
            let extra = std::mem::take(&mut queued.extra);
            *queued = QueueEntry { extra, ..entry };
        }
        Some(_) => {}
        None => queue.push(entry),
    }
    queue.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.at.cmp(&b.at)));
}

/// What routing wrote and committed.
#[derive(Debug, Default)]
pub(crate) struct Routed {
    /// Vault paths that changed or were created.
    pub paths: Vec<String>,
    /// True when a new stub was filed, which adds forms the linker must apply everywhere.
    pub filed: bool,
}

fn fold(name: &str) -> String {
    name.trim().chars().flat_map(char::to_lowercase).collect()
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(T::default()),
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("could not read {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}

impl Vault {
    /// Routes the `Learned:` lines of `job`'s report (see the module docs). The caller holds the
    /// vault lock.
    pub(super) fn route_facts(&self, job: &JobNote<'_>, date: &str) -> Result<Routed> {
        if !job.report {
            return Ok(Routed::default());
        }
        let report = session::parse_report(job.reply);
        let learned: Vec<Learned<'_>> = report
            .learned
            .iter()
            .filter_map(|line| parse_learned(line))
            .collect();
        if learned.is_empty() {
            return Ok(Routed::default());
        }
        let room = self.root.parent().context("missing room directory")?;
        let (terms, notes) = self.link_terms()?;
        let texts: BTreeMap<String, String> = notes.into_iter().collect();
        let session_path = session::session_path(job.id, date);
        let session_title = session_path
            .rsplit('/')
            .next()
            .unwrap_or(&session_path)
            .trim_end_matches(".md")
            .to_owned();
        let at = job.finished.to_rfc3339();
        let actor = NoteActor::Agent {
            writer: job.account,
            job: job.id,
        };

        let mut edits: BTreeMap<String, (String, String)> = BTreeMap::new();
        let mut queued: Vec<QueueEntry> = Vec::new();
        let mut candidates: BTreeMap<String, Candidate> = read_json(&room.join(CANDIDATES_FILE))?;
        let candidates_before = candidates.clone();
        let mut queue_entry = |path: &str, priority: u8, reason: String| {
            enqueue(
                &mut queued,
                QueueEntry {
                    path: path.to_owned(),
                    priority,
                    reason,
                    job: Some(job.id.to_owned()),
                    at: at.clone(),
                    extra: BTreeMap::new(),
                },
            );
        };

        for item in learned {
            let line = |text: &str| {
                coverage::redact_secrets(&format!(
                    "- {date} [[{session_title}]]: {}",
                    single_line(text)
                ))
            };
            let name = item.name();
            match known(&terms, name, &texts) {
                Known::Note(target) => {
                    let path = target.path.clone();
                    let entry = edits.entry(path.clone()).or_insert_with(|| {
                        let text = texts.get(&path).cloned().unwrap_or_default();
                        (text.clone(), text)
                    });
                    match item {
                        Learned::Fact { fact, .. } => {
                            entry.1 = add_from_sessions(&entry.1, &line(fact));
                            queue_entry(&path, PRIORITY_FACTS, format!("fact from job {}", job.id));
                        }
                        Learned::Wrong { reason, .. } => {
                            let reason = coverage::redact_secrets(&single_line(reason));
                            let marked = replace_field(&entry.1, "status", Some("outdated"));
                            let comment = comment_line(
                                actor,
                                &job.finished,
                                &format!("marked outdated: {reason}"),
                            );
                            entry.1 = add_from_sessions(
                                &append_comment(&marked, &comment),
                                &line(&format!("wrong: {reason}")),
                            );
                            queue_entry(
                                &path,
                                PRIORITY_CONTRADICTED,
                                format!("job {} says it is wrong: {reason}", job.id),
                            );
                        }
                    }
                }
                Known::Elsewhere => {}
                Known::No => {
                    let Learned::Fact { fact, .. } = item else {
                        continue;
                    };
                    if !looks_like_term(name) {
                        continue;
                    }
                    let candidate = candidates.entry(fold(name)).or_default();
                    if candidate.name.is_empty() {
                        candidate.name = name.trim().to_owned();
                    }
                    if !candidate.sessions.iter().any(|id| id == job.id) {
                        candidate.sessions.push(job.id.to_owned());
                    }
                    let fact = line(fact);
                    if !candidate.facts.contains(&fact) {
                        candidate.facts.push(fact);
                    }
                }
            }
        }
        edits.retain(|_, (before, after)| before != after);

        // Candidates named by enough sessions become concept stubs.
        let mut stubs = Vec::new();
        let ready: Vec<String> = candidates
            .iter()
            .filter(|(_, candidate)| candidate.sessions.len() >= STUB_SESSIONS)
            .map(|(key, _)| key.clone())
            .collect();
        let restore = |edits: &BTreeMap<String, (String, String)>, stubs: &[String]| {
            for (path, (before, _)) in edits {
                let _ = atomic_write(&self.root.join(path), before.as_bytes());
            }
            for stub in stubs {
                self.remove_uncommitted_note(stub);
            }
        };
        for key in ready {
            let candidate = candidates.remove(&key).unwrap_or_default();
            match self.file_stub(job, date, &candidate) {
                Ok(path) => {
                    queue_entry(
                        &path,
                        PRIORITY_STUB,
                        format!("stub named by sessions {}", candidate.sessions.join(", ")),
                    );
                    stubs.push(path);
                }
                Err(error) => {
                    restore(&BTreeMap::new(), &stubs);
                    return Err(error);
                }
            }
        }

        let mut paths: Vec<String> = edits.keys().cloned().collect();
        paths.extend(stubs.iter().cloned());
        if !paths.is_empty() {
            let saved = (|| {
                for (path, (_, after)) in &edits {
                    atomic_write(&self.root.join(path), after.as_bytes())?;
                }
                self.commit_paths(
                    job.account,
                    &format!("Route facts from job {}", job.id),
                    &paths.iter().map(String::as_str).collect::<Vec<_>>(),
                )
            })();
            if let Err(error) = saved {
                restore(&edits, &stubs);
                return Err(error);
            }
        }

        if candidates != candidates_before {
            atomic_write(
                &room.join(CANDIDATES_FILE),
                &serde_json::to_vec_pretty(&candidates)?,
            )?;
        }
        if !queued.is_empty() {
            let file = room.join(QUEUE_FILE);
            let mut queue: Vec<QueueEntry> = read_json(&file)?;
            for entry in queued {
                enqueue(&mut queue, entry);
            }
            atomic_write(&file, &serde_json::to_vec_pretty(&queue)?)?;
        }
        Ok(Routed {
            filed: !stubs.is_empty(),
            paths,
        })
    }

    /// Files a concept stub for `candidate`, its facts already in *From sessions*. Not committed.
    fn file_stub(&self, job: &JobNote<'_>, date: &str, candidate: &Candidate) -> Result<String> {
        let name = candidate.name.trim();
        let summary: String = format!("{name}: not described yet")
            .chars()
            .take(super::SUMMARY_CHARS)
            .collect();
        let mut front = Frontmatter::default();
        front.set("type", Value::Text("concept".into()));
        front.set("title", Value::Text(name.into()));
        front.set("summary", Value::Text(summary.clone()));
        front.set("status", Value::Text("stub".into()));
        let body = add_from_sessions(&format!("{summary}\n"), &candidate.facts.join("\n"));
        let note = Note {
            frontmatter: Some(front),
            body,
        };
        self.file(
            &note,
            &Stamp {
                writer: CODE_WRITER,
                job: Some(job.id),
                created: date,
                checked: job.checked,
            },
        )
    }
}

enum Known<'a> {
    /// The name links to this note, and facts may go there.
    Note(&'a Target),
    /// The vault already uses the name (an ambiguous form, an exception, or a note code keeps);
    /// the fact stays in the session note.
    Elsewhere,
    /// Nothing in the vault uses the name.
    No,
}

fn known<'a>(terms: &'a Terms, name: &str, texts: &BTreeMap<String, String>) -> Known<'a> {
    match terms.resolve(name) {
        Some(target) => {
            let text = texts.get(&target.path).map_or("", String::as_str);
            if routable(target, text) {
                Known::Note(target)
            } else {
                Known::Elsewhere
            }
        }
        None if terms.claims(name) => Known::Elsewhere,
        None => Known::No,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learned_lines_are_read_in_every_form() {
        assert_eq!(
            parse_learned("Merge queue: runs one job at a time"),
            Some(Learned::Fact {
                name: "Merge queue",
                fact: "runs one job at a time"
            })
        );
        assert_eq!(
            parse_learned("[[Merge queue|queue]] runs one job"),
            Some(Learned::Fact {
                name: "Merge queue",
                fact: "runs one job"
            })
        );
        assert_eq!(
            parse_learned("`vault.rs`: WRONG: the lock is per room"),
            Some(Learned::Wrong {
                name: "vault.rs",
                reason: "the lock is per room"
            })
        );
        assert_eq!(parse_learned("nothing to route here"), None);
        assert_eq!(parse_learned("name: wrong:"), None);
    }

    #[test]
    fn only_short_names_without_sentence_punctuation_look_like_terms() {
        assert!(looks_like_term("Quota window"));
        assert!(looks_like_term("merge_queue.rs"));
        assert!(!looks_like_term("It works. Mostly"));
        assert!(!looks_like_term("well, maybe"));
        assert!(!looks_like_term(&"x".repeat(41)));
    }

    #[test]
    fn from_sessions_is_added_before_related_once() {
        let text = "---\ntype: concept\n---\nSummary.\n\n## Related\n- [[x]]\n";
        let once = add_from_sessions(text, "- a");
        let twice = add_from_sessions(&once, "- a");
        assert_eq!(once, twice);
        let more = add_from_sessions(&once, "- b");
        let section = more.find("## From sessions").expect("section");
        assert!(
            section < more.find("## Related").expect("related"),
            "{more}"
        );
        assert_eq!(
            generated::get_region(&more, FROM_SESSIONS),
            Some("- a\n- b")
        );
    }

    #[test]
    fn the_queue_keeps_the_most_urgent_entry_per_note() {
        let entry = |priority, reason: &str| QueueEntry {
            path: "concepts/Chair.md".into(),
            priority,
            reason: reason.into(),
            ..QueueEntry::default()
        };
        let mut queue = Vec::new();
        enqueue(&mut queue, entry(PRIORITY_FACTS, "fact"));
        enqueue(&mut queue, entry(PRIORITY_CONTRADICTED, "wrong"));
        enqueue(&mut queue, entry(PRIORITY_STUB, "stub"));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].reason, "wrong");
        let _ = PRIORITY_MARKED;
    }
}
