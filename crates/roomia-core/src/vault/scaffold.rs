//! `roomia vault migrate` and `roomia vault rebuild`.
//!
//! [`Vault::migrate`] moves a vault to today's layout: `knowledge/` (`how`, `trap`) to `concepts/` and `problems/`,
//! `open/` (`issue`) to `problems/`, `rule` notes to `decisions/` with `scope: room`, `log/jobs/YYYY-MM/<id>.md`
//! to `sessions/YYYY-MM/`, and `log/DATE.md` to `bulletin/`. Only code-written notes (`writer` set) move; others
//! belong to the person and stay. A moved note is named by a title slug (lowercase ASCII words joined by `-`, cut
//! on a word boundary near 50 characters, `-2`, `-3`... on collision) and keeps its full title in `title`. The old
//! file stem stays as an alias so `[[old-name]]` resolves, and `[[old/path]]` links (with or without `|alias`,
//! `#heading` or both) are rewritten in every note. `log/now.md` and `log/handoff.md` stay.
//!
//! [`Vault::rebuild`] rewrites day pages (`bulletin/`) and agent pages (`agents/`) from session notes. Both make
//! one `roomia` commit with a `Roomia-Kind` trailer and are idempotent.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Result, bail};

use super::{
    CODE_WRITER, Vault,
    generated::set_region,
    note::{Frontmatter, Note, SUMMARY_CHARS, Value},
    schema::{self, Kind, Source},
    session::{self, SessionRow},
};
use crate::room::atomic_write;

/// What [`Vault::migrate`] did, or would do without `apply`.
#[derive(Clone, Debug, Default)]
pub struct MigrateReport {
    /// `(from, to)` for every note moved, vault-relative.
    pub moved: Vec<(String, String)>,
    /// Old job logs written as session notes.
    pub sessions: usize,
    /// Day pages written in `bulletin/`.
    pub days: usize,
    /// Notes left where they are: the person's own, or unreadable.
    pub skipped: Vec<String>,
    /// Whether a commit was made.
    pub committed: bool,
}

/// The pages [`Vault::rebuild_selected`] writes; the default is both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RebuildSelection {
    /// Day pages (`bulletin/`).
    pub days: bool,
    /// Agent pages (`agents/`).
    pub agents: bool,
}

impl Default for RebuildSelection {
    fn default() -> Self {
        Self {
            days: true,
            agents: true,
        }
    }
}

/// What [`Vault::rebuild`] wrote.
#[derive(Clone, Debug, Default)]
pub struct RebuildReport {
    pub days: usize,
    pub agents: usize,
    pub committed: bool,
}

fn text_field(front: &mut Frontmatter, key: &str, value: &str) {
    front.set(key, Value::Text(value.to_owned()));
}

fn fill(front: &mut Frontmatter, key: &str, value: Option<&str>) {
    if front.text(key).is_none_or(str::is_empty)
        && let Some(value) = value.filter(|value| !value.is_empty())
    {
        text_field(front, key, value);
    }
}

fn markdown_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            markdown_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

/// The status an old note's status becomes for `kind`.
fn new_status(kind: Kind, old: Option<&str>, forced: Option<&str>) -> String {
    if let Some(forced) = forced {
        return forced.to_owned();
    }
    let old = old.unwrap_or_default();
    let allowed = kind.statuses();
    if allowed.contains(&old) {
        return old.to_owned();
    }
    let mapped = match (kind, old) {
        (Kind::Decision, "wrong" | "outdated") => "superseded",
        (Kind::Decision, "dropped") => "rejected",
        (Kind::Decision, _) => "accepted",
        (Kind::Problem, "open") => "open",
        (Kind::Problem, _) => "resolved",
        (Kind::Concept, _) => "written",
        _ => kind.initial_status().unwrap_or("active"),
    };
    mapped.to_owned()
}

/// One note planned to move.
struct Plan {
    from: String,
    to: String,
    text: String,
}

