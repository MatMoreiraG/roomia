use std::{
    ffi::OsStr,
    fs, io,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, Local};
use serde::{Deserialize, Serialize};

use super::{
    CODE_WRITER, NewNote, NoteActor, Stamp, Vault, atomic_write, coverage, ensure_titled,
    filing_fields,
    note::{Frontmatter, Note, NoteType, Value},
    output, project_git, session, text,
};
use crate::{jobs, workspace_diff::Paths};

const DRAFT_HINT: &str = "<!-- Only what the next agent cannot see in the code. Empty is fine. -->";

/// The lines a job's log gets for queued note changes that no longer applied at landing.
fn skipped_record(skipped: &[String]) -> String {
    let mut text = String::from("Vault changes not applied:\n");
    for line in skipped {
        text.push_str("- ");
        text.push_str(&line.replace('\n', " "));
        text.push('\n');
    }
    text
}

#[cfg(test)]
#[test]
fn skipped_changes_are_recorded_one_per_line() {
    assert_eq!(
        skipped_record(&["knowledge/a.md: this note\nbelongs to the user".into()]),
        "Vault changes not applied:\n- knowledge/a.md: this note belongs to the user\n"
    );
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ChangedPath {
    path: String,
    needle: Option<String>,
}

impl ChangedPath {
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    fn anchor(&self) -> String {
        match &self.needle {
            Some(needle) => format!("{}#{needle}", self.path),
            None => self.path.clone(),
        }
    }
}

pub(crate) struct JobNote<'a> {
    pub id: &'a str,
    pub agent: &'a str,
    pub account: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub role: Option<&'a str>,
    pub status: &'a str,
    pub seconds: i64,
    pub plan: Option<&'a str>,
    pub merge_commit: Option<&'a str>,
    /// When the job was first recorded; its session note is filed under this date.
    pub at: DateTime<FixedOffset>,
    /// The full final reply (`jobs/<id>.md`).
    pub reply: &'a str,
    pub changes: &'a [ChangedPath],
    pub checked: Option<&'a str>,
    pub ingest: bool,
    /// The task as given to the agent.
    pub task: &'a str,
    pub error: Option<&'a str>,
    pub violation: Option<&'a str>,
    pub workspace_warning: Option<&'a str>,
    /// The merge outcome in one line (`state: reason`), when the job went through the queue.
    pub merge: Option<&'a str>,
    pub chair: Option<usize>,
    /// The leader run that started the job.
    pub parent_session: Option<&'a str>,
    pub plan_task: Option<usize>,
    /// Input (with cached) and output tokens from `costs.log`.
    pub tokens: Option<(u64, u64)>,
    /// 1 for the first run; each merge retry adds one.
    pub attempt: u32,
    pub started: DateTime<FixedOffset>,
    /// When this attempt finished.
    pub finished: DateTime<FixedOffset>,
    /// False when the call asked for no report (`report: off`).
    pub report: bool,
}

