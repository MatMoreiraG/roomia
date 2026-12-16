//! The outbox harvested from jobs and ingested through the validator (§3).
//!
//! A job in its own checkout may leave full notes as `<checkout>/.roomia-outbox/<Title>.md`.
//! `Worktree::create` makes the folder and lists it in the file `git rev-parse --git-path
//! info/exclude` names, so Git never sees it. Right before each `Worktree::seal` the adapter
//! calls [`Vault::harvest_outbox`], which moves the notes to `<room>/vault/.drafts/<id>/outbox/`
//! (the checkout is left with an empty outbox, so nothing of it can reach the job commit even
//! when the exclude line was removed). Once the job lands, completion calls
//! [`Vault::ingest_outbox`]: every note whose title names a gardened vault note goes through
//! the gardener validator and [`Vault::garden_ingest`] exactly like a gardener's reply. A
//! title that names no vault note (file name or alias) files a new one the way a job's draft
//! is filed ([`Vault::file`]): the note needs a `type` and a `summary`, its folder comes from
//! the type and its name from the title (the old types keep their summary slug), and it is
//! stamped with the job's account, id and date. The job cannot set `status`, `scope` or
//! `verified_by`. A title with no letter or digit or one that looks like a path, a likely
//! secret, and a title naming a note the gardener does not write are rejected. The outcome is
//! kept in `.drafts/<id>/outbox.json` and the drafts outbox is removed, so a note is filed
//! once.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::Local;
use serde::{Deserialize, Serialize};

use super::{
    Stamp, Vault,
    coverage::scan_secrets,
    filing_fields,
    garden::{
        Batch, BatchItem, GardenAuthor, Ingested, OUTLINE_LINES, PRIORITY_STUB, Rejection,
        fold_title,
    },
    inventory::{self, Inventory},
    note::{Frontmatter, Note, Value},
    note_title,
    schema::{Kind, USER_FOLDER},
};
use crate::workspace::OUTBOX;

/// The most notes one job's outbox may hand in; later ones are dropped.
pub(crate) const MAX_FILES: usize = 20;
/// The largest outbox note taken, in bytes.
pub(crate) const MAX_BYTES: u64 = 64 * 1024;
/// The outcome of an ingested outbox, next to the job's draft.
const RESULT_FILE: &str = "outbox.json";
/// The saved inventory in the room folder, when `roomia vault inventory` ran.
const INVENTORY_FILE: &str = "vault-inventory.json";

/// What an outbox ingest did, saved as `.drafts/<id>/outbox.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct OutboxResult {
    pub filed: Vec<String>,
    pub rejected: Vec<Rejection>,
}

/// The outbox note title of `name`, when it is a plain `<Title>.md` file name.
fn outbox_title(name: &str) -> Option<&str> {
    let title = name.strip_suffix(".md")?;
    (!title.trim().is_empty() && !title.starts_with('.') && !title.contains(['/', '\\']))
        .then_some(title)
}

/// Moves `from` to `to`, copying across file systems.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to)?;
    fs::remove_file(from)
}

/// Whether any vault note, the gardener's or not, has `name` as its file name or an alias.
fn names_a_note(notes: &[(String, String)], name: &str) -> bool {
    let wanted = fold_title(name);
    notes.iter().any(|(rel, text)| {
        let file = rel.rsplit('/').next().unwrap_or(rel);
        fold_title(file.strip_suffix(".md").unwrap_or(file)) == wanted
            || Note::parse(text)
                .aliases()
                .iter()
                .any(|alias| fold_title(alias) == wanted)
    })
}

