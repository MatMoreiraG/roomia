//! Claims: one stored record per statement about the code, with the lines that prove it.
//!
//! A claim is a TOML file, `vault/claims/<id>.toml`, meant to be read by hand: the statement, who
//! wrote it, and for each piece of evidence the file, commit, enclosing symbol, quoted lines and
//! their SHA-256. The file name is the id. It is not markdown, so nothing that reads notes sees
//! it, and filing one changes no note.
//!
//! [`Vault::check_claims`] compares the evidence with the working tree, uncommitted changes
//! included. No record changes: a claim is current when every quoted excerpt is still there word
//! for word, in the same file (renames followed) and the same symbol, wherever its lines went.
//! Anything else needs a look, with the reason and the original excerpt. A place is never
//! guessed: lines that now sit in another file, in another symbol or in several places need a
//! look even though the text is the same.
//!
//! In a git project the verdicts are remembered in `vault-index.json` while HEAD and the
//! uncommitted changes stay the same, so checking again reads no source file.
//!
//! [`Vault::claims_at`] goes the other way, from a line of a file to the claims that quote it.

use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashMap},
    fmt::{self, Write as _},
    fs, io,
    path::Path,
    rc::Rc,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Local;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    CODE_WRITER, NoteActor, Vault, atomic_write,
    coverage::scan_secrets,
    hex,
    index::{self, CachedVerdict},
    inventory::{self, OutlineEntry},
    slug,
    stale::Project,
    write::{single_line, write_numbered_as},
};
use crate::languages::LanguageSet;

/// The vault folder of the claim records.
pub const CLAIMS_FOLDER: &str = "claims";
/// The most lines one piece of evidence may quote.
pub const EXCERPT_LINES: usize = 60;
/// Files larger than this are not searched for lines that left their own file.
const SEARCHED_BYTES: u64 = 4 << 20;

/// One statement about the code and what it rests on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The record's file name without `.toml`.
    #[serde(skip)]
    pub id: String,
    pub text: String,
    pub writer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// `YYYY-MM-DD`.
    pub created: String,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
}

/// Quoted lines of one file, as they were when the claim was written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// Relative to the workspace.
    pub file: String,
    /// The commit checked out when the lines were quoted; none without git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The lines were not in `revision` yet: they came from uncommitted changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncommitted: bool,
    /// The innermost item holding the lines, such as `Vault::lock`, when the language has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// The first quoted line, 1-based. For the reader: the check goes by the excerpt.
    pub line: usize,
    /// SHA-256 of `excerpt`; tells an edited record from an edited file.
    pub fingerprint: String,
    pub excerpt: String,
}

/// The records of a vault. A file that cannot be read is listed, not skipped in silence.
#[derive(Debug, Default)]
pub struct Claims {
    pub claims: Vec<Claim>,
    /// Record id and why it could not be read.
    pub unreadable: Vec<(String, String)>,
}

/// A line of a workspace file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub file: String,
    /// 1-based.
    pub line: usize,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.file, self.line)
    }
}

/// Whether evidence still holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    /// The lines are unchanged and are here now.
    Current(Place),
    NeedsLook(Reason),
}

/// Why evidence needs a look.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    /// The record's excerpt does not match its own fingerprint.
    RecordEdited,
    /// The file is gone (or unreadable) and its lines were not found elsewhere.
    FileGone,
    /// The file, under its current name, no longer holds the lines.
    Changed { file: String },
    /// The lines left their file and are now, once, in another one.
    Moved(Place),
    /// The lines are now in another item, or in none (`now`).
    OtherSymbol { now: Option<String>, place: Place },
    /// The lines are there several times and nothing tells which ones were meant.
    Ambiguous { file: String, places: usize },
    /// The file does not parse, so the symbol cannot be confirmed.
    Unparsed { file: String },
}

impl Reason {
    /// The reason in words, for the evidence it is about.
    pub fn explain(&self, evidence: &Evidence) -> String {
        match self {
            Self::RecordEdited => {
                "the record was edited: its excerpt no longer matches its fingerprint".to_owned()
            }
            Self::FileGone => format!("{} is gone", evidence.file),
            Self::Changed { file } => format!("the quoted lines are no longer in {file}"),
            Self::Moved(place) => format!("the quoted lines are now at {place}"),
            Self::OtherSymbol { now, place } => {
                let was = evidence.symbol.as_deref().unwrap_or_default();
                match now {
                    Some(now) => {
                        format!("the quoted lines are now in `{now}`, not `{was}` ({place})")
                    }
                    None => format!("the quoted lines are no longer in `{was}` ({place})"),
                }
            }
            Self::Ambiguous { file, places } => {
                format!("{file} now holds the quoted lines {places} times")
            }
            Self::Unparsed { file } => {
                format!("{file} does not parse, so the place cannot be confirmed")
            }
        }
    }
}

