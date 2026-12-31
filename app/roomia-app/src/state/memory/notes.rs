use super::*;

pub(in crate::state) fn folder_group(path: &str) -> usize {
    let top = path.split('/').next().unwrap_or_default();
    FOLDERS
        .iter()
        .position(|folder| *folder == top)
        .unwrap_or(FOLDERS.len())
}

/// The note written or checked last (its newest `created` or `checked` stamp), if any carries one.
pub fn newest_note(notes: &[MemoryNote]) -> Option<&MemoryNote> {
    notes
        .iter()
        .filter(|note| !is_wiki(&note.path))
        .filter_map(|note| {
            let stamp = [note.note.created(), note.note.checked()]
                .into_iter()
                .flatten()
                .max()?;
            Some((stamp, note))
        })
        .max_by(|a, b| a.0.cmp(b.0).then_with(|| b.1.path.cmp(&a.1.path)))
        .map(|(_, note)| note)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeTone {
    Good,
    Warn,
    Bad,
    Neutral,
}

/// Colour category for a job or session outcome.
pub fn outcome_tone(outcome: &str) -> OutcomeTone {
    let lower = outcome.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "leader" {
        return OutcomeTone::Neutral;
    }
    if matches!(lower.as_str(), "merged" | "done" | "ok" | "passed") {
        OutcomeTone::Good
    } else if matches!(lower.as_str(), "failed" | "error" | "killed") || lower.starts_with("failed")
    {
        OutcomeTone::Bad
    } else if matches!(
        lower.as_str(),
        "blocked" | "timeout" | "quota" | "quota stop" | "cancelled" | "canceled" | "stopped"
    ) || lower.starts_with("blocked")
        || lower.contains("quota")
        || lower.contains("timeout")
    {
        OutcomeTone::Warn
    } else {
        OutcomeTone::Neutral
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BulletinFilter {
    pub agent: Option<String>,
    pub outcome: Option<String>,
    pub about: String,
}

impl BulletinFilter {
    pub fn is_active(&self) -> bool {
        self.agent.is_some() || self.outcome.is_some() || !self.about.trim().is_empty()
    }

    pub fn clear(&mut self) {
        self.agent = None;
        self.outcome = None;
        self.about.clear();
    }
}

/// Where activating a Bulletin row navigates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BulletinTarget {
    /// Open the real job behind this entry in the Jobs tab.
    Job(String),
    /// Open the session note in Memory when the entry has no job behind it.
    Note(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BulletinEntry {
    pub index: usize,
    pub path: String,
    pub job_id: Option<String>,
    pub date: String,
    pub sort_key: String,
    pub agent: String,
    pub outcome: String,
    pub summary: String,
    pub is_leader: bool,
}

impl BulletinEntry {
    /// Where clicking this row navigates: the real job when the entry carries one, else its
    /// session note.
    pub fn target(&self) -> BulletinTarget {
        match &self.job_id {
            Some(id) => BulletinTarget::Job(id.clone()),
            None => BulletinTarget::Note(self.path.clone()),
        }
    }
}

/// Opens on `Start.md` when present, falling back to the first note.
pub fn default_selection(notes: &[MemoryNote]) -> Option<String> {
    notes
        .iter()
        .find(|note| note.path == START_NOTE)
        .or_else(|| notes.first())
        .map(|note| note.path.clone())
}

pub fn is_proposed(note: &MemoryNote) -> bool {
    !is_wiki(&note.path) && note.note.status() == Some("proposed")
}

/// Collective note prose whose `verified_by` field is empty (stubs and removed notes excluded).
pub fn is_unverified(note: &MemoryNote) -> bool {
    if is_wiki(&note.path) {
        return false;
    }
    let Some(front) = &note.note.frontmatter else {
        return false;
    };
    let collective = note
        .note
        .kind()
        .is_some_and(|kind| kind.ownership() == Ownership::Collective);
    if !collective && front.get("verified_by").is_none() {
        return false;
    }
    if matches!(note.note.status(), Some("stub" | "removed")) {
        return false;
    }
    note.note.list("verified_by").is_empty()
}

pub fn is_session_note(note: &MemoryNote) -> bool {
    (note.note.note_type() == Some("session") && !is_wiki(&note.path))
        || note.path.starts_with("sessions/")
        || note.path.starts_with("log/jobs/")
}

fn is_valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn frontmatter_job_id(note: &MemoryNote) -> Option<&str> {
    note.note
        .field("job")
        .map(str::trim)
        .filter(|id| is_valid_job_id(id))
}

/// The real job id carried by a session note, or `None` for session-only entries (such as leader
/// sessions or notes without a job).
pub fn session_job_id(note: &MemoryNote) -> Option<String> {
    if let Some(id) = frontmatter_job_id(note) {
        return Some(id.to_owned());
    }
    if note.path.starts_with("log/jobs/") && !is_leader_session(note) {
        let stem = md_stem(&note.path).trim();
        if is_valid_job_id(stem) {
            return Some(stem.to_owned());
        }
    }
    None
}

pub fn is_leader_session(note: &MemoryNote) -> bool {
    if !is_session_note(note) || frontmatter_job_id(note).is_some() {
        return false;
    }
    note.note.field("leader").is_some()
        || note.note.field("number").is_some()
        || Path::new(&note.path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.starts_with("Session "))
}

fn date_from_path(path: &str) -> Option<&str> {
    let open = path.rfind('(')?;
    let rest = &path[open + 1..];
    let close = rest.find(')')?;
    let candidate = &rest[..close];
    is_iso_date(candidate).then_some(candidate)
}

fn is_iso_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn session_date(note: &MemoryNote) -> String {
    if let Some(started) = note.note.field("started").and_then(|text| text.get(..10))
        && is_iso_date(started)
    {
        return started.to_owned();
    }
    if let Some(created) = note.note.created().and_then(|text| text.get(..10))
        && is_iso_date(created)
    {
        return created.to_owned();
    }
    date_from_path(&note.path).unwrap_or_default().to_owned()
}

fn session_sort_key(note: &MemoryNote, date: &str) -> String {
    let timestamp = note
        .note
        .field("started")
        .map(|started| {
            chrono::DateTime::parse_from_rfc3339(started)
                .map(|dt| {
                    dt.with_timezone(&chrono::Utc)
                        .format("%Y-%m-%dT%H:%M:%S%.9fZ")
                        .to_string()
                })
                .unwrap_or_else(|_| started.to_owned())
        })
        .unwrap_or_else(|| date.to_owned());
    let number = note
        .note
        .field("number")
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(|n| format!("{n:010}"))
        .unwrap_or_default();
    format!("{timestamp}|{number}|{}", note.path)
}

fn session_summary(note: &MemoryNote) -> String {
    note.note
        .summary()
        .map(str::to_owned)
        .or_else(|| {
            note.note
                .body
                .lines()
                .map(|line| line.trim().trim_start_matches('#').trim())
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            Path::new(&note.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&note.path)
                .to_owned()
        })
}

fn bulletin_entry(index: usize, note: &MemoryNote) -> BulletinEntry {
    let is_leader = is_leader_session(note);
    let job_id = session_job_id(note);
    let date = session_date(note);
    let sort_key = session_sort_key(note, &date);
    let agent = if is_leader {
        note.note
            .field("leader")
            .or_else(|| note.note.field("account"))
            .or_else(|| note.note.writer())
            .unwrap_or_default()
            .to_owned()
    } else {
        note.note
            .field("account")
            .or_else(|| note.note.field("agent"))
            .or_else(|| note.note.list("authors").into_iter().next())
            .or_else(|| note.note.writer())
            .unwrap_or_default()
            .to_owned()
    };
    let outcome = if is_leader {
        note.note.field("outcome").unwrap_or("leader").to_owned()
    } else {
        note.note
            .field("outcome")
            .or_else(|| note.note.status())
            .unwrap_or_default()
            .to_owned()
    };
    BulletinEntry {
        index,
        path: note.path.clone(),
        job_id,
        date,
        sort_key,
        agent,
        outcome,
        summary: session_summary(note),
        is_leader,
    }
}

/// Session entries in newest-first order, filtered by `filter`. `facts` (same order) give the
/// links of stub notes; without them the links are read from the bodies. The "about" text is
/// matched against the summary, path, anchors and body: a stub's body is its title line only.
pub fn bulletin_entries(
    notes: &[MemoryNote],
    facts: Option<&[GraphNote]>,
    filter: &BulletinFilter,
) -> Vec<BulletinEntry> {
    let agent_filter = filter
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let outcome_filter = filter
        .outcome
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let about_raw = filter.about.trim();
    let about_lower = about_raw.to_ascii_lowercase();
    let links_index = (!about_raw.is_empty()).then(|| ResolveIndex::new(notes));
    let about_target = links_index
        .as_ref()
        .and_then(|index| index.resolve(about_raw));

    let mut entries: Vec<BulletinEntry> = notes
        .iter()
        .enumerate()
        .filter(|(_, note)| is_session_note(note))
        .map(|(index, note)| (note, bulletin_entry(index, note)))
        .filter(|(note, entry)| {
            if let Some(wanted) = &agent_filter {
                let matches_agent = entry.agent.eq_ignore_ascii_case(wanted)
                    || note
                        .note
                        .field("agent")
                        .is_some_and(|value| value.eq_ignore_ascii_case(wanted))
                    || note
                        .note
                        .field("account")
                        .is_some_and(|value| value.eq_ignore_ascii_case(wanted))
                    || note
                        .note
                        .field("leader")
                        .is_some_and(|value| value.eq_ignore_ascii_case(wanted));
                if !matches_agent {
                    return false;
                }
            }
            if let Some(wanted) = &outcome_filter
                && !entry.outcome.eq_ignore_ascii_case(wanted)
            {
                return false;
            }
            if !about_lower.is_empty() {
                let text_match = entry.summary.to_ascii_lowercase().contains(&about_lower)
                    || entry.path.to_ascii_lowercase().contains(&about_lower)
                    || entry
                        .job_id
                        .as_deref()
                        .is_some_and(|id| id.to_ascii_lowercase().contains(&about_lower))
                    || note.note.body.to_ascii_lowercase().contains(&about_lower)
                    || note
                        .note
                        .paths()
                        .iter()
                        .any(|path| path.to_ascii_lowercase().contains(&about_lower));
                let link_match = about_target.is_some_and(|target| {
                    let links = match facts.and_then(|facts| facts.get(entry.index)) {
                        Some(fact) => fact.links.clone(),
                        None => note.note.links(),
                    };
                    links.iter().any(|link| {
                        links_index.as_ref().and_then(|index| index.resolve(link)) == Some(target)
                    })
                });
                if !text_match && !link_match {
                    return false;
                }
            }
            true
        })
        .map(|(_, entry)| entry)
        .collect();
    entries.sort_by(|a, b| b.sort_key.cmp(&a.sort_key));
    entries
}

/// The search over full notes, bodies included: the reference the streamed search
/// (`note_body`) is tested against.
#[cfg(test)]
pub fn search(notes: &[MemoryNote], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    notes
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            query.is_empty()
                || note.path.to_lowercase().contains(&query)
                || note
                    .note
                    .summary()
                    .is_some_and(|summary| summary.to_lowercase().contains(&query))
                || note.note.body.to_lowercase().contains(&query)
        })
        .map(|(index, _)| index)
        .collect()
}

pub(in crate::state) fn md_stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".md").unwrap_or(name)
}