impl Vault {
    /// Moves the old layout to the new one. Without `apply` it only reports what would move.
    pub fn migrate(&self, apply: bool) -> Result<MigrateReport> {
        let _lock = self.lock()?;
        if self.head().is_some() {
            self.audit_locked(None, None)?;
        }
        let mut report = MigrateReport::default();
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut plans: Vec<Plan> = Vec::new();

        // Old typed notes: knowledge/, open/ and decisions/.
        for folder in ["knowledge", "open", "decisions"] {
            let mut files = Vec::new();
            markdown_files(&self.root.join(folder), &mut files);
            for path in files {
                let Ok(rel) = path.strip_prefix(&self.root) else {
                    continue;
                };
                let rel = rel.to_string_lossy().replace('\\', "/");
                let Ok(raw) = fs::read_to_string(&path) else {
                    report.skipped.push(rel);
                    continue;
                };
                match self.migrated_note(&rel, &raw, &mut taken) {
                    Some(Some(plan)) => plans.push(plan),
                    Some(None) => {}
                    None => report.skipped.push(rel),
                }
            }
        }

        // Job logs become session notes; day files become bulletin pages.
        let (jobs, day_files) = self.old_logs(&mut report);
        for job in &jobs {
            let to = session::session_path(&job.id, &job.date);
            let to_file = self.root.join(&to);
            if !to_file.exists() {
                plans.push(Plan {
                    from: job.rel.clone(),
                    to,
                    text: job.session_note(),
                });
                report.sessions += 1;
            } else {
                // Already recorded as a session: the old log is redundant.
                plans.push(Plan {
                    from: job.rel.clone(),
                    to: String::new(),
                    text: String::new(),
                });
            }
        }

        report.moved = plans
            .iter()
            .filter(|plan| !plan.to.is_empty())
            .map(|plan| (plan.from.clone(), plan.to.clone()))
            .collect();
        report.days = day_files.len();
        if !apply {
            return Ok(report);
        }

        for plan in &plans {
            if !plan.to.is_empty() {
                let target = self.root.join(&plan.to);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                atomic_write(&target, plan.text.as_bytes())?;
            }
            if plan.from != plan.to {
                let _ = fs::remove_file(self.root.join(&plan.from));
            }
        }
        let links = link_map(&plans);
        let day_leaders = self.write_days(&day_files)?;
        for (old, _) in &day_files {
            let _ = fs::remove_file(self.root.join(old));
        }
        let _ = day_leaders;
        for folder in ["log/jobs", "log"] {
            remove_empty_dirs(&self.root.join(folder));
        }
        self.write_agents()?;
        self.rewrite_links(&links)?;
        if self.stage_all()? {
            super::run(
                self.commit_command(
                    CODE_WRITER,
                    "Migrate the vault to the new layout",
                    Some("migrate"),
                )
                .arg("--allow-empty"),
            )?;
            report.committed = true;
        }
        Ok(report)
    }

    /// Rewrites the day pages and agent pages from the session notes.
    pub fn rebuild(&self) -> Result<RebuildReport> {
        self.rebuild_selected(RebuildSelection::default())
    }

    /// [`Vault::rebuild`] of the pages `selection` takes; the others are not written and count
    /// as 0. Refuses a selection that takes none.
    pub fn rebuild_selected(&self, selection: RebuildSelection) -> Result<RebuildReport> {
        let message = match (selection.days, selection.agents) {
            (true, true) => "Rebuild day and agent pages",
            (true, false) => "Rebuild day pages",
            (false, true) => "Rebuild agent pages",
            (false, false) => bail!("no pages selected to rebuild"),
        };
        let _lock = self.lock()?;
        if self.head().is_some() {
            self.audit_locked(None, None)?;
        }
        let mut report = RebuildReport {
            days: if selection.days {
                self.write_days(&[])?
            } else {
                0
            },
            agents: if selection.agents {
                self.write_agents()?
            } else {
                0
            },
            ..RebuildReport::default()
        };
        if self.stage_all()? {
            super::run(
                self.commit_command(CODE_WRITER, message, Some("rebuild"))
                    .arg("--allow-empty"),
            )?;
            report.committed = true;
        }
        Ok(report)
    }

    /// The day pages and agent pages [`Vault::rebuild`] covers, so a person sees them before it
    /// runs. Writes nothing.
    pub fn rebuild_counts(&self) -> (usize, usize) {
        let rows = session::session_rows(&self.root, None);
        let days: BTreeSet<&str> = rows.iter().map(|row| row.date.as_str()).collect();
        let agents: BTreeSet<&str> = rows
            .iter()
            .filter(|row| !row.leader && !row.account.is_empty())
            .map(|row| row.account.as_str())
            .collect();
        (days.len(), agents.len())
    }