/// One piece of evidence, as stored, and whether it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceCheck {
    pub evidence: Evidence,
    pub verdict: Verdict,
}

impl EvidenceCheck {
    /// Where the quoted lines are now, when the check found them. A place found for lines that
    /// need a look (moved, or in another symbol) counts too.
    pub fn place(&self) -> Option<&Place> {
        match &self.verdict {
            Verdict::Current(place)
            | Verdict::NeedsLook(Reason::Moved(place) | Reason::OtherSymbol { place, .. }) => {
                Some(place)
            }
            Verdict::NeedsLook(_) => None,
        }
    }

    /// Whether line `line` (1-based) of `file` is one of the quoted lines, where they are now.
    pub fn covers(&self, file: &str, line: usize) -> bool {
        self.place().is_some_and(|place| {
            let end = place.line + self.evidence.excerpt.lines().count();
            place.file == file && (place.line..end).contains(&line)
        })
    }

    /// `current: src/a.rs:12`, or `needs a look: REASON` followed by the original excerpt.
    pub fn describe(&self) -> String {
        let evidence = &self.evidence;
        let reason = match &self.verdict {
            Verdict::Current(place) => return format!("current: {place}"),
            Verdict::NeedsLook(reason) => reason.explain(evidence),
        };
        let mut out = format!("needs a look: {reason}\n");
        let _ = write!(out, "quoted from {}:{}", evidence.file, evidence.line);
        if let Some(revision) = &evidence.revision {
            let short: String = revision.chars().take(10).collect();
            let _ = write!(out, " at {short}");
            if evidence.uncommitted {
                out.push_str(" plus uncommitted changes");
            }
        }
        out.push(':');
        for line in evidence.excerpt.lines() {
            out.push_str("\n    ");
            out.push_str(line);
        }
        out
    }
}

/// A claim's evidence, checked against the working tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimCheck {
    pub id: String,
    pub evidence: Vec<EvidenceCheck>,
}

impl ClaimCheck {
    /// Every piece of evidence holds. A claim without evidence is never current.
    pub fn is_current(&self) -> bool {
        !self.evidence.is_empty()
            && self
                .evidence
                .iter()
                .all(|check| matches!(check.verdict, Verdict::Current(_)))
    }

    pub fn label(&self) -> &'static str {
        if self.is_current() {
            "current"
        } else {
            "needs a look"
        }
    }
}

/// The claims that quote one line, each with its check.
#[derive(Debug, Default)]
pub struct ClaimsAt {
    pub claims: Vec<(Claim, ClaimCheck)>,
    /// Records that could not be read, so nothing is known about their lines.
    pub unreadable: Vec<(String, String)>,
}

/// The claims that stopped being current, by id, each with its check.
#[derive(Debug, Default)]
pub struct StaleClaims {
    pub claims: Vec<(Claim, ClaimCheck)>,
    /// Records that could not be read, so nothing is known about whether they hold.
    pub unreadable: Vec<(String, String)>,
}

impl Vault {
    /// The claims that need a look in the working tree as it is now, for after a landing and for
    /// when the room is opened. A claim stays listed until its evidence holds again, so a change
    /// made while nothing was running is listed too. No model is called and the wiki setting does
    /// not matter. Takes the vault lock: do not call it while holding it.
    pub fn stale_claims(&self) -> Result<StaleClaims> {
        let stored = self.claims()?;
        let checks = self.check_claims(&stored.claims);
        let claims = stored
            .claims
            .into_iter()
            .zip(checks)
            .filter(|(_, check)| !check.is_current())
            .collect();
        Ok(StaleClaims {
            claims,
            unreadable: stored.unreadable,
        })
    }

    /// Quotes lines `first` to `last` (1-based, inclusive) of a workspace file as evidence.
    ///
    /// Refused when the check could not find them again for certain (the same lines appear twice
    /// in the same symbol) and when they seem to hold a secret, since the record keeps them.
    pub fn quote(&self, file: &str, first: usize, last: usize) -> Result<Evidence> {
        let rel = index::normalize(file.trim())
            .filter(|path| !path.is_empty())
            .with_context(|| format!("{file} is not a path inside the workspace"))?;
        let mut checker = Checker::open(self);
        let source = checker
            .source(&rel)
            .with_context(|| format!("could not read {rel}"))?;
        let mut evidence = Self::source_quote(&source, &checker.langs, first, last)?;
        let revision = checker.project.head().map(str::to_owned);
        let committed = revision
            .as_deref()
            .and_then(|head| checker.project.blob(head, &rel))
            .map(|old| String::from_utf8_lossy(&old).into_owned())
            .unwrap_or_default();
        evidence.uncommitted =
            revision.is_some() && occurrences(&committed, &evidence.excerpt).is_empty();
        evidence.revision = revision;
        Ok(evidence)
    }