/// A link target without its `|alias` / `#heading`, `./` and the `\` of a table's `\|`.
pub(in crate::state) fn link_target(target: &str) -> Option<&str> {
    let target = target
        .split(['|', '#'])
        .next()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('\\')
        .trim()
        .trim_start_matches("./");
    (!target.is_empty()).then_some(target)
}

/// [`ResolveIndex`] built for one link: for tests only.
#[cfg(test)]
pub fn resolve_link(notes: &[MemoryNote], target: &str) -> Option<usize> {
    ResolveIndex::new(notes).resolve(target)
}

/// The plain O(n²·L) backlinks, kept as the reference the cached index is tested against.
#[cfg(test)]
pub fn backlinks(notes: &[MemoryNote], path: &str) -> Vec<usize> {
    let index = ResolveIndex::new(notes);
    notes
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            note.note.links().iter().any(|target| {
                index
                    .resolve(target)
                    .is_some_and(|target| notes[target].path == path)
            })
        })
        .map(|(index, _)| index)
        .collect()
}

/// The folder a note lives in: the first segment of its path, or `other` at the root.
pub fn note_folder(path: &str) -> &str {
    match path.split_once('/') {
        Some((folder, _)) if !folder.is_empty() => folder,
        _ => "other",
    }
}

/// A note's display title: its summary, else its first non-empty line, else its file name.
pub fn note_title(note: &MemoryNote) -> String {
    note.note
        .summary()
        .map(str::to_owned)
        .or_else(|| {
            note.note
                .body
                .lines()
                .map(|line| line.trim().trim_start_matches('#').trim())
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            Path::new(&note.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&note.path)
                .to_owned()
        })
}