    /// The planned move of one note of the old layout. `None` when the note is the person's or
    /// cannot be read; `Some(None)` when it is already in the new layout.
    fn migrated_note(
        &self,
        rel: &str,
        raw: &str,
        taken: &mut BTreeSet<String>,
    ) -> Option<Option<Plan>> {
        let note = Note::parse(raw);
        let name = note.note_type()?;
        note.writer()?;
        let old = schema::legacy(name);
        let new_decision = name == "decision";
        if old.is_none() && !new_decision {
            return Some(None);
        }
        let (kind, forced_status, scope) = match old {
            Some(old) => (old.kind, old.status, old.scope),
            None => (Kind::Decision, None, None),
        };
        let in_old_folder = rel.starts_with("knowledge/") || rel.starts_with("open/");
        // A plain `decision` in decisions/ only needs its status mapped.
        let status = new_status(kind, note.status(), forced_status);
        let mut front = note.frontmatter.clone().unwrap_or_default();
        text_field(&mut front, "type", kind.name());
        text_field(&mut front, "status", &status);
        let writer = note.writer().map(str::to_owned);
        let paths: Vec<String> = note.paths().into_iter().map(str::to_owned).collect();
        if matches!(kind, Kind::Concept | Kind::Decision | Kind::Problem)
            && front.get("sources").is_none()
        {
            front.set("sources", Value::List(paths));
        }
        match kind {
            Kind::Decision => {
                fill(&mut front, "date", note.created());
                fill(&mut front, "by", writer.as_deref());
                if let Some(scope) = scope {
                    fill(&mut front, "scope", Some(scope));
                }
            }
            Kind::Problem => fill(&mut front, "date", note.created()),
            _ => {}
        }
        let summary = note.summary().unwrap_or_default();
        let stem = Path::new(rel)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        let moved = Note {
            frontmatter: Some(front.clone()),
            body: note.body.clone(),
        };
        if !in_old_folder {
            // decisions/: rewritten in place when something changed.
            let text = moved.render();
            return Some((text != raw).then(|| Plan {
                from: rel.to_owned(),
                to: rel.to_owned(),
                text,
            }));
        }
        let wanted = schema::title_for(
            kind,
            &Source::Name(if summary.is_empty() { &stem } else { summary }),
        );
        let wanted = if wanted.is_empty() {
            stem.clone()
        } else {
            wanted
        };
        fill(&mut front, "title", Some(wanted.as_str()));
        let folder = kind.folder();
        let base = move_slug(&wanted);
        let mut title = base.clone();
        let mut n = 2;
        while taken.contains(&format!("{folder}/{title}.md"))
            || self.root.join(folder).join(format!("{title}.md")).exists()
        {
            title = format!("{base}-{n}");
            n += 1;
        }
        let to = format!("{folder}/{title}.md");
        taken.insert(to.clone());
        let mut aliases: Vec<String> = note.aliases().into_iter().map(str::to_owned).collect();
        if !stem.is_empty() && stem != title && !aliases.contains(&stem) {
            aliases.push(stem);
        }
        front.set("aliases", Value::List(aliases));
        Some(Some(Plan {
            from: rel.to_owned(),
            to,
            text: Note {
                frontmatter: Some(front),
                body: note.body,
            }
            .render(),
        }))
    }