    fn source_quote(
        source: &Source,
        langs: &LanguageSet,
        first: usize,
        last: usize,
    ) -> Result<Evidence> {
        let rel = &source.path;
        let lines: Vec<&str> = source.text.lines().collect();
        ensure!(
            first >= 1 && first <= last && last <= lines.len(),
            "{rel} has {} lines: cannot quote {first} to {last}",
            lines.len()
        );
        let (mut first, mut last) = (first, last);
        while first < last && lines[first - 1].trim().is_empty() {
            first += 1;
        }
        while first < last && lines[last - 1].trim().is_empty() {
            last -= 1;
        }
        let quoted = &lines[first - 1..last];
        ensure!(
            quoted.len() <= EXCERPT_LINES,
            "evidence quotes at most {EXCERPT_LINES} lines"
        );
        let excerpt = quoted.join("\n");
        ensure!(
            excerpt.contains(char::is_alphanumeric),
            "lines {first} to {last} of {rel} have no words to recognise them by"
        );
        ensure!(
            scan_secrets(&excerpt).is_empty(),
            "lines {first} to {last} of {rel} seem to hold a secret"
        );
        let symbol = source
            .outline(langs)
            .and_then(|outline| enclosing(outline, first, quoted.len()))
            .map(str::to_owned);
        match locate(source, langs, &excerpt, symbol.as_deref()) {
            Located::At(line) if line == first => {}
            Located::Unsure(Reason::Ambiguous { places, .. }) => {
                bail!("{rel} holds these lines {places} times: quote more lines around them")
            }
            _ => bail!("could not find lines {first} to {last} of {rel} again"),
        }
        Ok(Evidence {
            file: rel.clone(),
            revision: None,
            uncommitted: false,
            symbol,
            line: first,
            fingerprint: fingerprint(&excerpt),
            excerpt,
        })
    }

    /// Locate the sealed lines before quoting the landed file. A shared checkout has
    /// no seal and lands directly in the working tree.
    fn landed_quote(&self, fact: &super::explain_reply::JobFact) -> Result<Evidence> {
        let mut checker = Checker::open(self);
        let original = if let Some(head) = &fact.revision {
            let bytes = checker
                .project
                .blob(head, &fact.file)
                .context("file not tracked at job commit")?;
            let source = Source {
                path: fact.file.clone(),
                text: String::from_utf8(bytes)?,
                outline: OnceCell::new(),
            };
            let mut evidence = Self::source_quote(&source, &checker.langs, fact.first, fact.last)?;
            evidence.revision = Some(head.clone());
            Some(evidence)
        } else {
            None
        };
        let file = original
            .as_ref()
            .map_or_else(|| fact.file.clone(), |old| checker.follow(old));
        ensure!(
            super::output(super::project_git(self.workspace()).args([
                "--literal-pathspecs",
                "ls-files",
                "--error-unmatch",
                "--",
                &file
            ]))
            .is_some(),
            "file not tracked after landing"
        );
        let text = super::ranges::read(self.workspace(), &file)
            .map_err(|reason| anyhow::anyhow!("cannot read workspace file: {reason:?}"))?;
        let Some(old) = original else {
            return self.quote(&file, fact.first, fact.last);
        };
        let source = Source {
            path: file.clone(),
            text,
            outline: OnceCell::new(),
        };
        let Located::At(line) =
            locate(&source, &checker.langs, &old.excerpt, old.symbol.as_deref())
        else {
            bail!("job lines changed or ambiguous after landing");
        };
        let fresh = self.quote(&file, line, line + old.excerpt.lines().count() - 1)?;
        ensure!(
            fresh.excerpt == old.excerpt && !fresh.uncommitted,
            "job lines missing from landed commit"
        );
        Ok(fresh)
    }

    pub(crate) fn file_job_fact(
        &self,
        actor: NoteActor<'_>,
        fact: &super::explain_reply::JobFact,
    ) -> Result<()> {
        let evidence = self.landed_quote(fact)?;
        self.store_claim(actor, &fact.text, vec![evidence], true)?;
        Ok(())
    }

    /// Files a claim under a slug of its text and commits only that record.
    pub fn file_claim(
        &self,
        actor: NoteActor<'_>,
        text: &str,
        evidence: Vec<Evidence>,
    ) -> Result<Claim> {
        self.store_claim(actor, text, evidence, false)
    }