impl Vault {
    pub(super) fn draft(&self, id: &str) -> Result<PathBuf> {
        ensure!(
            !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()),
            "invalid job id {id:?}"
        );
        Ok(self.root.join(".drafts").join(id).join("note.md"))
    }

    pub(crate) fn prepare_draft(&self, id: &str) -> Result<PathBuf> {
        let draft = self.draft(id)?;
        fs::create_dir_all(draft.parent().context("missing draft directory")?)?;
        super::write_new(
            &draft,
            &format!("---\ntype: trap\nsummary:\npaths: auto\n---\n{DRAFT_HINT}\n"),
        )?;
        Ok(draft)
    }

    /// Write a new note into the current job's outbox or file it for the leader.
    pub fn new_note(
        &self,
        actor: NoteActor<'_>,
        kind: NoteType,
        summary: &str,
        paths: Option<Vec<String>>,
        scope: Option<&str>,
    ) -> Result<Option<PathBuf>> {
        self.new_note_with(
            actor,
            &NewNote {
                kind,
                summary,
                paths,
                scope,
                title: None,
                aliases: Vec::new(),
            },
        )
    }

    /// [`Vault::new_note`] with a title (the name of the thing a concept, command, setting,
    /// screen or program note is about) and aliases.
    pub fn new_note_with(
        &self,
        actor: NoteActor<'_>,
        new: &NewNote<'_>,
    ) -> Result<Option<PathBuf>> {
        let NewNote {
            kind,
            summary,
            ref paths,
            scope,
            title,
            ref aliases,
        } = *new;
        let paths = paths.clone();
        if !self.exists() {
            return Ok(None);
        }
        ensure!(
            !matches!(actor, NoteActor::User),
            "use user/ for personal notes"
        );
        let job = actor.job();
        let writer = actor.writer();
        let _lock = self.lock()?;
        self.audit_locked(None, job)?;
        let mut front = Frontmatter::default();
        front.set("type", Value::Text(kind.name().into()));
        ensure!(!summary.trim().is_empty(), "the summary is empty");
        front.set("summary", Value::Text(summary.trim().into()));
        if let Some(scope) = scope {
            ensure!(
                matches!(actor, NoteActor::Leader(_)),
                "only the leader can set a rule scope"
            );
            ensure!(kind == NoteType::Rule, "only rules take a scope");
            ensure!(scope == "room", "unknown scope {scope}");
            front.set("scope", Value::Text(scope.into()));
            front.set("status", Value::Text("accepted".into()));
        }
        if let Some(paths) = paths {
            front.set("paths", Value::List(paths));
        } else if job.is_some() {
            front.set("paths", Value::Text("auto".into()));
        }
        if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
            front.set("title", Value::Text(title.into()));
        }
        let aliases: Vec<String> = aliases
            .iter()
            .map(|alias| alias.trim().to_owned())
            .filter(|alias| !alias.is_empty())
            .collect();
        if !aliases.is_empty() {
            front.set("aliases", Value::List(aliases));
        }
        let mut note = Note {
            frontmatter: Some(front),
            body: String::new(),
        };
        let (filed, filed_summary) = filing_fields(&note)?;
        ensure_titled(&note, filed, filed_summary)?;
        if let Some(id) = job {
            let draft = self.draft(id)?;
            let previous =
                Note::parse(&fs::read_to_string(&draft).context("no writable draft for this job")?);
            ensure!(
                previous.summary().is_none(),
                "this job already has a draft summary"
            );
            note.body = previous.body;
            atomic_write(&draft, note.render().as_bytes())?;
            return Ok(Some(draft));
        }
        let date = Local::now().format("%Y-%m-%d").to_string();
        let head = self.project_head();
        let path = self.file(
            &note,
            &Stamp {
                writer,
                job: None,
                created: &date,
                checked: head.as_deref(),
            },
        )?;
        if let Err(error) = self.commit_paths(writer, "File a vault note", &[&path]) {
            self.remove_uncommitted_note(&path);
            return Err(error);
        }
        Ok(Some(self.root.join(path)))
    }

    pub(crate) fn project_head(&self) -> Option<String> {
        output(project_git(&self.workspace).args(["rev-parse", "--verify", "HEAD"]))
            .map(|out| text(&out))
    }

    pub(crate) fn draft_is_filled(&self, id: &str) -> Result<Option<bool>> {
        let draft = self.draft(id)?;
        let Some(raw) = read_optional(&draft)? else {
            return Ok(None);
        };
        let mut note = Note::parse(&raw);
        note.body = note.body.replacen(DRAFT_HINT, "", 1);
        Ok(Some(
            note.summary()
                .is_some_and(|summary| !summary.trim().is_empty())
                || !note.body.trim().is_empty(),
        ))
    }

    pub(crate) fn record_job(&self, job: &JobNote<'_>) -> Result<()> {
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let time = job.at;
        let date = time.format("%Y-%m-%d").to_string();
        let log = format!("log/jobs/{}/{}.md", time.format("%Y-%m"), job.id);
        let day = format!("log/{date}.md");
        let log_file = self.root.join(&log);
        let day_file = self.root.join(&day);
        fs::create_dir_all(log_file.parent().context("missing job log directory")?)?;

        let previous = read_optional(&log_file)?;
        ensure!(
            previous
                .as_deref()
                .is_none_or(|entry| Note::parse(entry).writer() == Some(CODE_WRITER)),
            "the job log {log} belongs to another writer"
        );
        let link = previous
            .as_deref()
            .and_then(|entry| entry.lines().find(|line| line.starts_with("Notes: [[")));
        let entry = coverage::redact_secrets(&job.entry(link));
        atomic_write(&log_file, entry.as_bytes())?;
        let day_text = coverage::redact_secrets(&job.day_line(
            &time.format("%H:%M").to_string(),
            read_optional(&day_file)?.as_deref(),
        ));
        atomic_write(&day_file, day_text.as_bytes())?;
        let mut paths = vec![log.clone(), day];
        paths.extend(self.write_session(job, &date)?);
        self.commit_paths(
            CODE_WRITER,
            &format!("Record job {}", job.id),
            &paths.iter().map(String::as_str).collect::<Vec<_>>(),
        )?;

        if job.ingest {
            self.ingest(job, &date, &log, &entry, link.is_some())?;
        }
        Ok(())
    }

    /// Writes the job's session note (`sessions/`), its day page (`bulletin/`) and its agent
    /// page (`agents/`), and returns their paths inside the vault. Nothing is committed.
    fn write_session(&self, job: &JobNote<'_>, date: &str) -> Result<Vec<String>> {
        let report = if job.report {
            session::parse_report(job.reply)
        } else {
            session::Report::off(job.reply)
        };
        let note = session::session_path(job.id, date);
        let note_file = self.root.join(&note);
        let previous = read_optional(&note_file)?;
        ensure!(
            previous
                .as_deref()
                .is_none_or(|text| Note::parse(text).writer() == Some(CODE_WRITER)),
            "the session note {note} belongs to another writer"
        );
        fs::create_dir_all(note_file.parent().context("missing session directory")?)?;
        let text = coverage::redact_secrets(&session::render_session(
            job,
            &report,
            date,
            previous.as_deref(),
        ));
        atomic_write(&note_file, text.as_bytes())?;
        let mut paths = vec![note];

        let all = session::session_rows(&self.root, None);
        let day = session::day_path(date);
        let agent = session::agent_path(job.account);
        for (path, text) in [
            (
                day.clone(),
                session::render_day(date, &all, read_optional(&self.root.join(&day))?.as_deref()),
            ),
            (
                agent.clone(),
                session::render_agent(
                    job,
                    date,
                    &all,
                    read_optional(&self.root.join(&agent))?.as_deref(),
                ),
            ),
        ] {
            let Some(text) = text else { continue };
            let file = self.root.join(&path);
            fs::create_dir_all(file.parent().context("missing page directory")?)?;
            atomic_write(&file, text.as_bytes())?;
            paths.push(path);
        }
        Ok(paths)
    }

    fn ingest(
        &self,
        job: &JobNote<'_>,
        date: &str,
        log: &str,
        entry: &str,
        linked: bool,
    ) -> Result<()> {
        let draft = self.draft(job.id)?;
        let queue = self.change_draft(job.id)?;
        let (pending, skipped) = self.pending_and_skipped(job.account, job.id, job.checked)?;
        let filed = match read_optional(&draft)? {
            Some(raw) if !linked => self.file_draft(job, date, &coverage::redact_secrets(&raw))?,
            _ => None,
        };
        let mut linked_entry = filed.as_ref().map(|filed| {
            let target = filed.trim_end_matches(".md");
            format!("{entry}Notes: [[{target}]]\n")
        });
        // Queued note changes that no longer apply are kept in the job's log, not just printed.
        if !skipped.is_empty() {
            let base = linked_entry.take().unwrap_or_else(|| entry.to_owned());
            linked_entry = Some(format!("{base}{}", skipped_record(&skipped)));
        }
        let mut paths: Vec<_> = pending.keys().map(String::as_str).collect();
        if let Some(filed) = filed.as_deref() {
            paths.push(filed);
        }
        if linked_entry.is_some() {
            paths.push(log);
        }
        if !paths.is_empty() {
            let saved = (|| {
                for (path, note) in &pending {
                    let after = coverage::redact_secrets(&note.after);
                    atomic_write(&self.root.join(path), after.as_bytes())?;
                }
                if let Some(linked_entry) = &linked_entry {
                    atomic_write(&self.root.join(log), linked_entry.as_bytes())?;
                }
                self.commit_paths(
                    job.account,
                    &format!("File notes from job {}", job.id),
                    &paths,
                )
            })();
            if let Err(error) = saved {
                for (path, note) in &pending {
                    atomic_write(&self.root.join(path), note.before.as_bytes())?;
                }
                if linked_entry.is_some() {
                    atomic_write(&self.root.join(log), entry.as_bytes())?;
                }
                if let Some(filed) = &filed {
                    self.remove_uncommitted_note(filed);
                }
                return Err(error);
            }
            for (path, note) in &pending {
                self.update_checked_baseline(path, note)?;
            }
        }
        for file in [&draft, &queue] {
            match fs::remove_file(file) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        // Keep any other files an agent left in the draft directory.
        if let Some(dir) = draft.parent() {
            let _ = fs::remove_dir(dir);
        }
        // `Learned:` facts go to the notes they name, `wrong:` marks them, unknown terms wait
        // in vault-candidates.json (§2.6).
        let routed = self.route_facts(job, date)?;
        // The linker runs over the notes this ingest wrote; a newly filed note adds forms
        // that can link older notes, so then it covers every note (a second commit).
        let mut scope: Vec<String> = pending.keys().cloned().collect();
        if let Some(filed) = &filed {
            scope.push(filed.clone());
        }
        scope.extend(routed.paths);
        scope.push(session::session_path(job.id, date));
        self.link_locked(
            if filed.is_some() || routed.filed {
                None
            } else {
                Some(scope.as_slice())
            },
            true,
        )?;
        Ok(())
    }

    fn file_draft(&self, job: &JobNote<'_>, date: &str, raw: &str) -> Result<Option<String>> {
        let mut note = Note::parse(raw);
        note.body = note.body.replacen(DRAFT_HINT, "", 1);
        if note
            .summary()
            .is_none_or(|summary| summary.trim().is_empty())
            && note.body.trim().is_empty()
        {
            return Ok(None);
        }
        let front = note.frontmatter.get_or_insert_with(Frontmatter::default);
        if front.text("type").is_none() {
            front.set("type", Value::Text("trap".into()));
        }
        if front
            .text("summary")
            .is_none_or(|summary| summary.trim().is_empty())
        {
            let summary = note
                .body
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default();
            front.set(
                "summary",
                Value::Text(summary.chars().take(super::SUMMARY_CHARS).collect()),
            );
        }
        if front.text("paths") == Some("auto") {
            front.set(
                "paths",
                Value::List(job.changes.iter().map(ChangedPath::anchor).collect()),
            );
        }
        front.remove("status");
        front.remove("scope");
        self.file(
            &note,
            &Stamp {
                writer: job.account,
                job: Some(job.id),
                created: date,
                checked: job.checked,
            },
        )
        .map(Some)
    }

    pub(super) fn remove_uncommitted_note(&self, path: &str) {
        let _ = self.git(&["reset", "--quiet", "HEAD", "--", path]);
        let _ = fs::remove_file(self.root.join(path));
    }
}