    /// The old job logs and day files. Each day file is `(vault path, its text)`.
    fn old_logs(&self, report: &mut MigrateReport) -> (Vec<OldJob>, Vec<(String, String)>) {
        let mut days: Vec<(String, String)> = Vec::new();
        if let Ok(entries) = fs::read_dir(self.root.join("log")) {
            for path in entries.flatten().map(|entry| entry.path()) {
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let is_day = name.len() == 13
                    && name.ends_with(".md")
                    && name.as_bytes()[4] == b'-'
                    && name.as_bytes()[7] == b'-';
                if is_day && let Ok(text) = fs::read_to_string(&path) {
                    days.push((format!("log/{name}"), text));
                }
            }
        }
        days.sort();
        // id -> (date, time) from the day lines `- HH:MM id agent: status, reply`.
        let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new();
        for (rel, text) in &days {
            let date = rel.trim_start_matches("log/").trim_end_matches(".md");
            for line in text.lines() {
                let mut words = line
                    .strip_prefix("- ")
                    .unwrap_or_default()
                    .split_whitespace();
                if let (Some(time), Some(id)) = (words.next(), words.next())
                    && time.len() == 5
                    && time.as_bytes()[2] == b':'
                {
                    seen.insert(id.to_owned(), (date.to_owned(), time.to_owned()));
                }
            }
        }
        let mut files = Vec::new();
        markdown_files(&self.root.join("log/jobs"), &mut files);
        let mut jobs = Vec::new();
        for path in files {
            let Ok(rel) = path.strip_prefix(&self.root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            let Ok(raw) = fs::read_to_string(&path) else {
                report.skipped.push(rel);
                continue;
            };
            let note = Note::parse(&raw);
            if note.writer() != Some(CODE_WRITER) {
                report.skipped.push(rel);
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_owned();
            let month = path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned();
            let (date, time) = seen
                .get(&id)
                .cloned()
                .unwrap_or_else(|| (format!("{month}-01"), "00:00".to_owned()));
            jobs.push(OldJob {
                rel,
                id,
                date,
                time,
                note,
            });
        }
        (jobs, days)
    }

    /// Writes `bulletin/DATE.md` for every date with a session or an old day file. The leader
    /// part (`## Leader` onward) of an old day file is kept under the generated list.
    fn write_days(&self, old_days: &[(String, String)]) -> Result<usize> {
        let rows = session::session_rows(&self.root, None);
        let mut dates: BTreeSet<String> = rows.iter().map(|row| row.date.clone()).collect();
        let mut leader: BTreeMap<String, String> = BTreeMap::new();
        for (rel, text) in old_days {
            let date = rel
                .trim_start_matches("log/")
                .trim_end_matches(".md")
                .to_owned();
            if let Some(at) = text.find("## Leader") {
                leader.insert(date.clone(), text[at..].trim_end().to_owned());
            }
            dates.insert(date);
        }
        let mut written = 0;
        for date in dates {
            let path = session::day_path(&date);
            let file = self.root.join(&path);
            let previous = fs::read_to_string(&file).ok();
            let Some(mut text) = session::render_day(&date, &rows, previous.as_deref()) else {
                continue;
            };
            if let Some(extra) = leader.get(&date)
                && !text.contains(extra.as_str())
            {
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push('\n');
                text.push_str(extra);
                text.push('\n');
            }
            if previous.as_deref() != Some(text.as_str()) {
                if let Some(parent) = file.parent() {
                    fs::create_dir_all(parent)?;
                }
                atomic_write(&file, text.as_bytes())?;
                written += 1;
            }
        }
        Ok(written)
    }

    /// Writes `agents/ACCOUNT.md` for every account with a job session.
    fn write_agents(&self) -> Result<usize> {
        let rows = session::session_rows(&self.root, None);
        // account -> (adapter, model, first date), from the job session notes.
        let mut accounts: BTreeMap<String, (String, Option<String>, String)> = BTreeMap::new();
        for row in rows
            .iter()
            .filter(|row| !row.leader && !row.account.is_empty())
        {
            let note = self.session_note(row);
            let adapter = note
                .as_ref()
                .and_then(|note| note.field("agent"))
                .unwrap_or(&row.account)
                .to_owned();
            let model = note
                .as_ref()
                .and_then(|note| note.field("model"))
                .map(str::to_owned);
            accounts
                .entry(row.account.clone())
                .or_insert((adapter, model, row.date.clone()));
        }
        let mut written = 0;
        for (account, (adapter, model, created)) in accounts {
            let path = session::agent_path(&account);
            let file = self.root.join(&path);
            let previous = fs::read_to_string(&file).ok();
            let Some(text) = agent_page(
                &account,
                &adapter,
                model.as_deref(),
                &created,
                &rows,
                previous.as_deref(),
            ) else {
                continue;
            };
            if previous.as_deref() != Some(text.as_str()) {
                if let Some(parent) = file.parent() {
                    fs::create_dir_all(parent)?;
                }
                atomic_write(&file, text.as_bytes())?;
                written += 1;
            }
        }
        Ok(written)
    }

    fn session_note(&self, row: &SessionRow) -> Option<Note> {
        let month = row.date.get(..7)?;
        let path = self
            .root
            .join(Kind::Session.folder())
            .join(month)
            .join(format!("{}.md", row.title));
        fs::read_to_string(path).ok().map(|text| Note::parse(&text))
    }
}

/// The file stem of a moved note: its title as a slug of lowercase ASCII words joined by `-`,
/// cut on a word boundary at about 50 characters. `note` when the title has no ASCII word.
fn move_slug(title: &str) -> String {
    let mut slug = String::new();
    for word in super::slug_words(title) {
        if !word.is_ascii() {
            continue;
        }
        if slug.is_empty() {
            slug = word.chars().take(50).collect();
        } else if slug.len() + 1 + word.len() <= 50 {
            slug.push('-');
            slug.push_str(&word);
        } else {
            break;
        }
    }
    if slug.is_empty() {
        "note".to_owned()
    } else {
        slug
    }
}

/// Old link target (vault path without `.md`) to the new one, for every note that moved.
fn link_map(plans: &[Plan]) -> BTreeMap<String, String> {
    let bare = |path: &str| path.strip_suffix(".md").unwrap_or(path).to_owned();
    plans
        .iter()
        .filter(|plan| !plan.to.is_empty() && plan.from != plan.to)
        .map(|plan| (bare(&plan.from), bare(&plan.to)))
        .collect()
}

/// Rewrites `[[old]]`, `[[old|alias]]` and `[[old#heading]]` to the new target when `old` is
/// exactly a key of `links` (with or without `.md`). Fenced code blocks and inline code spans
/// are left alone, as `lint` does not read links there.
fn rewrite_body_links(body: &str, links: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(body.len());
    let mut fenced = false;
    let mut code: Option<usize> = None;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            out.push_str(line);
        } else if fenced {
            out.push_str(line);
        } else {
            rewrite_line(line, links, &mut code, &mut out);
        }
    }
    out
}