/// The batch item an outbox note for the vault note `rel` asks for, or `None` when the note
/// is not one the gardener writes.
fn outbox_item(rel: &str, note: &Note, inventory: &Inventory) -> Option<BatchItem> {
    let kind = note.kind()?;
    if !super::garden::gardened(kind)
        || note.belongs_to_user()
        || rel.starts_with(&format!("{USER_FOLDER}/"))
        || !rel.starts_with(&format!("{}/", kind.folder()))
        || note.status() == Some("removed")
    {
        return None;
    }
    let title = rel.rsplit('/').next()?.strip_suffix(".md")?.to_owned();
    let first_path = || {
        note.paths()
            .first()
            .map(|anchor| anchor.split('#').next().unwrap_or(anchor).to_owned())
    };
    let source = match kind {
        Kind::File | Kind::Module => note.field("path").map(str::to_owned).or_else(first_path),
        Kind::Command | Kind::Screen => note
            .field("source")
            .map(|source| source.split('#').next().unwrap_or(source).to_owned()),
        _ => first_path(),
    };
    let lines = if kind == Kind::File {
        source
            .as_deref()
            .and_then(|path| inventory.files.iter().find(|file| file.path == path))
            .map(|file| file.lines)
            .or_else(|| {
                note.field("lines")
                    .and_then(|lines| lines.trim().parse().ok())
            })
            .unwrap_or(0)
            .min(OUTLINE_LINES)
    } else {
        0
    };
    Some(BatchItem {
        note: rel.to_owned(),
        title,
        kind,
        source,
        lines,
        outline: false,
        priority: PRIORITY_STUB + 1,
        reason: Some("outbox".to_owned()),
        refresh: note.status() == Some("written"),
    })
}

/// One outbox note as a `=== note: TITLE ===` reply block: a frontmatter `summary` becomes the
/// summary line, a leading `# ` title is dropped and `===` lines (block markers) are left out.
fn reply_block(title: &str, text: &str) -> String {
    let note = Note::parse(text);
    let mut block = format!("=== note: {title} ===\n");
    if let Some(summary) = note
        .summary()
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
    {
        block.push_str(&format!("summary: {summary}\n"));
    }
    let mut heading_seen = false;
    for line in note.body.lines() {
        if line.trim_start().starts_with("===") {
            continue;
        }
        if !heading_seen && line.starts_with("# ") {
            heading_seen = true;
            continue;
        }
        if line.starts_with("## ") {
            heading_seen = true;
        }
        block.push_str(line);
        block.push('\n');
    }
    block
}

impl Vault {
    /// `.drafts/<id>/outbox/` in the vault.
    fn outbox_dir(&self, id: &str) -> Result<PathBuf> {
        Ok(self
            .draft(id)?
            .parent()
            .context("missing draft directory")?
            .join("outbox"))
    }

