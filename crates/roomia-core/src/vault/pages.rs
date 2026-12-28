//! The wiki's pages, written by code from the notes in the run log. No model is called here.
//!
//! `vault/wiki/` holds `Home.md`, `All files.md` and one page per explained file under `files/`,
//! named after the file, so writing again replaces the page instead of adding one. The pages are
//! for the person: they are not vault notes, so nothing that gives agents their memory reads them.
//!
//! A page carries the digest of its own body. Code replaces only a page whose digest still
//! matches, or an empty file (what following a link to a missing page leaves behind). Anything
//! else at a page's path is a person's text and is kept.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use super::{
    CODE_WRITER, Vault,
    claims::{self, ClaimCheck, ClaimKey, Verdict},
    explain::Plan,
    explain_log::{RunLog, key},
    explain_reply::{ReplyClaim, ReplyNote, map_links},
    hex,
    note::Note,
    parts,
    ranges::SourceRange,
};
use crate::room::atomic_write;

/// The vault folder of the pages.
pub const WIKI_FOLDER: &str = "wiki";
/// Pages committed by one git command, which has a limit to its arguments.
const COMMITTED_AT_ONCE: usize = 100;

/// What writing the pages did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PagesWritten {
    /// Vault paths of the pages created or changed.
    pub pages: Vec<String>,
    /// Pages left as they are: a person wrote or edited what is there.
    pub kept: Vec<String>,
    /// The parts marked written.
    pub parts: Vec<String>,
    /// The ranges of those parts, for [`RunLog::forget`].
    pub settled: Vec<SourceRange>,
}

/// The words code writes on a page.
struct Labels {
    all_files: &'static str,
    claims: &'static str,
    /// The heading of one part of a file explained in several, before `first-last`.
    lines: &'static str,
    partly: &'static str,
    /// A page notice when a claim it cites needs a look.
    claims_stale: &'static str,
    /// The mark after a claim whose evidence needs a look.
    claim_stale: &'static str,
    not_yet: &'static str,
    left_out: &'static str,
}

const ENGLISH: Labels = Labels {
    all_files: "All files",
    claims: "Claims",
    lines: "Lines",
    partly: "Only part of this file is explained so far.",
    claims_stale: "Some claims need a look.",
    claim_stale: "needs a look",
    not_yet: "not explained yet",
    left_out: "left out",
};

const PORTUGUESE: Labels = Labels {
    all_files: "Todos os arquivos",
    claims: "Afirmações",
    lines: "Linhas",
    partly: "Só parte deste arquivo foi explicada até agora.",
    claims_stale: "Algumas afirmações precisam de revisão.",
    claim_stale: "precisa de revisão",
    not_yet: "ainda não explicado",
    left_out: "ficou de fora",
};

impl Labels {
    fn of(language: &str) -> &'static Self {
        let language = language.to_ascii_lowercase();
        if language.starts_with("pt") || language.starts_with("portug") {
            &PORTUGUESE
        } else {
            &ENGLISH
        }
    }
}