fn rewrite_line(
    line: &str,
    links: &BTreeMap<String, String>,
    code: &mut Option<usize>,
    out: &mut String,
) {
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
                out.push_str(&line[i..end]);
                i = end;
            }
            b'[' if code.is_none() && bytes.get(i + 1) == Some(&b'[') => {
                let Some(close) = line[i + 2..].find("]]") else {
                    out.push('[');
                    i += 1;
                    continue;
                };
                let inner = &line[i + 2..i + 2 + close];
                let split = inner.find(['|', '#']).unwrap_or(inner.len());
                let (target, rest) = inner.split_at(split);
                let key = target.trim();
                let key = key.strip_suffix(".md").unwrap_or(key);
                match links.get(key) {
                    Some(new) => {
                        out.push_str("[[");
                        out.push_str(new);
                        out.push_str(rest);
                        out.push_str("]]");
                    }
                    None => out.push_str(&line[i..i + 2 + close + 2]),
                }
                i += 2 + close + 2;
            }
            _ => {
                let next = line[i..]
                    .find(['`', '['])
                    .map_or(line.len(), |n| i + n.max(1));
                out.push_str(&line[i..next]);
                i = next;
            }
        }
    }
}

impl Vault {
    /// Points every wikilink to a moved note at its new path, in every note of the vault.
    fn rewrite_links(&self, links: &BTreeMap<String, String>) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let mut files = Vec::new();
        super::lint::list_markdown(&self.root, &self.root, &mut files);
        for file in files {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let body_start = super::note::frontmatter_range(&text).map_or(0, |(_, start)| start);
            let body = rewrite_body_links(&text[body_start..], links);
            if body != text[body_start..] {
                let new = format!("{}{body}", &text[..body_start]);
                atomic_write(&file, new.as_bytes())?;
            }
        }
        Ok(())
    }
}

fn remove_empty_dirs(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                remove_empty_dirs(&path);
            }
        }
    }
    // Fails, and so keeps the folder, when something is still inside.
    let _ = fs::remove_dir(dir);
}

/// The agent page of `account` listing its newest sessions; `None` when someone else owns it.
fn agent_page(
    account: &str,
    adapter: &str,
    model: Option<&str>,
    created: &str,
    rows: &[SessionRow],
    previous: Option<&str>,
) -> Option<String> {
    let base = match previous {
        Some(text) if Note::parse(text).writer() == Some(CODE_WRITER) => text.to_owned(),
        Some(_) => return None,
        None => {
            let summary = format!("Agent account {account}.");
            let mut front = Frontmatter::default();
            for (key, value) in [
                ("type", Kind::Agent.name()),
                ("summary", summary.as_str()),
                ("writer", CODE_WRITER),
                ("created", created),
                ("status", "active"),
                ("adapter", adapter),
                ("account", account),
            ] {
                text_field(&mut front, key, value);
            }
            if let Some(model) = model {
                text_field(&mut front, "model", model);
            }
            Note {
                frontmatter: Some(front),
                body: format!("{summary}\n\n## Jobs\n"),
            }
            .render()
        }
    };
    let mine: Vec<&SessionRow> = rows
        .iter()
        .rev()
        .filter(|row| !row.leader && row.account == account)
        .collect();
    let mut lines: Vec<String> = mine
        .iter()
        .take(session::AGENT_JOBS)
        .map(|row| {
            format!(
                "- {} {} [[{}]]: {}",
                row.date,
                row.started.get(11..16).unwrap_or_default(),
                row.title,
                row_tail(row)
            )
        })
        .collect();
    if mine.len() > session::AGENT_JOBS {
        lines.push(format!("- and {} more", mine.len() - session::AGENT_JOBS));
    }
    Some(set_region(&base, "jobs", &lines.join("\n")))
}

fn row_tail(row: &SessionRow) -> String {
    let mut text = row.outcome.clone();
    if !row.summary.is_empty() {
        text.push_str(". ");
        text.push_str(&row.summary);
    }
    text
}

/// An old `log/jobs/YYYY-MM/<id>.md`.
struct OldJob {
    rel: String,
    id: String,
    /// `YYYY-MM-DD`, from the day file that listed the job.
    date: String,
    /// `HH:MM`.
    time: String,
    note: Note,
}