    fn store_claim(
        &self,
        actor: NoteActor<'_>,
        text: &str,
        evidence: Vec<Evidence>,
        deduplicate: bool,
    ) -> Result<Claim> {
        ensure!(self.exists(), "this room has no vault");
        let text = single_line(text);
        ensure!(!text.is_empty(), "the claim is empty");
        ensure!(!evidence.is_empty(), "a claim needs evidence");
        ensure!(
            scan_secrets(&text).is_empty(),
            "the claim seems to hold a secret"
        );
        let mut claim = Claim {
            id: String::new(),
            text,
            writer: actor.writer().to_owned(),
            job: actor.job().map(str::to_owned),
            created: Local::now().format("%Y-%m-%d").to_string(),
            evidence,
        };
        let bytes = toml::to_string(&claim)?;

        let _lock = self.lock()?;
        if deduplicate {
            let key = claim_key(&claim.text, &claim.evidence);
            if let Some(existing) = self
                .read_claims()?
                .claims
                .into_iter()
                .find(|other| claim_key(&other.text, &other.evidence) == key)
            {
                return Ok(existing);
            }
        }
        let folder = self.root.join(CLAIMS_FOLDER);
        fs::create_dir_all(&folder)?;
        ensure!(
            fs::symlink_metadata(&folder)?.is_dir(),
            "invalid vault folder {}",
            folder.display()
        );
        let name = write_numbered_as(&folder, &slug(&claim.text), "toml", bytes.as_bytes())?;
        let path = format!("{CLAIMS_FOLDER}/{name}");
        if let Err(error) = self.commit_paths(actor.writer(), "File a claim", &[&path]) {
            self.remove_uncommitted_note(&path);
            return Err(error);
        }
        claim.id = name.trim_end_matches(".toml").to_owned();
        Ok(claim)
    }

    /// Rewrites one claim in place and commits only its record, so the vault's git keeps the
    /// version it replaces. `text` and `evidence` replace what is stored; `None` keeps it. To say
    /// a claim is still true, pass fresh [`Vault::quote`] evidence and no text.
    ///
    /// The id and the date stay. The writer and job become the actor's only when the text
    /// changes. Refused, with the record as it was, when new evidence does not hold in the working
    /// tree. A record edited by hand is committed as it is before being replaced. Takes the vault
    /// lock: do not call it while holding it.
    pub fn refresh_claim(
        &self,
        actor: NoteActor<'_>,
        id: &str,
        text: Option<&str>,
        evidence: Option<Vec<Evidence>>,
    ) -> Result<Claim> {
        ensure!(self.exists(), "this room has no vault");
        ensure!(
            !id.is_empty() && !id.starts_with('.') && !id.contains(['/', '\\']),
            "{id:?} is not a claim id"
        );
        ensure!(
            text.is_some() || evidence.is_some(),
            "nothing to refresh: give a text or evidence"
        );
        let text = text.map(single_line);
        if let Some(text) = &text {
            ensure!(!text.is_empty(), "the claim is empty");
            ensure!(
                scan_secrets(text).is_empty(),
                "the claim seems to hold a secret"
            );
        }
        if let Some(evidence) = &evidence {
            ensure!(!evidence.is_empty(), "a claim needs evidence");
            let mut checker = Checker::open(self);
            for one in evidence {
                ensure!(
                    index::normalize(&one.file).as_deref() == Some(one.file.as_str()),
                    "{} is not a path inside the workspace",
                    one.file
                );
                ensure!(
                    scan_secrets(&one.excerpt).is_empty(),
                    "the evidence from {} seems to hold a secret",
                    one.file
                );
                ensure!(
                    matches!(checker.check(one), Verdict::Current(_)),
                    "the evidence from {} does not hold: quote it again",
                    one.file
                );
            }
        }

        let _lock = self.lock()?;
        let folder = self.root.join(CLAIMS_FOLDER);
        let path = format!("{CLAIMS_FOLDER}/{id}.toml");
        let file = self.root.join(&path);
        ensure!(
            fs::symlink_metadata(&folder).is_ok_and(|found| found.is_dir())
                && fs::symlink_metadata(&file).is_ok_and(|found| found.is_file()),
            "there is no claim {id}"
        );
        let old = fs::read(&file)?;
        let mut claim =
            read_claim(&file, id).with_context(|| format!("could not read claim {id}"))?;
        if let Some(text) = text.filter(|text| *text != claim.text) {
            claim.text = text;
            actor.writer().clone_into(&mut claim.writer);
            claim.job = actor.job().map(str::to_owned);
        }
        if let Some(evidence) = evidence {
            claim.evidence = evidence;
        }
        let bytes = toml::to_string(&claim)?;

        // The replaced version has to be in history before it is overwritten.
        self.commit_paths(CODE_WRITER, "Keep a claim before refreshing it", &[&path])?;
        atomic_write(&file, bytes.as_bytes())?;
        if let Err(error) = self.commit_paths(actor.writer(), "Refresh a claim", &[&path]) {
            atomic_write(&file, &old)
                .with_context(|| format!("could not restore claim {id} after: {error:#}"))?;
            let _ = self.git(&["reset", "--quiet", "HEAD", "--", &path]);
            return Err(error);
        }
        Ok(claim)
    }