    /// Moves the `<Title>.md` notes in the outbox of the job checkout at `checkout` into the
    /// job's drafts (see the module docs) and returns their file names. Anything else in the
    /// outbox (folders, links, other files, notes over [`MAX_BYTES`] or past [`MAX_FILES`]) is
    /// removed, so the checkout's outbox is empty afterwards. Nothing happens without a vault.
    pub(crate) fn harvest_outbox(&self, id: &str, checkout: &Path) -> Result<Vec<String>> {
        let source = checkout.join(OUTBOX);
        if !self.exists() {
            return Ok(Vec::new());
        }
        let entries = match fs::read_dir(&source) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", source.display()));
            }
        };
        let mut entries: Vec<_> = entries.collect::<io::Result<_>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        let target = self.outbox_dir(id)?;
        let mut taken = Vec::new();
        for entry in entries {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let wanted = meta.is_file()
                && meta.len() <= MAX_BYTES
                && taken.len() < MAX_FILES
                && outbox_title(&name).is_some();
            if wanted {
                fs::create_dir_all(&target)?;
                move_file(&path, &target.join(&name))
                    .with_context(|| format!("could not move {}", path.display()))?;
                taken.push(name);
            } else if meta.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        Ok(taken)
    }

    /// Files the job's harvested outbox through the gardener validator, as `account` (see the
    /// module docs). `None` when the job left no outbox notes.
    pub(crate) fn ingest_outbox(&self, id: &str, account: &str) -> Result<Option<Ingested>> {
        let dir = self.outbox_dir(id)?;
        let mut files: Vec<(String, PathBuf)> = match fs::read_dir(&dir) {
            Ok(entries) => entries
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let title = outbox_title(&name)?.to_owned();
                    entry
                        .file_type()
                        .ok()?
                        .is_file()
                        .then(|| (title, entry.path()))
                })
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", dir.display()));
            }
        };
        files.sort();
        if files.is_empty() {
            fs::remove_dir_all(&dir).ok();
            return Ok(None);
        }
        let room = self.root.parent().unwrap_or(&self.root);
        let inventory_path = room.join(INVENTORY_FILE);
        let inventory = if inventory_path.is_file() {
            inventory::load(&inventory_path)?
        } else {
            Inventory::default()
        };
        let notes = self.note_texts();
        let known = Batch {
            id: format!("outbox {id}"),
            group: "outbox".to_owned(),
            items: notes
                .iter()
                .filter_map(|(rel, text)| outbox_item(rel, &Note::parse(text), &inventory))
                .collect(),
        };
        let mut chosen: Vec<BatchItem> = Vec::new();
        let mut reply = String::new();
        let mut unknown = Vec::new();
        let mut new = Vec::new();
        for (title, path) in &files {
            let text = fs::read_to_string(path)
                .with_context(|| format!("could not read {}", path.display()))?;
            match known.item(title) {
                Some(item) if !chosen.iter().any(|seen| seen.note == item.note) => {
                    reply.push_str(&reply_block(&item.title, &text));
                    chosen.push(item.clone());
                }
                Some(item) => unknown.push(Rejection {
                    note: format!("{title}.md"),
                    reasons: vec![format!("a second outbox note for {}", item.note)],
                }),
                None if names_a_note(&notes, title) => unknown.push(Rejection {
                    note: format!("{title}.md"),
                    reasons: vec![format!(
                        "no vault note the gardener writes is named {title}"
                    )],
                }),
                None => new.push((title, text)),
            }
        }
        let mut done = if chosen.is_empty() {
            Ingested::default()
        } else {
            let batch = Batch {
                items: chosen,
                ..known
            };
            let by = GardenAuthor {
                account,
                job: Some(id),
            };
            self.garden_ingest(&batch, &reply, &by, &inventory)?
        };
        done.rejected.extend(unknown);
        if !new.is_empty() {
            self.file_outbox_notes(id, account, &new, &mut done)?;
        }
        let result = OutboxResult {
            filed: done.filed.clone(),
            rejected: done.rejected.clone(),
        };
        let record = dir.with_file_name(RESULT_FILE);
        super::atomic_write(&record, serde_json::to_string_pretty(&result)?.as_bytes())?;
        fs::remove_dir_all(&dir).with_context(|| format!("could not remove {}", dir.display()))?;
        Ok(Some(done))
    }

    /// Files each `(title, text)` of `new`, whose title names no vault note, as a new note of
    /// the job (see the module docs) and adds the outcome to `done`.
    fn file_outbox_notes(
        &self,
        id: &str,
        account: &str,
        new: &[(&String, String)],
        done: &mut Ingested,
    ) -> Result<()> {
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let date = Local::now().format("%Y-%m-%d").to_string();
        let head = self.project_head();
        let stamp = Stamp {
            writer: account,
            job: Some(id),
            created: &date,
            checked: head.as_deref(),
        };
        let mut filed = false;
        for (title, text) in new {
            match self.file_outbox_note(title, text, &stamp) {
                Ok(path) => {
                    done.filed.push(path);
                    filed = true;
                }
                Err(error) => done.rejected.push(Rejection {
                    note: format!("{title}.md"),
                    reasons: vec![format!("{error:#}")],
                }),
            }
        }
        // A new note adds names that older notes can link, so the linker covers every note.
        if filed && let Err(error) = self.link_locked(None, true) {
            done.warnings.push(format!("linking failed: {error:#}"));
        }
        Ok(())
    }

    /// Files and commits one new outbox note, under the vault lock the caller holds.
    fn file_outbox_note(&self, title: &str, text: &str, stamp: &Stamp) -> Result<String> {
        ensure!(
            title.chars().any(char::is_alphanumeric),
            "the title has no letter or digit"
        );
        ensure!(
            !title.contains("..") && !title.contains(['/', '\\', '›']),
            "the title looks like a path"
        );
        let secrets: BTreeSet<&str> = scan_secrets(&format!("{title}\n{text}"))
            .iter()
            .map(|finding| finding.kind.name())
            .collect();
        ensure!(
            secrets.is_empty(),
            "contains a likely secret ({})",
            Vec::from_iter(secrets).join(", ")
        );
        let mut note = Note::parse(text);
        let front = note.frontmatter.get_or_insert_with(Frontmatter::default);
        // These are not the job's to claim; `file` stamps the writer, job and dates.
        for key in ["status", "scope", "verified_by"] {
            front.remove(key);
        }
        if front.text("paths") == Some("auto") {
            front.remove("paths");
        }
        front.set("title", Value::Text(title.to_owned()));
        let (kind, summary) = filing_fields(&note)?;
        ensure!(!summary.trim().is_empty(), "the summary is empty");
        // The name a new kind is filed under can differ from the title (a command loses its
        // arguments), and that name must be new as well.
        if let Some(name) = note_title(&note, kind, summary) {
            ensure!(
                !names_a_note(&self.note_texts(), &name),
                "a vault note is already named {name}"
            );
        }
        let path = self.file(&note, stamp)?;
        let message = format!(
            "File a vault note from the outbox (job {})",
            stamp.job.unwrap_or_default()
        );
        if let Err(error) = self.commit_paths(stamp.writer, &message, &[&path]) {
            self.remove_uncommitted_note(&path);
            return Err(error);
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{
        CODE_WRITER,
        inventory::{FileEntry, ItemEntry, ItemKind},
    };

    const STUB: &str = "---
type: file
summary: \"merge_queue.rs: not described yet\"
aliases: []
writer: roomia
authors: []
created: 2026-12-07
checked: abc
status: stub
verified_by: []
path: src/merge_queue.rs
lines: 120
lang: rust
---
merge_queue.rs: not described yet

## Where it lives

## What it does

## How it works

## How to change it safely

## Cautions

## Related

";

    /// A full note as an agent writes it to the outbox: frontmatter summary, `#` title, sections.
    const NOTE: &str = "---
summary: Lands each finished job's checkout one at a time: merge, tests, then fast-forward.
---
# merge_queue.rs

## Where it lives
`src/merge_queue.rs` sits next to the job code in the core crate.
## What it does
It keeps the finished jobs in order and lands them one after another, so two jobs never move
the main branch at the same time. `MergeQueue` holds the waiting jobs.
## How it works
`run_merge` takes the next job, merges its branch into a scratch checkout and runs the tests
there. When they pass, `land_next` fast-forwards the main branch and wakes the next job.
A failed merge leaves the job blocked with the reason.
## How to change it safely
Keep the single lock around the whole landing; two landings at once would race on the branch.
Run the merge tests after any change.
## Cautions
A job that holds the lock for a long test run delays every job behind it.
";

    struct Fixture {
        _dir: tempfile::TempDir,
        workspace: PathBuf,
        vault: Vault,
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = crate::test_git(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::Builder::new()
                .prefix("roomia-outbox-")
                .tempdir()
                .expect("temporary folder");
            let workspace =
                roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room).expect("room");
            fs::create_dir_all(workspace.join("src")).expect("src");
            fs::write(workspace.join(".gitignore"), ".roomia/\n").expect("ignore");
            fs::write(
                workspace.join("src/merge_queue.rs"),
                "pub struct MergeQueue;\npub fn run_merge() {}\npub fn land_next() {}\n",
            )
            .expect("source");
            git(&workspace, &["init", "--quiet", "--initial-branch=main"]);
            git(&workspace, &["add", "--all"]);
            git(
                &workspace,
                &["commit", "--quiet", "-m", "Add the merge queue"],
            );
            let vault = Vault::init(&room, &workspace).expect("vault");
            let item = |name: &str| ItemEntry {
                kind: ItemKind::Fn,
                name: name.into(),
                visibility: "pub".into(),
                signature: format!("pub fn {name}()"),
                doc: None,
                start_line: 1,
                end_line: 1,
            };
            let found = Inventory {
                files: vec![FileEntry {
                    path: "src/merge_queue.rs".into(),
                    lines: 120,
                    lang: "rust".into(),
                    defines: ["run_merge", "land_next", "MergeQueue"]
                        .into_iter()
                        .map(item)
                        .collect(),
                    ..FileEntry::default()
                }],
                ..Inventory::default()
            };
            inventory::save(&room.join(INVENTORY_FILE), &found).expect("inventory");
            let stub = vault.root().join("files/merge_queue.rs.md");
            fs::create_dir_all(stub.parent().expect("parent")).expect("folder");
            fs::write(stub, STUB).expect("stub");
            vault.commit(CODE_WRITER, "Stubs").expect("commit");
            Self {
                _dir: dir,
                workspace,
                vault,
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_harvested_note_is_filed_through_the_validator_once() -> Result<()> {
        let fx = Fixture::new();
        let checkout = fx.workspace.join("checkout");
        let outbox = checkout.join(OUTBOX);
        fs::create_dir_all(outbox.join("nested"))?;
        fs::write(outbox.join("merge_queue.rs.md"), NOTE)?;
        fs::write(outbox.join("Nothing here.md"), NOTE)?;
        fs::write(outbox.join("notes.txt"), "not a note")?;
        std::os::unix::fs::symlink(fx.workspace.join("src/merge_queue.rs"), outbox.join("l.md"))?;

        let taken = fx.vault.harvest_outbox("job1", &checkout)?;
        assert_eq!(taken, ["Nothing here.md", "merge_queue.rs.md"]);
        assert_eq!(fs::read_dir(&outbox)?.count(), 0, "the outbox is emptied");
        let drafts = fx.vault.root().join(".drafts/job1/outbox");
        assert!(drafts.join("merge_queue.rs.md").is_file());

        let done = fx
            .vault
            .ingest_outbox("job1", "claude2")?
            .expect("an outbox");
        assert_eq!(done.filed, ["files/merge_queue.rs.md"]);
        assert_eq!(done.rejected.len(), 1, "{:?}", done.rejected);
        assert_eq!(done.rejected[0].note, "Nothing here.md");
        let text = fs::read_to_string(fx.vault.root().join("files/merge_queue.rs.md"))?;
        let note = Note::parse(&text);
        assert_eq!(note.status(), Some("written"), "{text}");
        assert_eq!(note.list("authors"), ["claude2"]);
        assert!(
            note.body.starts_with("Lands each finished job's checkout"),
            "{text}"
        );
        assert!(!drafts.exists(), "the drafts outbox is removed once filed");
        let record: OutboxResult = serde_json::from_str(&fs::read_to_string(
            fx.vault.root().join(".drafts/job1").join(RESULT_FILE),
        )?)?;
        assert_eq!(record.filed, ["files/merge_queue.rs.md"]);
        let log = git(fx.vault.root(), &["log", "-1", "--format=%an %s"]);
        assert!(
            log.starts_with("claude2 Garden outbox job1 (job job1)"),
            "{log}"
        );

        // A second completion finds nothing left to file.
        assert!(fx.vault.ingest_outbox("job1", "claude2")?.is_none());
        Ok(())
    }

    #[test]
    fn a_failing_outbox_note_stays_a_stub_with_the_reasons() -> Result<()> {
        let fx = Fixture::new();
        let checkout = fx.workspace.join("checkout");
        fs::create_dir_all(checkout.join(OUTBOX))?;
        fs::write(
            checkout.join(OUTBOX).join("merge_queue.rs.md"),
            NOTE.replace("`land_next`", "`land_everything_now`"),
        )?;
        fx.vault.harvest_outbox("job2", &checkout)?;
        let done = fx.vault.ingest_outbox("job2", "codex")?.expect("an outbox");
        assert!(done.filed.is_empty());
        assert_eq!(
            done.rejected[0].reasons,
            ["mentions missing `land_everything_now`"]
        );
        let text = fs::read_to_string(fx.vault.root().join("files/merge_queue.rs.md"))?;
        assert!(text.contains("status: stub"), "{text}");
        Ok(())
    }

    #[test]
    fn no_outbox_and_no_vault_do_nothing() -> Result<()> {
        let fx = Fixture::new();
        assert!(fx.vault.ingest_outbox("job3", "codex")?.is_none());
        assert!(fx.vault.harvest_outbox("job3", &fx.workspace)?.is_empty());
        let none = Vault::at(&fx.workspace.join("no-room"), &fx.workspace);
        fs::create_dir_all(fx.workspace.join(OUTBOX))?;
        fs::write(fx.workspace.join(OUTBOX).join("a.md"), "x")?;
        assert!(none.harvest_outbox("job3", &fx.workspace)?.is_empty());
        assert!(fx.workspace.join(OUTBOX).join("a.md").is_file());
        Ok(())
    }

    /// Puts `notes` in a checkout's outbox, then harvests and ingests them as job `id`.
    fn ingest(fx: &Fixture, id: &str, notes: &[(&str, &str)]) -> Result<Ingested> {
        let outbox = fx.workspace.join("checkout").join(OUTBOX);
        fs::create_dir_all(&outbox)?;
        for (name, text) in notes {
            fs::write(outbox.join(name), text)?;
        }
        fx.vault
            .harvest_outbox(id, &fx.workspace.join("checkout"))?;
        Ok(fx.vault.ingest_outbox(id, "codex")?.expect("an outbox"))
    }

    const NEW: &str = "---
type: concept
summary: Jobs land one at a time so the main branch never moves twice at once.
status: written
writer: someone
created: 2000-01-01
---
The queue holds finished jobs.
";

    #[test]
    fn a_new_title_files_a_new_note() -> Result<()> {
        let fx = Fixture::new();
        let done = ingest(&fx, "job4", &[("Landing order.md", NEW)])?;
        assert_eq!(done.filed, ["concepts/Landing order.md"], "{done:?}");
        assert!(done.rejected.is_empty(), "{:?}", done.rejected);
        let text = fs::read_to_string(fx.vault.root().join(&done.filed[0]))?;
        let note = Note::parse(&text);
        assert_eq!(note.field("writer"), Some("codex"), "{text}");
        assert_eq!(note.field("job"), Some("job4"), "{text}");
        assert_ne!(note.field("created"), Some("2000-01-01"), "{text}");
        assert_ne!(note.status(), Some("written"), "{text}");
        assert!(note.body.contains("finished jobs"), "{text}");
        let log = git(fx.vault.root(), &["log", "--format=%an %s"]);
        assert!(
            log.contains("codex File a vault note from the outbox (job job4)"),
            "{log}"
        );
        Ok(())
    }

    #[test]
    fn a_title_of_an_existing_note_never_files_a_second_one() -> Result<()> {
        let fx = Fixture::new();
        let mine = fx.vault.root().join("user/Mine.md");
        fs::create_dir_all(mine.parent().expect("parent"))?;
        fs::write(&mine, "my own note\n")?;
        let done = ingest(
            &fx,
            "job5",
            &[("Mine.md", NEW), ("merge_queue.rs.md", NOTE)],
        )?;
        assert_eq!(done.filed, ["files/merge_queue.rs.md"], "{done:?}");
        assert_eq!(
            done.rejected[0].reasons,
            ["no vault note the gardener writes is named Mine"]
        );
        assert_eq!(fs::read_to_string(&mine)?, "my own note\n");
        Ok(())
    }

    #[test]
    fn a_new_note_with_a_bad_title_or_a_secret_is_rejected() -> Result<()> {
        let fx = Fixture::new();
        let secret = format!("{NEW}key = sk-abcdefghijklmnopqrstuvwxyz0123456789\n");
        let done = ingest(
            &fx,
            "job6",
            &[
                ("!!!.md", NEW),
                ("a..b.md", NEW),
                ("a › b.md", NEW),
                ("Leak.md", &secret),
            ],
        )?;
        assert!(done.filed.is_empty(), "{done:?}");
        let reasons: Vec<_> = done
            .rejected
            .iter()
            .map(|rejection| (rejection.note.as_str(), rejection.reasons[0].as_str()))
            .collect();
        assert_eq!(
            reasons,
            [
                ("!!!.md", "the title has no letter or digit"),
                ("Leak.md", "contains a likely secret (api-key)"),
                ("a › b.md", "the title looks like a path"),
                ("a..b.md", "the title looks like a path"),
            ]
        );
        assert!(!fx.vault.root().join("concepts/Leak.md").exists());
        Ok(())
    }
}