impl OldJob {
    fn session_note(&self) -> String {
        let reply = self
            .note
            .body
            .lines()
            .find_map(|line| line.strip_prefix("Reply:"))
            .map(str::trim)
            .unwrap_or_default();
        let mut summary = if reply.is_empty() {
            format!("Job {} ran; the old log has no reply.", self.id)
        } else {
            reply.to_owned()
        };
        if summary.chars().count() > SUMMARY_CHARS {
            summary = summary.chars().take(SUMMARY_CHARS - 1).collect::<String>() + "…";
        }
        let agent = self.note.field("agent").unwrap_or_default();
        let mut front = Frontmatter::default();
        for (key, value) in [
            ("type", Kind::Session.name()),
            ("summary", summary.as_str()),
            ("writer", CODE_WRITER),
            ("created", self.date.as_str()),
            ("job", self.id.as_str()),
            ("agent", agent),
            ("account", agent),
            ("model", self.note.field("model").unwrap_or_default()),
            ("effort", self.note.field("effort").unwrap_or_default()),
            ("role", self.note.field("role").unwrap_or_default()),
            ("outcome", self.note.field("status").unwrap_or_default()),
            ("seconds", self.note.field("seconds").unwrap_or_default()),
            ("plan", self.note.field("plan").unwrap_or_default()),
            (
                "merge_commit",
                self.note.field("merge_commit").unwrap_or_default(),
            ),
            ("report", "missing"),
        ] {
            if !value.is_empty() {
                text_field(&mut front, key, value);
            }
        }
        text_field(
            &mut front,
            "started",
            &format!("{}T{}:00", self.date, self.time),
        );
        let changed: Vec<String> = self.note.paths().into_iter().map(str::to_owned).collect();
        if !changed.is_empty() {
            front.set("paths", Value::List(changed));
        }
        let mut body = format!("{summary}\n\n## Header\n");
        body.push_str(&format!(
            "{} on {}, {}. Moved from `{}`.\n",
            agent,
            self.date,
            self.note.field("status").unwrap_or("unknown"),
            self.rel
        ));
        for line in self
            .note
            .body
            .lines()
            .filter(|line| line.starts_with("Notes:"))
        {
            body.push_str(line);
            body.push('\n');
        }
        if !reply.is_empty() {
            body.push_str(&format!("\n## Raw reply\n{reply}\n"));
        }
        Note {
            frontmatter: Some(front),
            body,
        }
        .render()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A vault laid out as it was before the new layout.
    fn old_vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path().join("room");
        let workspace = dir.path().join("ws");
        fs::create_dir_all(&room).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let vault = Vault::init(&room, &workspace).unwrap();
        let root = vault.root().to_owned();
        write(
            &root,
            "knowledge/hold-no-lock.md",
            "---\ntype: trap\nsummary: Holding the lock across a merge hangs the queue\nwriter: codex\ncreated: 2026-11-01\nstatus: active\npaths:\n  - src/merge.rs\n---\nHolding the lock hangs.\n",
        );
        write(
            &root,
            "knowledge/queue-works.md",
            "---\ntype: how\nsummary: How the merge queue works\nwriter: codex\ncreated: 2026-11-02\nstatus: active\npaths:\n  - src/merge.rs\n---\nIt queues.\n",
        );
        write(
            &root,
            "open/flaky-test.md",
            "---\ntype: issue\nsummary: A flaky test in merge\nwriter: codex\ncreated: 2026-11-03\nstatus: open\npaths:\n  - src/merge.rs\n---\nFlaky.\n",
        );
        write(
            &root,
            "decisions/no-force.md",
            "---\ntype: rule\nsummary: Never force push\nwriter: roomia\ncreated: 2026-11-04\nstatus: active\n---\nNever.\n",
        );
        write(
            &root,
            "knowledge/mine.md",
            "---\ntype: how\nsummary: My own note\n---\nMine.\n",
        );
        write(
            &root,
            "log/jobs/2026-12/ab12c.md",
            "---\ntype: job\nwriter: roomia\nagent: codex\nmodel: gpt\nstatus: merged\nseconds: 12\npaths:\n  - src/merge.rs\n---\nReply: Fixed the merge lock.\n",
        );
        write(
            &root,
            "log/2026-12-07.md",
            "- 09:30 ab12c codex: merged, Fixed the merge lock.\n## Leader\nLeader asked for a fix.\n",
        );
        write(&root, "log/now.md", "now\n");
        vault.commit(CODE_WRITER, "old layout").unwrap();
        (dir, vault)
    }

    #[test]
    fn migrating_a_vault_with_todays_layout_gives_the_new_layout() {
        let (_dir, vault) = old_vault();
        let root = vault.root().to_owned();
        let dry = vault.migrate(false).unwrap();
        assert!(
            root.join("knowledge/hold-no-lock.md").exists(),
            "dry run moves nothing"
        );
        assert_eq!(dry.moved.len(), 5, "{dry:?}");

        let report = vault.migrate(true).unwrap();
        assert!(report.committed);
        assert_eq!(report.skipped, vec!["knowledge/mine.md".to_owned()]);

        let problem = fs::read_to_string(
            root.join("problems/holding-the-lock-across-a-merge-hangs-the-queue.md"),
        )
        .unwrap();
        let note = Note::parse(&problem);
        assert_eq!(note.note_type(), Some("problem"));
        assert_eq!(note.status(), Some("resolved"));
        assert_eq!(
            note.field("title"),
            Some("Holding the lock across a merge hangs the queue")
        );
        assert!(note.aliases().contains(&"hold-no-lock"));
        assert!(note.list("sources").contains(&"src/merge.rs"));
        let open = fs::read_to_string(root.join("problems/a-flaky-test-in-merge.md")).unwrap();
        assert_eq!(Note::parse(&open).status(), Some("open"));
        let concept =
            fs::read_to_string(root.join("concepts/how-the-merge-queue-works.md")).unwrap();
        assert_eq!(Note::parse(&concept).note_type(), Some("concept"));
        let rule = fs::read_to_string(root.join("decisions/no-force.md")).unwrap();
        let rule = Note::parse(&rule);
        assert_eq!(rule.note_type(), Some("decision"));
        assert_eq!(rule.scope(), Some("room"));
        assert_eq!(rule.status(), Some("accepted"));

        assert!(
            root.join("knowledge/mine.md").exists(),
            "the person's note stays"
        );
        assert!(!root.join("knowledge/hold-no-lock.md").exists());
        assert!(!root.join("open/flaky-test.md").exists());
        assert!(!root.join("log/jobs").exists());
        assert!(!root.join("log/2026-12-07.md").exists());
        assert!(root.join("log/now.md").exists());

        let session =
            fs::read_to_string(root.join("sessions/2026-12/Job ab12c (2026-12-07).md")).unwrap();
        let session = Note::parse(&session);
        assert_eq!(session.kind(), Some(Kind::Session));
        assert_eq!(session.field("job"), Some("ab12c"));
        assert_eq!(session.field("outcome"), Some("merged"));
        let day = fs::read_to_string(root.join("bulletin/2026-12-07.md")).unwrap();
        assert!(day.contains("[[Job ab12c (2026-12-07)]]"), "{day}");
        assert!(day.contains("## Leader"), "{day}");
        assert!(root.join("agents/codex.md").exists());

        // A second run changes nothing.
        let again = vault.migrate(true).unwrap();
        assert!(!again.committed, "{again:?}");
        assert!(again.moved.is_empty());
    }