pub fn is_faded(note: &MemoryNote) -> bool {
    if is_wiki(&note.path) {
        return false;
    }
    matches!(note.state, Staleness::MaybeOutdated | Staleness::AnchorLost)
        || matches!(
            note.note.status(),
            Some("wrong" | "outdated" | "superseded" | "closed" | "done" | "dropped")
        )
}

pub fn is_thick_border(note: &MemoryNote) -> bool {
    matches!(note.note.note_type(), Some("trap" | "rule"))
}

/// Tagged `rebuild` in the note's `tags` list (case-insensitive); `writer` plays no part.
pub fn is_rebuilt(note: &MemoryNote) -> bool {
    note.note
        .list("tags")
        .iter()
        .any(|tag| tag.trim().eq_ignore_ascii_case("rebuild"))
}

/// Every resolved link as `(source, target)`, once each, in note and link order.
pub fn graph_edges<N: GraphFacts>(notes: &[N]) -> Vec<(usize, usize)> {
    let index = ResolveIndex::new(notes);
    let mut seen = HashSet::new();
    let mut edges = Vec::new();
    for (source, note) in notes.iter().enumerate() {
        for target in note.links() {
            if let Some(target) = index.resolve(&target)
                && seen.insert((source, target))
            {
                edges.push((source, target));
            }
        }
    }
    edges
}