    /// Every stored claim, by id.
    pub fn claims(&self) -> Result<Claims> {
        if !self.exists() {
            return Ok(Claims::default());
        }
        let _lock = self.lock_shared()?;
        self.read_claims()
    }

    fn read_claims(&self) -> Result<Claims> {
        let mut found = Claims::default();
        let entries = match fs::read_dir(self.root.join(CLAIMS_FOLDER)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".toml") else {
                continue;
            };
            match read_claim(&entry.path(), id) {
                Ok(claim) => found.claims.push(claim),
                Err(error) => found.unreadable.push((id.to_owned(), format!("{error:#}"))),
            }
        }
        found.claims.sort_by(|a, b| a.id.cmp(&b.id));
        found.unreadable.sort();
        Ok(found)
    }

    /// Checks claims against the working tree as it is now. No record changes; verdicts are
    /// remembered while the project stays the same. Takes the vault lock: do not call it while
    /// holding it.
    pub fn check_claims(&self, claims: &[Claim]) -> Vec<ClaimCheck> {
        if claims.is_empty() {
            return Vec::new();
        }
        let mut checker = Checker::open(self);
        let generation = checker.generation();
        let mut known = generation
            .as_deref()
            .map(|key| self.cached_verdicts(key))
            .unwrap_or_default();
        let mut fresh = BTreeMap::new();
        let mut verdict_of = |evidence: &Evidence| {
            if generation.is_none() {
                return checker.check(evidence);
            }
            let key = evidence_key(evidence);
            // Git does not report ignored files or the inside of a submodule.
            let stamp = checker.stamp(&evidence.file);
            if let Some(cached) = known.get(&key).filter(|cached| cached.stamp == stamp) {
                return cached.verdict.clone();
            }
            let verdict = checker.check(evidence);
            let cached = CachedVerdict {
                stamp,
                verdict: verdict.clone(),
            };
            known.insert(key.clone(), cached.clone());
            fresh.insert(key, cached);
            verdict
        };
        let checks = claims
            .iter()
            .map(|claim| ClaimCheck {
                id: claim.id.clone(),
                evidence: claim
                    .evidence
                    .iter()
                    .map(|evidence| EvidenceCheck {
                        evidence: evidence.clone(),
                        verdict: verdict_of(evidence),
                    })
                    .collect(),
            })
            .collect();
        if let Some(key) = generation
            && !fresh.is_empty()
        {
            self.remember_verdicts(key, fresh);
        }
        checks
    }

    /// The claims quoting line `line` (1-based) of the workspace file `file`, wherever their
    /// lines have gone since they were written. Lines that are no longer found anywhere for
    /// certain belong to no line, so their claims are not returned.
    pub fn claims_at(&self, file: &str, line: usize) -> Result<ClaimsAt> {
        let rel = index::normalize(file.trim())
            .filter(|path| !path.is_empty())
            .with_context(|| format!("{file} is not a path inside the workspace"))?;
        let stored = self.claims()?;
        let checks = self.check_claims(&stored.claims);
        let claims = stored
            .claims
            .into_iter()
            .zip(checks)
            .filter(|(_, check)| check.evidence.iter().any(|one| one.covers(&rel, line)))
            .collect();
        Ok(ClaimsAt {
            claims,
            unreadable: stored.unreadable,
        })
    }

    fn cached_verdicts(&self, key: &str) -> BTreeMap<String, CachedVerdict> {
        if !self.exists() {
            return BTreeMap::new();
        }
        let Ok(_lock) = self.lock_shared() else {
            return BTreeMap::new();
        };
        let cache = self.load_index().claims;
        if cache.key.as_deref() == Some(key) {
            cache.verdicts
        } else {
            BTreeMap::new()
        }
    }

    fn remember_verdicts(&self, key: String, fresh: BTreeMap<String, CachedVerdict>) {
        if !self.exists() {
            return;
        }
        let Ok(_lock) = self.lock() else {
            return;
        };
        let mut index = self.load_index();
        if index.claims.key.as_deref() != Some(key.as_str()) {
            index.claims.verdicts.clear();
            index.claims.key = Some(key);
        }
        index.claims.verdicts.extend(fresh);
        // Only a cache: a room that cannot be written means checking again next time.
        let _ = self.save_index(&index);
    }
}

/// What a verdict depends on in a record.
fn evidence_key(evidence: &Evidence) -> String {
    digest([
        evidence.file.as_str(),
        evidence.revision.as_deref().unwrap_or_default(),
        evidence.symbol.as_deref().unwrap_or_default(),
        &evidence.fingerprint,
        &evidence.excerpt,
    ])
}

fn digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex(&hasher.finalize())
}