    const NEW_PROBLEM: &str = "problems/holding-the-lock-across-a-merge-hangs-the-queue";

    fn add_linking_notes(root: &Path) {
        write(
            root,
            "notes/a.md",
            "See [[knowledge/hold-no-lock]], [[knowledge/hold-no-lock|the lock]], [[knowledge/hold-no-lock#Fix]] and [[knowledge/hold-no-lock#Fix|the fix]].\nAlso [[knowledge/hold-no-lock-two]] and [[knowledge/queue-works]].\nCode: `[[knowledge/hold-no-lock]]`\n",
        );
        write(
            root,
            "notes/b.md",
            "Again [[knowledge/hold-no-lock|x]] and [[knowledge/mine]].\n\n```\n[[knowledge/hold-no-lock]]\n```\n",
        );
        write(
            root,
            "knowledge/hold-no-lock-two.md",
            "---\ntype: how\nsummary: Not moved\n---\nPerson's note.\n",
        );
        write(
            root,
            "knowledge/mine.md",
            "---\ntype: how\nsummary: My own note\n---\nMine.\n",
        );
    }

    #[test]
    fn migrate_rewrites_links_to_moved_notes() {
        let (_dir, vault) = old_vault();
        let root = vault.root().to_owned();
        add_linking_notes(&root);
        vault.commit(CODE_WRITER, "links").unwrap();
        vault.migrate(true).unwrap();

        let a = fs::read_to_string(root.join("notes/a.md")).unwrap();
        assert!(a.contains(&format!("[[{NEW_PROBLEM}]]")), "{a}");
        assert!(a.contains(&format!("[[{NEW_PROBLEM}|the lock]]")), "{a}");
        assert!(a.contains(&format!("[[{NEW_PROBLEM}#Fix]]")), "{a}");
        assert!(a.contains(&format!("[[{NEW_PROBLEM}#Fix|the fix]]")), "{a}");
        assert!(
            a.contains("[[knowledge/hold-no-lock-two]]"),
            "exact match only: {a}"
        );
        assert!(a.contains("[[concepts/how-the-merge-queue-works]]"), "{a}");
        assert!(a.contains("`[[knowledge/hold-no-lock]]`"), "code span: {a}");
        let b = fs::read_to_string(root.join("notes/b.md")).unwrap();
        assert!(b.contains(&format!("[[{NEW_PROBLEM}|x]]")), "{b}");
        assert!(b.contains("[[knowledge/mine]]"), "not moved: {b}");
        assert!(b.contains("```\n[[knowledge/hold-no-lock]]\n```"), "{b}");

        let broken = vault.lint().unwrap().broken_links;
        assert!(broken.is_empty(), "{broken:?}");
    }

    #[test]
    fn migrate_link_rewrite_is_idempotent() {
        let (_dir, vault) = old_vault();
        let root = vault.root().to_owned();
        add_linking_notes(&root);
        vault.commit(CODE_WRITER, "links").unwrap();
        vault.migrate(true).unwrap();
        let a = fs::read_to_string(root.join("notes/a.md")).unwrap();
        let b = fs::read_to_string(root.join("notes/b.md")).unwrap();
        let again = vault.migrate(true).unwrap();
        assert!(!again.committed, "{again:?}");
        assert_eq!(fs::read_to_string(root.join("notes/a.md")).unwrap(), a);
        assert_eq!(fs::read_to_string(root.join("notes/b.md")).unwrap(), b);
    }