impl JobNote<'_> {
    /// The reply's first line, which the legacy `log/` entry and day line show.
    fn first_line(&self) -> &str {
        self.reply.lines().next().unwrap_or_default()
    }

    /// The legacy `log/jobs/` entry, kept beside the session note until the vault migration
    /// (T22) moves `log/` away: the app and the CLI tests still read it.
    fn entry(&self, notes: Option<&str>) -> String {
        let mut front = Frontmatter::default();
        let seconds = self.seconds.to_string();
        for (key, value) in [
            ("type", Some("job")),
            ("writer", Some(CODE_WRITER)),
            ("agent", Some(self.agent)),
            ("model", self.model),
            ("effort", self.effort),
            ("role", self.role),
            ("status", Some(self.status)),
            ("seconds", Some(&seconds)),
            ("plan", self.plan),
            ("merge_commit", self.merge_commit),
        ] {
            front.set(key, Value::Text(value.unwrap_or_default().into()));
        }
        let paths = self
            .changes
            .iter()
            .map(|change| change.path.clone())
            .collect();
        front.set("paths", Value::List(paths));
        let mut body = format!("Reply: {}\n", self.first_line());
        if let Some(notes) = notes {
            body.push_str(notes);
            body.push('\n');
        }
        Note {
            frontmatter: Some(front),
            body,
        }
        .render()
    }

    fn day_line(&self, time: &str, previous: Option<&str>) -> String {
        let prefix = format!("- {time} {} ", self.id);
        let line = format!(
            "{prefix}{}: {}, {}\n",
            self.agent,
            self.status,
            self.first_line()
        );
        let mut day = String::new();
        let mut written = false;
        for old in previous.unwrap_or_default().split_inclusive('\n') {
            if !written && (old.starts_with(&prefix) || old.trim_end() == "## Leader") {
                day.push_str(&line);
                written = true;
            }
            if !old.starts_with(&prefix) {
                day.push_str(old);
            }
        }
        if !written {
            if !day.is_empty() && !day.ends_with('\n') {
                day.push('\n');
            }
            day.push_str(&line);
        }
        day
    }
}