impl Vault {
    /// Writes a page for every file the log has a note of, then the list of all files and the
    /// home page, commits them, and marks written each part of `records` whose source is all
    /// explained. `project` is the plan of the whole repository, not only of the chosen parts.
    ///
    /// The log is left as it is: file its claims, then pass [`PagesWritten::settled`] to
    /// [`RunLog::forget`].
    pub fn write_pages(
        &self,
        project: &Plan,
        log: &RunLog,
        records: &Path,
        language: &str,
    ) -> Result<PagesWritten> {
        ensure!(self.exists(), "this room has no vault");
        let labels = Labels::of(language);
        let ranges: Vec<&SourceRange> =
            project.calls.iter().flat_map(|call| &call.ranges).collect();
        let mut files: BTreeMap<&str, Vec<&SourceRange>> = BTreeMap::new();
        for range in &ranges {
            files.entry(&range.file).or_default().push(range);
        }
        let skipped: BTreeMap<&str, String> = project
            .skipped
            .iter()
            .map(|skipped| (skipped.file.as_str(), skipped.reason.to_string()))
            .collect();
        let tracked: BTreeSet<&str> = files.keys().chain(skipped.keys()).copied().collect();
        let names = page_names(&tracked);
        // A file that is never explained gets no link, since it will have no page.
        let links: BTreeMap<&str, &str> = files
            .keys()
            .map(|file| (*file, names[*file].as_str()))
            .collect();
        let answered = log.answered();

        // The claims the pages cite, checked once for all of them; the verdicts are remembered,
        // so writing the same pages again after a reopen reads no source twice. Before the lock:
        // checking takes it.
        let stored = self.claims()?;
        let stale: BTreeMap<ClaimKey, ClaimCheck> = stored
            .claims
            .iter()
            .zip(self.check_claims(&stored.claims))
            .filter(|(_, check)| !check.is_current())
            .map(|(claim, check)| (claims::claim_key(&claim.text, &claim.evidence), check))
            .collect();

        let _lock = self.lock()?;
        let mut out = PagesWritten::default();
        let mut ours = Vec::new();
        for (file, parts_of_file) in &files {
            let mut calls = Vec::new();
            let mut partly = false;
            for range in parts_of_file {
                match answered.get(&key(range)) {
                    Some(call) if calls.contains(call) => {}
                    Some(call) => calls.push(*call),
                    None => partly = true,
                }
            }
            let notes: Vec<Part> = calls
                .iter()
                .map(|&call| &log.entries()[call])
                .flat_map(|entry| {
                    let of_file = || entry.ranges.iter().filter(|range| range.file == *file);
                    let first = of_file().map(|range| range.first).min().unwrap_or(1);
                    let last = of_file().map(|range| range.last).max().unwrap_or(first);
                    let notes = entry.reply.iter().flatten();
                    notes
                        .filter(|note| note.file == *file)
                        .map(move |note| Part { first, last, note })
                })
                .collect();
            if notes.is_empty() {
                continue;
            }
            let body = file_page(file, &notes, partly, &links, &stale, labels);
            let path = format!("{}.md", names[*file]);
            self.put_page(path, &body, &mut out, &mut ours)?;
        }

        let mut list = format!("# {}\n\n", labels.all_files);
        let mut explained = 0;
        for file in &tracked {
            let name = &names[*file];
            if self.has_page(name) {
                explained += 1;
                let _ = writeln!(list, "- [[{name}|{}]]", unbracketed(file));
            } else if let Some(reason) = skipped.get(file) {
                let _ = writeln!(list, "- `{file}`: {}: {reason}", labels.left_out);
            } else {
                let _ = writeln!(list, "- `{file}`: {}", labels.not_yet);
            }
        }
        let all_files = format!("{WIKI_FOLDER}/All files.md");
        self.put_page(all_files, &list, &mut out, &mut ours)?;
        let home = format!(
            "# Wiki\n\n- [[{WIKI_FOLDER}/All files|{}]]: {explained} / {}\n",
            labels.all_files,
            tracked.len()
        );
        self.put_page(format!("{WIKI_FOLDER}/Home.md"), &home, &mut out, &mut ours)?;
        // All of them, not only the changed ones: a stopped build may have left some uncommitted.
        for pages in ours.chunks(COMMITTED_AT_ONCE) {
            let pages: Vec<&str> = pages.iter().map(String::as_str).collect();
            self.commit_paths(CODE_WRITER, "Write wiki pages", &pages)?;
        }

        let crates = parts::crate_roots(ranges.iter().copied());
        let left_out: BTreeSet<&str> = log
            .entries()
            .iter()
            .flat_map(|entry| &entry.left_out)
            .map(String::as_str)
            .collect();
        let mut by_part: BTreeMap<&str, Vec<&SourceRange>> = BTreeMap::new();
        for &range in &ranges {
            let part = parts::part_of(&range.file, &crates);
            by_part.entry(part).or_default().push(range);
        }
        for (part, ranges) in by_part {
            let done = ranges.iter().all(|range| {
                answered.contains_key(&key(range)) || left_out.contains(range.file.as_str())
            });
            // The oldest reading, so that a change since any of the calls shows.
            let oldest = ranges
                .iter()
                .filter_map(|range| answered.get(&key(range)))
                .map(|&call| &log.entries()[call])
                .min_by_key(|entry| entry.at);
            if done && let Some(entry) = oldest {
                parts::set_written(records, &[part], entry.at, entry.commit.as_deref())?;
                out.parts.push(part.to_owned());
                out.settled.extend(ranges.into_iter().cloned());
            }
        }
        Ok(out)
    }