/// What makes two records the same claim: its words and its quoted lines, wherever in the
/// files those are now.
pub(crate) type ClaimKey = (String, Vec<(String, String)>);

/// The [`ClaimKey`] of a statement `text` resting on `evidence`.
pub(crate) fn claim_key(text: &str, evidence: &[Evidence]) -> ClaimKey {
    let quoted = evidence
        .iter()
        .map(|evidence| (evidence.file.clone(), evidence.excerpt.clone()))
        .collect();
    (single_line(text), quoted)
}

fn read_claim(path: &Path, id: &str) -> Result<Claim> {
    let mut claim: Claim = toml::from_str(&fs::read_to_string(path)?)?;
    id.clone_into(&mut claim.id);
    ensure!(!claim.evidence.is_empty(), "the claim has no evidence");
    for evidence in &claim.evidence {
        ensure!(
            index::normalize(&evidence.file).as_deref() == Some(evidence.file.as_str()),
            "{} is not a path inside the workspace",
            evidence.file
        );
    }
    Ok(claim)
}

fn fingerprint(excerpt: &str) -> String {
    hex(&Sha256::digest(excerpt.as_bytes()))
}

/// A workspace file read once per check.
struct Source {
    path: String,
    text: String,
    /// The file's items, read when first asked for; `None` inside when it does not parse.
    outline: OnceCell<Option<Vec<OutlineEntry>>>,
}

impl Source {
    fn outline(&self, langs: &LanguageSet) -> Option<&[OutlineEntry]> {
        self.outline
            .get_or_init(|| {
                let found = inventory::preview(&self.path, &self.text, langs);
                (!found.syn_failed).then_some(found.outline)
            })
            .as_deref()
    }
}

/// The lines (1-based) where `excerpt` starts in `text`, compared whole line by whole line.
fn occurrences(text: &str, excerpt: &str) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let wanted: Vec<&str> = excerpt.lines().collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    lines
        .windows(wanted.len())
        .enumerate()
        .filter(|(_, window)| *window == wanted.as_slice())
        .map(|(start, _)| start + 1)
        .collect()
}

/// The innermost item covering `count` lines from `line`.
fn enclosing(outline: &[OutlineEntry], line: usize, count: usize) -> Option<&str> {
    let last = line + count.max(1) - 1;
    outline
        .iter()
        .filter(|item| item.start_line <= line && last <= item.end_line)
        .min_by_key(|item| item.end_line - item.start_line)
        .map(|item| item.name.as_str())
}

enum Located {
    At(usize),
    /// The file does not hold the lines.
    Missing,
    Unsure(Reason),
}

/// Finds `excerpt` in `source`. Copies elsewhere in the file do not matter while exactly one is
/// inside `symbol`; without a symbol the excerpt must be there exactly once.
fn locate(source: &Source, langs: &LanguageSet, excerpt: &str, symbol: Option<&str>) -> Located {
    let mut hits = occurrences(&source.text, excerpt);
    let Some(&line) = hits.first() else {
        return Located::Missing;
    };
    let file = source.path.clone();
    if let Some(symbol) = symbol {
        let Some(outline) = source.outline(langs) else {
            return Located::Unsure(Reason::Unparsed { file });
        };
        let count = excerpt.lines().count();
        hits.retain(|hit| enclosing(outline, *hit, count) == Some(symbol));
        if hits.is_empty() {
            return Located::Unsure(Reason::OtherSymbol {
                now: enclosing(outline, line, count).map(str::to_owned),
                place: Place { file, line },
            });
        }
    }
    match hits.as_slice() {
        [line] => Located::At(*line),
        _ => Located::Unsure(Reason::Ambiguous {
            file,
            places: hits.len(),
        }),
    }
}

#[cfg(test)]
thread_local! {
    /// Source files read by a [`Checker`] on this thread, for the cache tests.
    static SOURCE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The project while a batch of evidence is checked; files, renames and changed paths are read
/// once.
struct Checker<'a> {
    workspace: &'a Path,
    project: Project,
    langs: LanguageSet,
    sources: HashMap<String, Option<Rc<Source>>>,
    /// Old path to new, by the evidence's revision.
    renames: HashMap<String, BTreeMap<String, String>>,
    /// Files that may have received moved lines, by the evidence's revision.
    candidates: HashMap<Option<String>, Rc<Vec<String>>>,
}

impl<'a> Checker<'a> {
    fn open(vault: &'a Vault) -> Self {
        Self {
            workspace: &vault.workspace,
            project: Project::open(&vault.workspace),
            langs: LanguageSet::load(vault.root.parent()),
            sources: HashMap::new(),
            renames: HashMap::new(),
            candidates: HashMap::new(),
        }
    }

