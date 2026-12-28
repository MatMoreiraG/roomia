use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, FixedOffset, Local, SecondsFormat};
use serde::{Deserialize, Serialize};

use super::{
    CODE_WRITER, DecisionProvenance, Stamp, Vault, atomic_write, ensure_titled, filing_fields,
    index, list_notes,
    note::{Note, NoteType, frontmatter_range, replace_field},
};

#[derive(Clone, Copy)]
pub enum NoteActor<'a> {
    Agent { writer: &'a str, job: &'a str },
    Leader(&'a str),
    User,
}

impl<'a> NoteActor<'a> {
    pub(super) fn writer(self) -> &'a str {
        match self {
            Self::Agent { writer, .. } | Self::Leader(writer) => writer,
            Self::User => "user",
        }
    }

    pub(super) fn job(self) -> Option<&'a str> {
        match self {
            Self::Agent { job, .. } => Some(job),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub enum NoteChange {
    Comment(String),
    Ok,
    Mark {
        status: String,
        reason: Option<String>,
    },
    Status(String),
    /// Replace an owned note's prose or author fields through the outbox.
    Edit(String),
}

#[derive(Deserialize, Serialize)]
struct DraftChange {
    path: String,
    at: DateTime<FixedOffset>,
    change: NoteChange,
}

pub(super) struct PendingNote {
    pub(super) before: String,
    pub(super) after: String,
    rechecked: bool,
}

impl Vault {
    /// Record a decision without letting an inferred candidate silently become accepted.
    ///
    /// Repeated records with the same summary are idempotent. An owner-confirmed record may
    /// accept an existing proposal only when its body and scope match; it never replaces the
    /// proposal's text or any accepted note.
    pub fn record_decision(
        &self,
        note: &Note,
        stamp: &Stamp<'_>,
        provenance: DecisionProvenance,
    ) -> Result<Option<PathBuf>> {
        if !self.exists() {
            return Ok(None);
        }
        let (kind, summary) = filing_fields(note)?;
        ensure!(kind == NoteType::Decision, "expected a decision note");
        ensure_titled(note, kind, summary)?;
        ensure!(!stamp.writer.trim().is_empty(), "the writer is empty");

        let _lock = self.lock()?;
        self.audit_locked(None, stamp.job)?;

        let mut paths = Vec::new();
        list_notes(&self.root, &self.root, &mut paths);
        let mut proposed = None;
        let mut other = None;
        for path in paths
            .into_iter()
            .filter(|path| path.starts_with("decisions/"))
        {
            let Some(bytes) = self.read_vault_file(&path)? else {
                continue;
            };
            let existing = Note::parse(std::str::from_utf8(&bytes)?);
            if existing.kind() != Some(super::schema::Kind::Decision)
                || existing.summary() != Some(summary)
            {
                continue;
            }
            if provenance == DecisionProvenance::OwnerConfirmed
                && (existing.body != note.body || existing.scope() != note.scope())
            {
                bail!(
                    "decision conflict for {summary:?}: the existing decision has different body or scope"
                );
            }
            if existing.status() == Some("accepted") || existing.note_type() == Some("rule") {
                return Ok(Some(self.root.join(path)));
            }
            if existing.status() == Some("proposed") {
                proposed.get_or_insert((path, bytes, existing));
            } else {
                other.get_or_insert((path, bytes, existing));
            }
        }

        if let Some((path, before, existing)) = proposed.or(other) {
            if provenance == DecisionProvenance::OwnerConfirmed
                && existing.status() == Some("proposed")
            {
                ensure!(
                    existing
                        .writer()
                        .is_some_and(|writer| writer != CODE_WRITER),
                    "this decision is not owned by an author"
                );
                if existing.scope() == Some("room") {
                    ensure!(
                        self.active_room_rules_count()? < super::retrieve::MAX_ROOM_RULES,
                        "cannot accept another room rule: {} standing rules already exist",
                        super::retrieve::MAX_ROOM_RULES
                    );
                }
                let after =
                    replace_field(std::str::from_utf8(&before)?, "status", Some("accepted"));
                let file = self.root.join(&path);
                atomic_write(&file, after.as_bytes())?;
                if let Err(error) =
                    self.commit_paths(stamp.writer, "Confirm a vault decision", &[&path])
                {
                    atomic_write(&file, &before)?;
                    return Err(error);
                }
            }
            return Ok(Some(self.root.join(path)));
        }

        let mut candidate = note.clone();
        let status = match provenance {
            DecisionProvenance::OwnerConfirmed => "accepted",
            DecisionProvenance::Inferred => "proposed",
        };
        candidate
            .frontmatter
            .get_or_insert_with(Default::default)
            .set("status", super::note::Value::Text(status.to_owned()));
        if provenance == DecisionProvenance::OwnerConfirmed && candidate.scope() == Some("room") {
            ensure!(
                self.active_room_rules_count()? < super::retrieve::MAX_ROOM_RULES,
                "cannot add another room rule: {} standing rules already exist",
                super::retrieve::MAX_ROOM_RULES
            );
        }
        let path = self.file(&candidate, stamp)?;
        if let Err(error) = self.commit_paths(stamp.writer, "Record a vault decision", &[&path]) {
            self.remove_uncommitted_note(&path);
            return Err(error);
        }
        Ok(Some(self.root.join(path)))
    }

    /// Save an authorized note change, or queue it for the current job's landing.
    pub fn change_note(&self, actor: NoteActor<'_>, name: &str, change: NoteChange) -> Result<()> {
        if !self.exists() {
            return Ok(());
        }
        let _lock = self.lock()?;
        self.audit_locked(None, actor.job())?;
        let path = self.resolve_note(name)?;
        let mut pending = self.pending_note(&path)?;
        let queued = DraftChange {
            path: path.clone(),
            at: Local::now().fixed_offset(),
            change,
        };
        self.apply_change(actor, &queued, &mut pending, self.project_head().as_deref())?;
        if let Some(id) = actor.job() {
            ensure!(self.draft(id)?.is_file(), "this call has no writable draft");
            let queue = self.change_draft(id)?;
            let mut changes = self.read_changes(&queue)?;
            changes.push(queued);
            return atomic_write(&queue, &serde_json::to_vec(&changes)?);
        }
        let file = self.root.join(&path);
        atomic_write(&file, pending.after.as_bytes())?;
        if let Err(error) = self.commit_paths(actor.writer(), "Update a vault note", &[&path]) {
            atomic_write(&file, pending.before.as_bytes())?;
            return Err(error);
        }
        self.update_checked_baseline(&path, &pending)
    }

    pub(super) fn change_draft(&self, id: &str) -> Result<PathBuf> {
        Ok(self.draft(id)?.with_file_name("changes.json"))
    }

    fn read_changes(&self, queue: &Path) -> Result<Vec<DraftChange>> {
        match fs::read(queue) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    #[allow(dead_code)]
    pub(super) fn pending_changes(
        &self,
        writer: &str,
        job: &str,
        checked: Option<&str>,
    ) -> Result<BTreeMap<String, PendingNote>> {
        Ok(self.pending_and_skipped(writer, job, checked)?.0)
    }

    /// The job's queued note changes that still apply, and one line per change that no longer
    /// does (the note was edited or its status changed since), so the landing can record what
    /// was dropped instead of losing it with the queue.
    pub(super) fn pending_and_skipped(
        &self,
        writer: &str,
        job: &str,
        checked: Option<&str>,
    ) -> Result<(BTreeMap<String, PendingNote>, Vec<String>)> {
        let mut skipped = Vec::new();
        let mut pending = BTreeMap::new();
        for change in self.read_changes(&self.change_draft(job)?)? {
            let actor = NoteActor::Agent { writer, job };
            let result = (|| {
                let path = &change.path;
                let note = match pending.entry(path.clone()) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.pending_note(path)?)
                    }
                };
                self.apply_change(actor, &change, note, checked)
            })();
            if let Err(error) = result {
                eprintln!(
                    "Warning: skipped vault change to {} from job {job}: {error:#}",
                    change.path
                );
                skipped.push(format!("{}: {error:#}", change.path));
            }
        }
        pending.retain(|_, note| note.before != note.after);
        Ok((pending, skipped))
    }

    fn pending_note(&self, path: &str) -> Result<PendingNote> {
        agent_note_path(path)?;
        let raw = self
            .read_vault_file(path)?
            .with_context(|| format!("missing note {path}"))?;
        let before = String::from_utf8(raw)?;
        Ok(PendingNote {
            after: before.clone(),
            before,
            rechecked: false,
        })
    }

    fn apply_change(
        &self,
        actor: NoteActor<'_>,
        change: &DraftChange,
        pending: &mut PendingNote,
        checked: Option<&str>,
    ) -> Result<()> {
        let raw = &pending.after;
        let note = Note::parse(raw);
        let owner = note.writer().context("this note belongs to the user")?;
        ensure!(owner != CODE_WRITER, "this note is maintained by roomia");
        let writer = actor.writer();
        let next = match &change.change {
            NoteChange::Comment(text) => {
                let text = single_line(text);
                ensure!(!text.is_empty(), "the comment is empty");
                append_comment(raw, &comment_line(actor, &change.at, &text))
            }
            NoteChange::Ok => {
                ensure!(
                    !matches!(actor, NoteActor::User),
                    "only an agent or the leader can confirm a note"
                );
                let confirmation = match actor.job() {
                    Some(job) => format!("confirmed by {writer} in job {job}"),
                    None => format!("confirmed by {writer}"),
                };
                let line = comment_line(actor, &change.at, &confirmation);
                if raw.lines().any(|existing| existing == line) {
                    return Ok(());
                }
                let raw = checked.map_or_else(
                    || raw.to_owned(),
                    |head| replace_field(raw, "checked", Some(head)),
                );
                pending.rechecked = true;
                append_comment(&raw, &line)
            }
            NoteChange::Mark { status, reason } => {
                ensure!(
                    actor.job().is_none(),
                    "only the leader or user can mark a note"
                );
                ensure!(
                    matches!(status.as_str(), "wrong" | "outdated"),
                    "expected wrong or outdated"
                );
                let mut text = format!("marked {status}");
                if let Some(reason) = reason
                    .as_deref()
                    .map(single_line)
                    .filter(|reason| !reason.is_empty())
                {
                    text.push_str(": ");
                    text.push_str(&reason);
                }
                append_comment(
                    &replace_field(raw, "status", Some(status)),
                    &comment_line(actor, &change.at, &text),
                )
            }
            NoteChange::Status(status) => {
                ensure!(
                    matches!(actor, NoteActor::Leader(_)),
                    "only the leader can set this status"
                );
                match (note.note_type(), status.as_str()) {
                    (Some("decision" | "rule"), "accepted" | "rejected")
                    | (Some("issue"), "done" | "dropped") => {}
                    _ => bail!("cannot set {status} on this note type"),
                }
                replace_field(raw, "status", Some(status))
            }
            NoteChange::Edit(text) => {
                ensure!(
                    !matches!(actor, NoteActor::User) && owner == writer,
                    "only the writer can edit this note"
                );
                let edited = Note::parse(text);
                let (kind, _) = filing_fields(&edited)?;
                ensure!(
                    NoteType::parse(note.note_type().unwrap_or_default()) == Some(kind),
                    "the note type cannot change"
                );
                for field in [
                    "writer",
                    "job",
                    "created",
                    "checked",
                    "status",
                    "scope",
                    "supersedes",
                ] {
                    let original = note.frontmatter.as_ref().and_then(|front| front.get(field));
                    let replacement = edited
                        .frontmatter
                        .as_ref()
                        .and_then(|front| front.get(field));
                    ensure!(original == replacement, "cannot edit the {field} field");
                }
                text.clone()
            }
        };
        if matches!(
            change.change,
            NoteChange::Mark { .. } | NoteChange::Status(_)
        ) {
            self.check_room_rule_update(&change.path, &Note::parse(&next))?;
        }
        pending.after = next;
        Ok(())
    }

    pub(super) fn update_checked_baseline(&self, path: &str, note: &PendingNote) -> Result<()> {
        if note.rechecked {
            self.take_baseline(path, &Note::parse(&note.after))?;
        }
        Ok(())
    }

    /// Save free text to a file under user/ and commit only that file as the user.
    pub fn save_user_note(&self, actor: NoteActor<'_>, path: &str, text: &str) -> Result<()> {
        if !self.exists() {
            return Ok(());
        }
        ensure!(
            matches!(actor, NoteActor::User),
            "only the user can save a user note"
        );
        let path = index::normalize(path).context("invalid user note path")?;
        ensure!(
            path.starts_with("user/") && path.ends_with(".md"),
            "a user note belongs under user/"
        );
        ensure!(
            Note::parse(text).belongs_to_user(),
            "the writer field is reserved"
        );
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let before = self.read_vault_file(&path)?;
        if let Some(raw) = &before {
            ensure!(
                Note::parse(std::str::from_utf8(raw)?).belongs_to_user(),
                "the note belongs to another writer"
            );
        }
        let file = self.safe_vault_file(&path)?;
        atomic_write(&file, text.as_bytes())?;
        if let Err(error) = self.commit_paths("user", "Save a user note", &[&path]) {
            match before {
                Some(bytes) => atomic_write(&file, &bytes)?,
                None => self.remove_uncommitted_note(&path),
            }
            return Err(error);
        }
        Ok(())
    }

    /// The vault path of the existing user note `name`, given as `NAME`, `NAME.md` or
    /// `user/NAME.md`. Any other note is refused.
    pub fn user_note(&self, name: &str) -> Result<String> {
        let path = if name.contains('/') {
            self.resolve_note(name)?
        } else {
            self.resolve_note(&format!("user/{name}"))?
        };
        ensure!(
            is_user_note(&path),
            "only the notes under user/ can be edited or deleted"
        );
        ensure!(
            self.read_vault_file(&path)?.is_some(),
            "no user note matches {name}"
        );
        Ok(path)
    }

    /// Copy a note into user/, optionally starting with the user's edited text.
    pub fn copy_note(
        &self,
        actor: NoteActor<'_>,
        name: &str,
        edited: Option<&str>,
    ) -> Result<Option<PathBuf>> {
        if !self.exists() {
            return Ok(None);
        }
        ensure!(
            matches!(actor, NoteActor::User),
            "only the user can make a user copy"
        );
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let path = self.resolve_note(name)?;
        let source = self.read_vault_file(&path)?.context("note disappeared")?;
        let text = edited.unwrap_or(std::str::from_utf8(&source)?);
        self.save_copy(&path, text).map(Some)
    }

    pub(super) fn save_copy(&self, path: &str, text: &str) -> Result<PathBuf> {
        let stem = Path::new(path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("missing note name")?;
        let copy = replace_field(
            &replace_field(text, "writer", None),
            "copied_from",
            Some(path),
        );
        let folder = self.safe_vault_file("user/placeholder.md")?;
        let folder = folder.parent().context("missing user folder")?;
        let name = write_numbered(folder, &format!("{stem}-copy"), copy.as_bytes())?;
        let rel = format!("user/{name}");
        if let Err(error) = self.commit_paths("user", "Copy a vault note", &[&rel]) {
            self.remove_uncommitted_note(&rel);
            return Err(error);
        }
        Ok(self.root.join(rel))
    }

    /// Move a note into .trash/ and record the deletion in a user commit.
    pub fn delete_note(&self, actor: NoteActor<'_>, name: &str) -> Result<Option<PathBuf>> {
        if !self.exists() {
            return Ok(None);
        }
        ensure!(
            matches!(actor, NoteActor::User),
            "only the user can move a note to trash"
        );
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let path = self.resolve_note(name)?;
        let original = self.root.join(&path);
        let before = self.read_vault_file(&path)?.context("note disappeared")?;
        let stem = original
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("missing note name")?;
        let folder = self.safe_vault_file(".trash/placeholder.md")?;
        let folder = folder.parent().context("missing trash folder")?;
        let name = write_numbered(folder, stem, &before)?;
        let trashed = format!(".trash/{name}");
        if let Err(error) = fs::remove_file(&original) {
            self.remove_uncommitted_note(&trashed);
            return Err(error.into());
        }
        if let Err(error) = self.commit_paths("user", "Trash a vault note", &[&path, &trashed]) {
            atomic_write(&original, &before)?;
            self.remove_uncommitted_note(&trashed);
            return Err(error);
        }
        Ok(Some(self.root.join(trashed)))
    }

    fn resolve_note(&self, name: &str) -> Result<String> {
        let name = index::normalize(name)
            .filter(|name| !name.is_empty())
            .context("invalid note name")?;
        let stem = name.strip_suffix(".md").unwrap_or(&name);
        if stem.contains('/') {
            let path = format!("{stem}.md");
            let top = path.split('/').next().unwrap_or_default();
            ensure!(top != "log" && !top.starts_with('.'), "{path} is reserved");
            return Ok(path);
        }
        let mut paths = Vec::new();
        list_notes(&self.root, &self.root, &mut paths);
        let file = format!("{stem}.md");
        paths.retain(|path| path.rsplit('/').next() == Some(file.as_str()));
        ensure!(
            paths.len() <= 1,
            "ambiguous note {name}; use its vault path"
        );
        paths
            .pop()
            .with_context(|| format!("no note matches {name}"))
    }

    fn safe_vault_file(&self, path: &str) -> Result<PathBuf> {
        ensure!(
            index::normalize(path).as_deref() == Some(path),
            "invalid vault path {path}"
        );
        let file = self.root.join(path);
        let parent = file.parent().context("missing note directory")?;
        let relative = parent.strip_prefix(&self.root)?;
        let mut folder = self.root.clone();
        for part in relative {
            folder.push(part);
            ensure!(
                fs::symlink_metadata(&folder)?.is_dir(),
                "invalid note directory {}",
                folder.display()
            );
        }
        Ok(file)
    }

    pub(super) fn read_vault_file(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let result = (|| -> Result<Option<Vec<u8>>> {
            let file = self.safe_vault_file(path)?;
            if !fs::symlink_metadata(&file)?.is_file() {
                return Ok(None);
            }
            Ok(Some(fs::read(file)?))
        })();
        match result {
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            result => result,
        }
    }
}