#[cfg(test)]
mod bulletin_tests {
    use super::tests::note;
    use super::*;

    #[test]
    fn bulletin_entries_carry_real_job_id_and_target_the_job() {
        let notes = vec![
            note(
                "sessions/2026-12/Job ab12c (2026-12-07).md",
                "Done.",
                "type: session\njob: ab12c\naccount: claude2\noutcome: merged\nstarted: 2026-12-07T10:00:00Z",
            ),
            note(
                "sessions/2026-12/Job spaced (2026-12-07).md",
                "Trimmed.",
                "type: session\njob: \"  k1mkq  \"\naccount: codex\noutcome: done\nstarted: 2026-12-07T11:00:00Z",
            ),
            note(
                "log/jobs/2026-12/old01.md",
                "Legacy log.",
                "type: job\nagent: codex\nstatus: merged\ncreated: 2026-12-06",
            ),
        ];

        let entries = bulletin_entries(&notes, None, &BulletinFilter::default());
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].job_id.as_deref(), Some("k1mkq"));
        assert_eq!(entries[0].target(), BulletinTarget::Job("k1mkq".into()));
        assert_eq!(entries[1].job_id.as_deref(), Some("ab12c"));
        assert_eq!(entries[1].target(), BulletinTarget::Job("ab12c".into()));
        assert_eq!(entries[2].job_id.as_deref(), Some("old01"));
        assert_eq!(entries[2].target(), BulletinTarget::Job("old01".into()));
    }

    #[test]
    fn session_only_and_leader_entries_keep_note_navigation() {
        let notes = vec![
            note(
                "sessions/2026-12/Session 1 (2026-12-09).md",
                "Leader summary.",
                "type: session\nnumber: 1\nleader: claude\njobs: [a1, b2]\nstarted: 2026-12-09T09:00:00Z",
            ),
            note(
                "sessions/2026-12/standup.md",
                "Session without a job.",
                "type: session\naccount: claude2\noutcome: done\nstarted: 2026-12-08T09:00:00Z",
            ),
            note(
                "sessions/2026-12/invalid-job.md",
                "Bad job id.",
                "type: session\njob: \"../escape\"\naccount: claude2\noutcome: failed\nstarted: 2026-12-07T09:00:00Z",
            ),
            note(
                "sessions/2026-12/blank-job.md",
                "Blank job on leader.",
                "type: session\njob: \"   \"\nleader: claude\nstarted: 2026-12-06T09:00:00Z",
            ),
        ];

        let entries = bulletin_entries(&notes, None, &BulletinFilter::default());
        assert_eq!(entries.len(), 4);

        assert!(entries[0].is_leader);
        assert_eq!(entries[0].job_id, None);
        assert_eq!(
            entries[0].target(),
            BulletinTarget::Note("sessions/2026-12/Session 1 (2026-12-09).md".into())
        );

        assert!(!entries[1].is_leader);
        assert_eq!(entries[1].job_id, None);
        assert_eq!(
            entries[1].target(),
            BulletinTarget::Note("sessions/2026-12/standup.md".into())
        );

        assert_eq!(entries[2].job_id, None);
        assert_eq!(
            entries[2].target(),
            BulletinTarget::Note("sessions/2026-12/invalid-job.md".into())
        );

        assert!(entries[3].is_leader);
        assert_eq!(entries[3].job_id, None);
        assert_eq!(
            entries[3].target(),
            BulletinTarget::Note("sessions/2026-12/blank-job.md".into())
        );
    }

    #[test]
    fn bulletin_about_filter_matches_job_id() {
        let notes = vec![
            note(
                "sessions/2026-12/note-a.md",
                "Unrelated body.",
                "type: session\njob: xy9z1\naccount: claude2\noutcome: merged\nsummary: Refactored parser",
            ),
            note(
                "sessions/2026-12/note-b.md",
                "Other body.",
                "type: session\njob: mn4p2\naccount: codex\noutcome: merged\nsummary: Updated docs",
            ),
        ];

        let matched = bulletin_entries(
            &notes,
            None,
            &BulletinFilter {
                about: "XY9Z1".into(),
                ..Default::default()
            },
        );
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].job_id.as_deref(), Some("xy9z1"));
    }
}