    /// What remembered verdicts are valid for: the project as git sees it, this roomia and its
    /// languages. `None` without git.
    fn generation(&self) -> Option<String> {
        let state = self.project.cache_key()?;
        Some(digest([
            state.as_str(),
            env!("CARGO_PKG_VERSION"),
            &format!("{:?}", self.langs.specs()),
            &self.workspace.to_string_lossy(),
        ]))
    }

    /// Size and modification time of a workspace file, empty when it is not there.
    fn stamp(&self, rel: &str) -> String {
        fs::metadata(self.workspace.join(rel)).map_or_else(
            |_| String::new(),
            |metadata| {
                let (seconds, nanos) = roomia_platform::fs::modified_time(&metadata);
                format!("{}:{seconds}:{nanos}", metadata.len())
            },
        )
    }

    fn check(&mut self, evidence: &Evidence) -> Verdict {
        if fingerprint(&evidence.excerpt) != evidence.fingerprint {
            return Verdict::NeedsLook(Reason::RecordEdited);
        }
        let mut file = self.follow(evidence);
        let mut source = self.source(&file);
        if source.is_none()
            && let Some(renamed) = self.renamed_by_hand(&file)
        {
            source = self.source(&renamed);
            file = renamed;
        }
        if let Some(source) = &source {
            let symbol = evidence.symbol.as_deref();
            match locate(source, &self.langs, &evidence.excerpt, symbol) {
                Located::At(line) => return Verdict::Current(Place { file, line }),
                Located::Unsure(reason) => return Verdict::NeedsLook(reason),
                Located::Missing => {}
            }
        }
        Verdict::NeedsLook(match self.elsewhere(evidence, &file) {
            Some(place) => Reason::Moved(place),
            None if source.is_some() => Reason::Changed { file },
            None => Reason::FileGone,
        })
    }

    /// The evidence's file after the renames git sees since its revision. A revision that is
    /// gone (rewritten history) leaves the path as it was.
    fn follow(&mut self, evidence: &Evidence) -> String {
        let Some(revision) = &evidence.revision else {
            return evidence.file.clone();
        };
        self.renames
            .entry(revision.clone())
            .or_insert_with(|| {
                self.project
                    .resolve(revision)
                    .map(|base| self.project.renames(&base))
                    .unwrap_or_default()
            })
            .get(&evidence.file)
            .unwrap_or(&evidence.file)
            .clone()
    }

    /// The untracked file a missing `file` was renamed to without telling git: the only one with
    /// exactly the content `file` has at HEAD.
    fn renamed_by_hand(&mut self, file: &str) -> Option<String> {
        let old = self.project.blob(self.project.head()?, file)?;
        let old = String::from_utf8_lossy(&old);
        let mut same = None;
        for path in self.candidates(None).iter() {
            if self
                .searched(path)
                .is_some_and(|source| source.text.lines().eq(old.lines()))
            {
                if same.is_some() {
                    return None;
                }
                same = Some(path.clone());
            }
        }
        same
    }

    /// Where the lines are when exactly one other changed or new file holds them, once.
    fn elsewhere(&mut self, evidence: &Evidence, current: &str) -> Option<Place> {
        let mut found = None;
        for path in self.candidates(evidence.revision.as_deref()).iter() {
            if path == current {
                continue;
            }
            let Some(source) = self.searched(path) else {
                continue;
            };
            for line in occurrences(&source.text, &evidence.excerpt) {
                if found.is_some() {
                    return None;
                }
                found = Some(Place {
                    file: path.clone(),
                    line,
                });
            }
        }
        found
    }

    /// Files changed since `revision` (none given: only new files git does not track).
    fn candidates(&mut self, revision: Option<&str>) -> Rc<Vec<String>> {
        let key = revision.map(str::to_owned);
        if let Some(known) = self.candidates.get(&key) {
            return Rc::clone(known);
        }
        let mut files = self.project.untracked();
        if let Some(base) = revision.and_then(|revision| self.project.resolve(revision)) {
            files.extend(self.project.changed_since(&base));
        }
        let files = Rc::new(files);
        self.candidates.insert(key, Rc::clone(&files));
        files
    }

    /// [`Self::source`], leaving out files too large to search.
    fn searched(&mut self, rel: &str) -> Option<Rc<Source>> {
        let size = fs::metadata(self.workspace.join(rel)).ok()?.len();
        if size > SEARCHED_BYTES {
            return None;
        }
        self.source(rel)
    }