    #[test]
    fn migrate_dry_run_changes_no_file() {
        let (_dir, vault) = old_vault();
        let root = vault.root().to_owned();
        add_linking_notes(&root);
        vault.commit(CODE_WRITER, "links").unwrap();
        let a = fs::read_to_string(root.join("notes/a.md")).unwrap();
        vault.migrate(false).unwrap();
        assert_eq!(fs::read_to_string(root.join("notes/a.md")).unwrap(), a);
        assert!(root.join("knowledge/hold-no-lock.md").exists());
    }

    #[test]
    fn migrate_names_moved_notes_by_a_short_slug() {
        let (_dir, vault) = old_vault();
        let root = vault.root().to_owned();
        let summary =
            "A very long summary sentence that keeps going well past fifty characters in total";
        write(
            &root,
            "knowledge/long.md",
            &format!(
                "---\ntype: how\nsummary: {summary}\nwriter: codex\ncreated: 2026-11-05\nstatus: active\n---\nLong.\n"
            ),
        );
        vault.commit(CODE_WRITER, "long note").unwrap();
        vault.migrate(true).unwrap();

        let slug = "a-very-long-summary-sentence-that-keeps-going-well";
        assert!(slug.len() <= 50, "{slug}");
        let path = format!("concepts/{slug}.md");
        let note = Note::parse(&fs::read_to_string(root.join(&path)).unwrap());
        assert_eq!(note.note_type(), Some("concept"));
        assert_eq!(note.field("title"), Some(summary));
        assert!(note.aliases().contains(&"long"));
    }

    #[test]
    fn migrate_slug_collisions_get_a_numeric_suffix() {
        let (_dir, vault) = old_vault();
        let root = vault.root().to_owned();
        for (file, summary) in [
            ("knowledge/same-a.md", "Merge queue overview!"),
            ("knowledge/same-b.md", "Merge queue overview?"),
        ] {
            write(
                &root,
                file,
                &format!(
                    "---\ntype: how\nsummary: {summary}\nwriter: codex\ncreated: 2026-11-06\nstatus: active\n---\nNote.\n"
                ),
            );
        }
        vault.commit(CODE_WRITER, "same slug").unwrap();
        vault.migrate(true).unwrap();

        assert!(root.join("concepts/merge-queue-overview.md").exists());
        assert!(root.join("concepts/merge-queue-overview-2.md").exists());
        let one = Note::parse(
            &fs::read_to_string(root.join("concepts/merge-queue-overview.md")).unwrap(),
        );
        let two = Note::parse(
            &fs::read_to_string(root.join("concepts/merge-queue-overview-2.md")).unwrap(),
        );
        assert_eq!(one.field("title"), Some("Merge queue overview!"));
        assert_eq!(two.field("title"), Some("Merge queue overview?"));
        assert_ne!(one.aliases(), two.aliases());
    }

    #[test]
    fn rebuild_recreates_day_and_agent_pages_and_is_idempotent() {
        let (_dir, vault) = old_vault();
        vault.migrate(true).unwrap();
        let root = vault.root().to_owned();
        fs::remove_file(root.join("bulletin/2026-12-07.md")).unwrap();
        fs::remove_file(root.join("agents/codex.md")).unwrap();
        vault.commit(CODE_WRITER, "lose the pages").unwrap();
        let report = vault.rebuild().unwrap();
        assert_eq!((report.days, report.agents, report.committed), (1, 1, true));
        assert!(
            fs::read_to_string(root.join("agents/codex.md"))
                .unwrap()
                .contains("[[Job ab12c")
        );
        for page in ["agents/codex.md", "bulletin/2026-12-07.md"] {
            let note = Note::parse(&fs::read_to_string(root.join(page)).unwrap());
            assert!(!note.list("tags").contains(&"rebuild"), "{page}");
            assert_eq!(note.writer(), Some(CODE_WRITER), "{page}");
        }
        let again = vault.rebuild().unwrap();
        assert!(!again.committed, "{again:?}");
    }

    #[test]
    fn rebuild_selected_writes_only_the_chosen_pages() {
        let (_dir, vault) = old_vault();
        vault.migrate(true).unwrap();
        let root = vault.root().to_owned();
        let (day, agent) = (
            root.join("bulletin/2026-12-07.md"),
            root.join("agents/codex.md"),
        );
        fs::remove_file(&day).unwrap();
        fs::remove_file(&agent).unwrap();
        vault.commit(CODE_WRITER, "lose the pages").unwrap();
        let only = |days, agents| RebuildSelection { days, agents };
        assert!(vault.rebuild_selected(only(false, false)).is_err());

        let report = vault.rebuild_selected(only(true, false)).unwrap();
        assert_eq!((report.days, report.agents, report.committed), (1, 0, true));
        assert!(day.exists() && !agent.exists());

        let report = vault.rebuild_selected(only(false, true)).unwrap();
        assert_eq!((report.days, report.agents, report.committed), (0, 1, true));
        assert!(agent.exists());
    }
}