    /// Writes one page unless a person's text is there. The caller holds the vault lock.
    fn put_page(
        &self,
        path: String,
        body: &str,
        out: &mut PagesWritten,
        ours: &mut Vec<String>,
    ) -> Result<()> {
        let file = self.page_file(&path)?;
        let page = render(body);
        match fs::symlink_metadata(&file) {
            Ok(meta) => {
                if !meta.is_file() {
                    out.kept.push(path);
                    return Ok(());
                }
                let held = fs::read(&file)?;
                if held == page.as_bytes() {
                    ours.push(path);
                    return Ok(());
                }
                let empty = held.iter().all(u8::is_ascii_whitespace);
                if !empty && !is_untouched(&path, &held) {
                    out.kept.push(path);
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        atomic_write(&file, page.as_bytes())?;
        out.pages.push(path.clone());
        ours.push(path);
        Ok(())
    }

    /// Where a page goes, its folders made; none of them may be a link.
    fn page_file(&self, path: &str) -> Result<PathBuf> {
        let (folders, name) = path.rsplit_once('/').context("a page is in a folder")?;
        let mut folder = self.root.clone();
        for part in folders.split('/') {
            folder.push(part);
            match fs::create_dir(&folder) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            ensure!(
                fs::symlink_metadata(&folder)?.is_dir(),
                "invalid vault folder {}",
                folder.display()
            );
        }
        Ok(folder.join(name))
    }

    fn has_page(&self, name: &str) -> bool {
        fs::symlink_metadata(self.root.join(format!("{name}.md")))
            .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    }
}

fn digest(body: &str) -> String {
    hex(&Sha256::digest(body.as_bytes()))
}

fn render(body: &str) -> String {
    format!(
        "---\nwriter: {CODE_WRITER}\ndigest: {}\n---\n{body}",
        digest(body)
    )
}

/// Whether `bytes` at the vault path `path` are a page as code wrote it.
pub(super) fn is_untouched(path: &str, bytes: &[u8]) -> bool {
    let in_wiki = path
        .strip_prefix(WIKI_FOLDER)
        .is_some_and(|rest| rest.starts_with('/'));
    in_wiki
        && std::str::from_utf8(bytes).is_ok_and(|text| {
            let note = Note::parse(text);
            note.writer() == Some(CODE_WRITER)
                && note.field("digest") == Some(digest(&note.body).as_str())
        })
}

/// Where the page of `file` goes below `wiki/files/`, before any numbering.
pub(super) fn page_key(file: &str) -> String {
    let parts: Vec<String> = file
        .split('/')
        .map(|part| {
            let part: String = unbracketed(part)
                .chars()
                .map(|c| if matches!(c, '#' | '^' | '|') { '-' } else { c })
                .collect();
            // Dot folders are hidden from the person, and some are ignored by the vault's git.
            match part.strip_prefix('.') {
                Some(rest) => format!("dot_{rest}"),
                None => part,
            }
        })
        .collect();
    parts.join("/")
}

/// The page of each file, as a vault path without `.md`. Names that would meet are numbered.
fn page_names<'a>(files: &BTreeSet<&'a str>) -> BTreeMap<&'a str, String> {
    let mut taken = BTreeSet::new();
    let mut names = BTreeMap::new();
    for &file in files {
        let base = format!("{WIKI_FOLDER}/files/{}", page_key(file));
        let mut name = base.clone();
        let mut number = 2;
        while !taken.insert(name.to_lowercase()) {
            name = format!("{base} {number}");
            number += 1;
        }
        names.insert(file, name);
    }
    names
}

/// `text` without the brackets that would end a link early.
fn unbracketed(text: &str) -> String {
    text.replace('[', "(").replace(']', ")")
}

/// `text` with its links to files turned into links to their pages.
fn page_links(text: &str, links: &BTreeMap<&str, &str>) -> String {
    map_links(text, |out, link| {
        let (target, label) = link.split_once('|').unwrap_or((link, link));
        match links.get(target.trim()) {
            Some(page) => {
                let _ = write!(out, "[[{page}|{}]]", unbracketed(label));
            }
            None => out.push_str(label),
        }
    })
}

/// The note one call wrote about lines `first` to `last` of a file.
struct Part<'a> {
    first: usize,
    last: usize,
    note: &'a ReplyNote,
}