    fn source(&mut self, rel: &str) -> Option<Rc<Source>> {
        if let Some(known) = self.sources.get(rel) {
            return known.clone();
        }
        #[cfg(test)]
        SOURCE_READS.with(|reads| reads.set(reads.get() + 1));
        let source = fs::read(self.workspace.join(rel)).ok().map(|bytes| {
            Rc::new(Source {
                path: rel.to_owned(),
                text: String::from_utf8_lossy(&bytes).into_owned(),
                outline: OnceCell::new(),
            })
        });
        self.sources.insert(rel.to_owned(), source.clone());
        source
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod refresh_tests {
    use super::super::output;
    use super::*;

    const SOURCE: &str = "pub fn lock() -> u32 {\n    let first = 1;\n    first + 1\n}\n";

    /// A project without git, a vault and two filed claims about `src/lock.rs`.
    fn fixture() -> (tempfile::TempDir, Vault, Claim, Claim) {
        let dir = tempfile::tempdir().expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room");
        fs::create_dir_all(workspace.join("src")).expect("src");
        fs::write(workspace.join("src/lock.rs"), SOURCE).expect("source");
        let vault = Vault::init(&room, &workspace).expect("vault init");
        let file = |text| {
            let evidence = vault.quote("src/lock.rs", 2, 3).expect("quote");
            let actor = NoteActor::Agent {
                writer: "codex",
                job: "a1",
            };
            vault
                .file_claim(actor, text, vec![evidence])
                .expect("claim")
        };
        let (target, other) = (file("The lock adds one"), file("The lock starts at one"));
        (dir, vault, target, other)
    }

    fn record(vault: &Vault, claim: &Claim) -> String {
        fs::read_to_string(vault.root.join(format!("claims/{}.toml", claim.id))).expect("record")
    }

    fn committed(vault: &Vault, revision: &str, claim: &Claim) -> String {
        let spec = format!("{revision}:claims/{}.toml", claim.id);
        let found = output(vault.vault_git().args(["show", &spec])).expect("committed record");
        String::from_utf8(found).expect("UTF-8")
    }

    #[test]
    fn new_text_changes_only_the_target_and_history_keeps_the_old_one() {
        let (_dir, vault, target, other) = fixture();
        let (before, untouched) = (record(&vault, &target), record(&vault, &other));

        let new = vault
            .refresh_claim(NoteActor::User, &target.id, Some("It returns two"), None)
            .expect("refresh");

        assert_eq!((&new.id, new.text.as_str()), (&target.id, "It returns two"));
        assert_eq!((new.writer.as_str(), new.job.as_deref()), ("user", None));
        assert_eq!(new.evidence, target.evidence);
        assert_eq!(record(&vault, &other), untouched);
        assert_eq!(committed(&vault, "HEAD", &target), record(&vault, &target));
        assert_eq!(committed(&vault, "HEAD~1", &target), before);
        assert_eq!(vault.claims().expect("claims").claims.len(), 2);
    }

    #[test]
    fn still_true_quotes_again_and_keeps_the_text_and_a_hand_edit_stays_in_history() {
        let (_dir, vault, target, other) = fixture();
        let untouched = record(&vault, &other);
        let by_hand = format!("# checked by hand\n{}", record(&vault, &target));
        fs::write(
            vault.root.join(format!("claims/{}.toml", target.id)),
            &by_hand,
        )
        .expect("edit");
        let changed = SOURCE.replace("first + 1", "first + 2");
        fs::write(vault.workspace.join("src/lock.rs"), changed).expect("source");
        let quoted = vault.quote("src/lock.rs", 2, 3).expect("quote");

        let new = vault
            .refresh_claim(NoteActor::User, &target.id, None, Some(vec![quoted]))
            .expect("refresh");

        assert_eq!(
            (&new.text, &new.writer, &new.job, &new.created),
            (&target.text, &target.writer, &target.job, &target.created)
        );
        assert!(vault.check_claims(std::slice::from_ref(&new))[0].is_current());
        assert_eq!(record(&vault, &other), untouched);
        assert_eq!(committed(&vault, "HEAD~1", &target), by_hand);
    }

    #[test]
    fn a_refused_or_failed_refresh_leaves_the_record_as_it_was() {
        let (_dir, vault, target, _) = fixture();
        let before = record(&vault, &target);
        let mut wrong = target.evidence.clone();
        wrong[0].excerpt = "    gone".into();
        wrong[0].fingerprint = fingerprint("    gone");

        for (id, text, evidence) in [
            (target.id.as_str(), None, None),
            (target.id.as_str(), Some(" "), None),
            (target.id.as_str(), None, Some(Vec::new())),
            (target.id.as_str(), None, Some(wrong)),
            ("missing", Some("New"), None),
            ("../claims", Some("New"), None),
        ] {
            let refused = vault.refresh_claim(NoteActor::User, id, text, evidence);
            assert!(refused.is_err(), "{id} {text:?}");
        }
        // Git refuses an empty author, so this fails after the record was written.
        let failed = vault.refresh_claim(NoteActor::Leader(""), &target.id, Some("New"), None);
        assert!(failed.is_err());
        assert_eq!(record(&vault, &target), before);
        assert_eq!(committed(&vault, "HEAD", &target), before);
    }
}