/// Whether `relative` is `user/NAME.md`: the only notes the app and the CLI edit.
pub fn is_user_note(relative: &str) -> bool {
    let path = Path::new(relative);
    let mut parts = path.components();
    path.components().count() == 2
        && matches!(
            parts.next(),
            Some(std::path::Component::Normal(folder)) if folder == "user"
        )
        && path.extension().is_some_and(|extension| extension == "md")
}

fn agent_note_path(path: &str) -> Result<()> {
    ensure!(
        path.ends_with(".md")
            && path
                .split('/')
                .next()
                .is_some_and(|folder| matches!(folder, "knowledge" | "decisions" | "open")),
        "{path} is reserved"
    );
    Ok(())
}

pub(super) fn single_line(text: &str) -> String {
    text.trim().replace("\r\n", "\n").replace(['\n', '\r'], " ")
}

pub(super) fn comment_line(actor: NoteActor<'_>, at: &DateTime<FixedOffset>, text: &str) -> String {
    let at = at.to_rfc3339_opts(SecondsFormat::Nanos, false);
    let writer = actor.writer();
    match actor.job() {
        Some(job) => format!("- {at} {writer} (job {job}): {text}"),
        None => format!("- {at} {writer}: {text}"),
    }
}

pub(super) fn append_comment(raw: &str, comment: &str) -> String {
    if raw.lines().any(|line| line == comment) {
        return raw.to_owned();
    }
    let newline = if raw.starts_with("---\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let body = frontmatter_range(raw).map_or(0, |(_, body)| body);
    let mut offset = body;
    let mut comments = false;
    let mut fence = None;
    for line in raw[body..].split_inclusive('\n') {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() <= 3 {
            let marker = trimmed.chars().next();
            if matches!(marker, Some('`' | '~')) {
                let count = trimmed
                    .chars()
                    .take_while(|character| Some(*character) == marker)
                    .count();
                match fence {
                    Some((open, length))
                        if marker == open
                            && count >= length
                            && trimmed[count..].trim().is_empty() =>
                    {
                        fence = None
                    }
                    None if count >= 3 => fence = Some((marker, count)),
                    _ => {}
                }
            } else if fence.is_none() {
                let heading = trimmed.bytes().take_while(|byte| *byte == b'#').count();
                if (1..=2).contains(&heading) && trimmed[heading..].starts_with(char::is_whitespace)
                {
                    if comments {
                        break;
                    }
                    comments = trimmed.trim_end() == "## Comments";
                }
            }
        }
        offset += line.len();
    }
    let (before, after) = raw.split_at(offset);
    let mut result = before.to_owned();
    if !before.ends_with('\n') {
        result.push_str(newline);
    }
    if !comments {
        result.push_str(newline);
        result.push_str("## Comments");
        result.push_str(newline);
    }
    result.push_str(comment);
    result.push_str(newline);
    if !after.is_empty() && !after.starts_with(newline) {
        result.push_str(newline);
    }
    result.push_str(after);
    result
}

pub(super) fn write_numbered(folder: &Path, stem: &str, bytes: &[u8]) -> Result<String> {
    write_numbered_as(folder, stem, "md", bytes)
}

/// [`write_numbered`] for a file with another extension.
pub(super) fn write_numbered_as(
    folder: &Path,
    stem: &str,
    extension: &str,
    bytes: &[u8],
) -> Result<String> {
    for number in 1.. {
        let name = if number == 1 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}-{number}.{extension}")
        };
        let path = folder.join(&name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes) {
                    let _ = fs::remove_file(path);
                    return Err(error.into());
                }
                return Ok(name);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("file number exhausted")
}