/// The body of a file's page. A file explained in several calls gets a heading for each part.
/// `stale` holds the check of each stored claim that needs a look, by [`claims::claim_key`].
fn file_page(
    file: &str,
    parts: &[Part],
    partly: bool,
    links: &BTreeMap<&str, &str>,
    stale: &BTreeMap<ClaimKey, ClaimCheck>,
    labels: &Labels,
) -> String {
    let mut body = format!("# {file}\n");
    let claims: Vec<&ReplyClaim> = parts.iter().flat_map(|part| &part.note.claims).collect();
    let cited = |claim: &ReplyClaim| stale.get(&claims::claim_key(&claim.text, &claim.evidence));
    if partly {
        let _ = write!(body, "\n*{}*\n", labels.partly);
    }
    if claims.iter().any(|claim| cited(claim).is_some()) {
        let _ = write!(body, "\n*{}*\n", labels.claims_stale);
    }
    for part in parts {
        if parts.len() > 1 {
            let _ = write!(body, "\n## {} {}-{}\n", labels.lines, part.first, part.last);
        }
        let _ = write!(body, "\n{}\n", page_links(&part.note.text, links));
    }
    if !claims.is_empty() {
        let _ = write!(body, "\n## {}\n\n", labels.claims);
        for claim in claims {
            let places: Vec<String> = claim
                .evidence
                .iter()
                .map(|evidence| format!("`{}:{}`", evidence.file, evidence.line))
                .collect();
            let text = page_links(&claim.text, links);
            let _ = write!(body, "- {text} ({})", places.join(", "));
            match cited(claim) {
                Some(check) => {
                    let _ = writeln!(body, " — *{}*", labels.claim_stale);
                    for one in &check.evidence {
                        if let Verdict::NeedsLook(reason) = &one.verdict {
                            let _ = writeln!(body, "  - {}", reason.explain(&one.evidence));
                        }
                    }
                }
                None => body.push('\n'),
            }
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::vault::{
        NoteActor,
        explain::{self, Call},
        explain_log::EXPLAIN_LOG_FILE,
        explain_reply::Prompt,
        ranges::Split,
    };

    struct Fixture {
        _temp: TempDir,
        vault: Vault,
        plan: Plan,
        log: PathBuf,
        records: PathBuf,
    }

    impl Fixture {
        /// 25 files at the root, so two calls, and an empty vault.
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let workspace = roomia_platform::fs::canonicalize(temp.path())?;
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room)?;
            let vault = Vault::init(&room, &workspace)?;
            let ranges = (0..25)
                .map(|n| SourceRange {
                    file: format!("{n:02}.rs"),
                    first: 1,
                    last: 1,
                    bytes: 10,
                })
                .collect();
            let plan = explain::plan(Split {
                ranges,
                skipped: Vec::new(),
            });
            Ok(Self {
                log: room.join(EXPLAIN_LOG_FILE),
                records: room.join(parts::RECORDS_FILE),
                _temp: temp,
                vault,
                plan,
            })
        }

        /// Records `call` as answered, as a run would.
        fn answer(&self, call: &Call) -> Result<()> {
            let mut log = RunLog::open(&self.log)?;
            let prompt = Prompt {
                text: None,
                ranges: call.ranges.clone(),
                skipped: Vec::new(),
                known: BTreeSet::new(),
            };
            let number = log.start(&prompt, chrono::Utc::now(), None)?;
            let notes = call
                .ranges
                .iter()
                .map(|range| ReplyNote {
                    file: range.file.clone(),
                    text: "Text, see [[00.rs]] and `[[00.rs]]`.".to_owned(),
                    links: vec!["00.rs".to_owned()],
                    claims: Vec::new(),
                })
                .collect();
            log.finish(number, notes)
        }

        fn write(&self) -> Result<PagesWritten> {
            let log = RunLog::open(&self.log)?;
            self.vault
                .write_pages(&self.plan, &log, &self.records, "en")
        }

        fn read(&self, path: &str) -> Result<String> {
            Ok(fs::read_to_string(self.vault.root.join(path))?)
        }

        fn file_pages(&self) -> Result<usize> {
            Ok(fs::read_dir(self.vault.root.join("wiki/files"))?.count())
        }
    }

    #[test]
    fn a_resumed_run_adds_the_missing_pages_and_none_twice() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.answer(&fixture.plan.calls[0])?;
        let first = fixture.write()?;

        assert_eq!(first.parts, Vec::<String>::new());
        assert_eq!(fixture.file_pages()?, 20);
        let list = fixture.read("wiki/All files.md")?;
        assert!(list.contains("- [[wiki/files/00.rs|00.rs]]\n"));
        assert!(list.contains("- `20.rs`: not explained yet\n"));
        assert!(
            fixture
                .read("wiki/files/01.rs.md")?
                .contains("see [[wiki/files/00.rs|00.rs]] and `[[00.rs]]`.")
        );

        let left = RunLog::open(&fixture.log)?.remaining(&fixture.plan);
        assert_eq!(left, fixture.plan.calls[1..]);
        fixture.answer(&left[0])?;
        let second = fixture.write()?;
        assert_eq!(second.parts, [parts::ROOT_PART]);
        assert_eq!(second.settled.len(), 25);
        assert_eq!(fixture.file_pages()?, 25);
        assert!(!fixture.read("wiki/All files.md")?.contains("not explained"));
        assert!(fixture.read("wiki/Home.md")?.contains("[[wiki/All files|"));
        assert!(fixture.records.is_file());

        let head = fixture.vault.head();
        let third = fixture.write()?;
        assert_eq!((third.pages, third.kept), (Vec::new(), Vec::new()));
        assert_eq!(fixture.vault.head(), head);
        let notes = fixture.vault.all_notes(false)?;
        assert!(notes.iter().all(|note| !note.path.starts_with("wiki/")));
        Ok(())
    }

    #[test]
    fn a_hand_note_and_a_hand_edit_are_kept() -> Result<()> {
        let fixture = Fixture::new()?;
        let folder = fixture.vault.root.join("wiki/files");
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("00.rs.md"), "my own words\n")?;
        // What following a link to a missing page leaves behind.
        fs::write(folder.join("01.rs.md"), "")?;
        fixture.answer(&fixture.plan.calls[0])?;

        let first = fixture.write()?;
        assert_eq!(first.kept, ["wiki/files/00.rs.md"]);
        assert_eq!(fixture.read("wiki/files/00.rs.md")?, "my own words\n");
        assert!(fixture.read("wiki/files/01.rs.md")?.contains("Text, see"));

        let edited = fixture.read("wiki/files/02.rs.md")? + "mine\n";
        fs::write(folder.join("02.rs.md"), &edited)?;
        let second = fixture.write()?;
        assert_eq!(second.kept, ["wiki/files/00.rs.md", "wiki/files/02.rs.md"]);
        assert_eq!(fixture.read("wiki/files/02.rs.md")?, edited);
        assert_eq!(fixture.file_pages()?, 20);
        Ok(())
    }

    #[test]
    fn a_page_left_uncommitted_by_a_stopped_build_survives_the_audit() -> Result<()> {
        let fixture = Fixture::new()?;
        let folder = fixture.vault.root.join("wiki/files");
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("00.rs.md"), render("# 00.rs\n"))?;
        {
            let _lock = fixture.vault.lock()?;
            fixture.vault.audit_locked(None, None)?;
        }
        assert_eq!(fixture.read("wiki/files/00.rs.md")?, render("# 00.rs\n"));
        assert_eq!(fs::read_dir(fixture.vault.root.join("user"))?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_stale_claim_marks_only_the_page_that_cites_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = roomia_platform::fs::canonicalize(temp.path())?;
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room)?;
        let vault = Vault::init(&room, &workspace)?;
        for (file, body) in [
            ("a.rs", "fn a() {\n    let x = 1;\n    x + 1\n}\n"),
            ("b.rs", "fn b() {\n    let y = 2;\n    y + 2\n}\n"),
        ] {
            fs::write(workspace.join(file), body)?;
        }
        let range = |file: &str| SourceRange {
            file: file.to_owned(),
            first: 1,
            last: 4,
            bytes: 30,
        };
        let plan = explain::plan(Split {
            ranges: vec![range("a.rs"), range("b.rs")],
            skipped: Vec::new(),
        });
        assert_eq!(plan.calls.len(), 1);

        // What a run leaves behind: each claim quoted, filed, and its note in the run log.
        let mut claims = Vec::new();
        for (file, text) in [("a.rs", "a adds one"), ("b.rs", "b adds two")] {
            let claim = ReplyClaim {
                text: text.to_owned(),
                evidence: vec![vault.quote(file, 2, 3)?],
            };
            vault.file_claim(
                NoteActor::Agent {
                    writer: "codex",
                    job: "j1",
                },
                &claim.text,
                claim.evidence.clone(),
            )?;
            claims.push((file.to_owned(), claim));
        }
        let call = &plan.calls[0];
        let prompt = Prompt {
            text: None,
            ranges: call.ranges.clone(),
            skipped: Vec::new(),
            known: BTreeSet::new(),
        };
        let log_path = room.join(EXPLAIN_LOG_FILE);
        let mut log = RunLog::open(&log_path)?;
        let number = log.start(&prompt, chrono::Utc::now(), None)?;
        let notes = claims
            .into_iter()
            .map(|(file, claim)| ReplyNote {
                file,
                text: "Text.".to_owned(),
                links: Vec::new(),
                claims: vec![claim],
            })
            .collect();
        log.finish(number, notes)?;
        let records = room.join(parts::RECORDS_FILE);

        vault.write_pages(&plan, &log, &records, "en")?;
        let read = |vault: &Vault, name: &str| {
            fs::read_to_string(vault.root().join(format!("wiki/files/{name}.md")))
        };
        let a = read(&vault, "a.rs")?;
        assert!(a.contains("- a adds one (`a.rs:2`)\n"));
        assert!(!a.contains("need a look"));

        // The quoted lines of a.rs change; a reopened vault writes the pages again.
        fs::write(
            workspace.join("a.rs"),
            "fn a() {\n    let x = 9;\n    x + 9\n}\n",
        )?;
        let reopened = Vault::at(&room, &workspace);
        let log = RunLog::open(&log_path)?;
        let second = reopened.write_pages(&plan, &log, &records, "en")?;

        assert_eq!(second.pages, ["wiki/files/a.rs.md"]);
        let a = read(&reopened, "a.rs")?;
        assert!(a.contains("Some claims need a look."));
        assert!(a.contains("- a adds one (`a.rs:2`) — *needs a look*"));
        assert!(a.contains("the quoted lines are no longer in a.rs"));
        let b = read(&reopened, "b.rs")?;
        assert!(b.contains("- b adds two (`b.rs:2`)\n"));
        assert!(!b.contains("need a look"));
        Ok(())
    }

    #[test]
    fn a_file_explained_in_parts_gets_a_heading_for_each() {
        let note = |text: &str| ReplyNote {
            file: "a.rs".into(),
            text: text.into(),
            links: Vec::new(),
            claims: Vec::new(),
        };
        let (one, two) = (note("Opens the file."), note("Closes it."));
        let page = |parts: &[Part]| {
            let (links, stale) = (BTreeMap::new(), BTreeMap::new());
            file_page("a.rs", parts, false, &links, &stale, &ENGLISH)
        };
        let first = |last| Part {
            first: 1,
            last,
            note: &one,
        };
        let second = Part {
            first: 91,
            last: 120,
            note: &two,
        };
        assert_eq!(
            page(&[first(90), second]),
            "# a.rs\n\n## Lines 1-90\n\nOpens the file.\n\n## Lines 91-120\n\nCloses it.\n"
        );
        assert_eq!(page(&[first(90)]), "# a.rs\n\nOpens the file.\n");
    }

    #[test]
    fn page_names_are_safe_to_link_and_never_shared() {
        let files = BTreeSet::from([".github/a.yml", "p/(id).tsx", "p/[id].tsx"]);
        let names: Vec<String> = page_names(&files).into_values().collect();
        assert_eq!(
            names,
            [
                "wiki/files/dot_github/a.yml",
                "wiki/files/p/(id).tsx",
                "wiki/files/p/(id).tsx 2",
            ]
        );
    }
}