pub(crate) fn active_draft(room: &Path, role: &crate::roles::Resolved) -> Option<PathBuf> {
    if role.capabilities.scope() == crate::roles::EditScope::ReadOnly {
        return None;
    }
    let id = jobs::current_id()?;
    let draft = Vault::at(room, room).draft(&id).ok()?;
    draft.is_file().then_some(draft)
}

pub(crate) fn changed_paths(
    workspace: &Path,
    base: Option<&str>,
    end: Option<&str>,
    observed: &Paths,
) -> Vec<ChangedPath> {
    let paths = if let (Some(base), Some(end)) = (base, end) {
        output(project_git(workspace).args([
            "diff",
            "--name-only",
            "--relative",
            "--no-renames",
            "-z",
            base,
            end,
            "--",
            ".",
        ]))
        .map(|bytes| {
            bytes
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(<[u8]>::to_vec)
                .collect()
        })
    } else {
        None
    };
    paths
        .as_ref()
        .unwrap_or(observed)
        .iter()
        .map(|path| ChangedPath {
            path: String::from_utf8_lossy(path).into_owned(),
            needle: base
                .and_then(|base| hunk_needle(workspace, base, end, OsStr::from_bytes(path))),
        })
        .collect()
}

fn hunk_needle(workspace: &Path, base: &str, end: Option<&str>, path: &OsStr) -> Option<String> {
    let mut cmd = project_git(workspace);
    cmd.args([
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "--unified=0",
        base,
    ]);
    if let Some(end) = end {
        cmd.arg(end);
    }
    let patch = output(cmd.arg("--").arg(path))?;
    String::from_utf8_lossy(&patch).lines().find_map(|line| {
        let (_, heading) = line.strip_prefix("@@ ")?.split_once(" @@")?;
        let heading = heading.trim();
        (!heading.is_empty()).then(|| heading.to_owned())
    })
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
