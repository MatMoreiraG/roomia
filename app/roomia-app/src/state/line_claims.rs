//! Claims quoting one clicked code line, pure state plus the blocking vault lookup.
//!
//! Reads directly from `Vault::claims_at`: works with the wiki off and makes no AI calls.
//! Every line click bumps `generation`; a late result for an earlier line is dropped, just like
//! `ProjectTab::blame_gen`.

use std::path::Path;

use roomia_core::vault::{
    Vault,
    claims::{Claim, ClaimCheck, ClaimsAt, Evidence, EvidenceCheck, Reason, Verdict},
};

/// User-facing strings for the line claims panel, routed through `roomia_i18n::t`.
pub mod words {
    use roomia_i18n::t;

    pub fn title(file: &str, line: usize) -> String {
        t("line_claims.title", "Claims · {file}:{line}")
            .replace("{file}", file)
            .replace("{line}", &line.to_string())
    }
    pub fn loading() -> &'static str {
        t("line_claims.loading", "Checking claims…")
    }
    pub fn none() -> &'static str {
        t("line_claims.none", "No claims quote this line.")
    }
    pub fn failed(error: &str) -> String {
        t("line_claims.failed", "Could not read claims: {error}").replace("{error}", error)
    }
    pub fn close() -> &'static str {
        t("line_claims.close", "Close")
    }
    pub fn current() -> &'static str {
        t("line_claims.current", "current")
    }
    pub fn needs_look() -> &'static str {
        t("line_claims.needs_look", "needs a look")
    }
    pub fn needs_look_reason(reason: &str) -> String {
        t("line_claims.needs_look_reason", "Needs a look: {reason}").replace("{reason}", reason)
    }
    pub fn unreadable(id: &str, error: &str) -> String {
        t("line_claims.unreadable", "{id}: unreadable: {error}")
            .replace("{id}", id)
            .replace("{error}", error)
    }
    pub fn quoted_from(file: &str, line: usize) -> String {
        t("line_claims.quoted_from", "quoted from {file}:{line}")
            .replace("{file}", file)
            .replace("{line}", &line.to_string())
    }
    pub fn quoted_from_rev(file: &str, line: usize, rev: &str) -> String {
        t(
            "line_claims.quoted_from_rev",
            "quoted from {file}:{line} at {rev}",
        )
        .replace("{file}", file)
        .replace("{line}", &line.to_string())
        .replace("{rev}", rev)
    }
    pub fn quoted_from_rev_uncommitted(file: &str, line: usize, rev: &str) -> String {
        t(
            "line_claims.quoted_from_rev_uncommitted",
            "quoted from {file}:{line} at {rev} plus uncommitted changes",
        )
        .replace("{file}", file)
        .replace("{line}", &line.to_string())
        .replace("{rev}", rev)
    }
    pub fn reason_record_edited() -> &'static str {
        t(
            "line_claims.reason_record_edited",
            "the record was edited: its excerpt no longer matches its fingerprint",
        )
    }
    pub fn reason_file_gone(file: &str) -> String {
        t("line_claims.reason_file_gone", "{file} is gone").replace("{file}", file)
    }
    pub fn reason_changed(file: &str) -> String {
        t(
            "line_claims.reason_changed",
            "the quoted lines are no longer in {file}",
        )
        .replace("{file}", file)
    }
    pub fn reason_moved(place: &str) -> String {
        t(
            "line_claims.reason_moved",
            "the quoted lines are now at {place}",
        )
        .replace("{place}", place)
    }
    pub fn reason_other_symbol(now: &str, was: &str, place: &str) -> String {
        t(
            "line_claims.reason_other_symbol",
            "the quoted lines are now in `{now}`, not `{was}` ({place})",
        )
        .replace("{now}", now)
        .replace("{was}", was)
        .replace("{place}", place)
    }
    pub fn reason_left_symbol(was: &str, place: &str) -> String {
        t(
            "line_claims.reason_left_symbol",
            "the quoted lines are no longer in `{was}` ({place})",
        )
        .replace("{was}", was)
        .replace("{place}", place)
    }
    pub fn reason_ambiguous(file: &str, places: usize) -> String {
        t(
            "line_claims.reason_ambiguous",
            "{file} now holds the quoted lines {places} times",
        )
        .replace("{file}", file)
        .replace("{places}", &places.to_string())
    }
    pub fn reason_unparsed(file: &str) -> String {
        t(
            "line_claims.reason_unparsed",
            "{file} does not parse, so the place cannot be confirmed",
        )
        .replace("{file}", file)
    }
}

/// One piece of evidence prepared for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineEvidence {
    pub file: String,
    pub line: usize,
    pub revision: Option<String>,
    pub uncommitted: bool,
    pub symbol: Option<String>,
    pub excerpt: String,
    pub status: EvidenceStatus,
}

/// Whether one piece of evidence currently holds or needs a look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvidenceStatus {
    Current {
        file: String,
        line: usize,
        end_line: usize,
    },
    NeedsLook {
        reason: String,
    },
}

/// One claim quoting the clicked line, with its verdict and evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineClaim {
    pub id: String,
    pub text: String,
    pub writer: String,
    pub job: Option<String>,
    pub created: String,
    pub needs_look: bool,
    pub evidence: Vec<LineEvidence>,
}

/// A claim record that could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadableClaim {
    pub id: String,
    pub error: String,
}

/// The claims found at one line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineClaimsSnapshot {
    pub claims: Vec<LineClaim>,
    pub unreadable: Vec<UnreadableClaim>,
}

impl LineClaimsSnapshot {
    pub fn is_empty(&self) -> bool {
        self.claims.is_empty() && self.unreadable.is_empty()
    }
}

/// Load state for the currently clicked line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LineClaimsLoad {
    #[default]
    Loading,
    Ready(LineClaimsSnapshot),
    Failed(String),
}

/// Pure UI state for the line claims panel, keyed by a monotonic generation counter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineClaimsState {
    target: Option<(String, usize)>,
    generation: u64,
    load: LineClaimsLoad,
}

impl LineClaimsState {
    pub fn is_open(&self) -> bool {
        self.target.is_some()
    }

    pub fn target(&self) -> Option<(&str, usize)> {
        self.target
            .as_ref()
            .map(|(file, line)| (file.as_str(), *line))
    }

    pub fn load(&self) -> &LineClaimsLoad {
        &self.load
    }

    /// Starts a lookup for `file:line` and returns the generation that tags the background task.
    pub fn open(&mut self, file: String, line: usize) -> u64 {
        self.generation += 1;
        self.target = Some((file, line));
        self.load = LineClaimsLoad::Loading;
        self.generation
    }

    /// Applies a finished lookup. Returns false and drops the result when stale or closed.
    pub fn finish(&mut self, generation: u64, result: Result<LineClaimsSnapshot, String>) -> bool {
        if generation != self.generation || self.target.is_none() {
            return false;
        }
        self.load = match result {
            Ok(snapshot) => LineClaimsLoad::Ready(snapshot),
            Err(error) => LineClaimsLoad::Failed(error),
        };
        true
    }

    /// Closes the panel and invalidates any in-flight lookup.
    pub fn clear(&mut self) {
        self.generation += 1;
        self.target = None;
        self.load = LineClaimsLoad::Loading;
    }
}

/// Localizes a claim check `Reason` for display.
pub fn explain_reason(reason: &Reason, evidence: &Evidence) -> String {
    match reason {
        Reason::RecordEdited => words::reason_record_edited().to_owned(),
        Reason::FileGone => words::reason_file_gone(&evidence.file),
        Reason::Changed { file } => words::reason_changed(file),
        Reason::Moved(place) => words::reason_moved(&place.to_string()),
        Reason::OtherSymbol { now, place } => {
            let was = evidence.symbol.as_deref().unwrap_or_default();
            let place = place.to_string();
            match now {
                Some(now) => words::reason_other_symbol(now, was, &place),
                None => words::reason_left_symbol(was, &place),
            }
        }
        Reason::Ambiguous { file, places } => words::reason_ambiguous(file, *places),
        Reason::Unparsed { file } => words::reason_unparsed(file),
    }
}

/// Formats where a piece of evidence was originally quoted from (short revision, uncommitted flag).
pub fn quoted_from(evidence: &LineEvidence) -> String {
    match &evidence.revision {
        Some(revision) => {
            let short: String = revision.chars().take(10).collect();
            if evidence.uncommitted {
                words::quoted_from_rev_uncommitted(&evidence.file, evidence.line, &short)
            } else {
                words::quoted_from_rev(&evidence.file, evidence.line, &short)
            }
        }
        None => words::quoted_from(&evidence.file, evidence.line),
    }
}

/// Formats a current proof range (`file:start–end · symbol` or `file:line`).
pub fn place_range(file: &str, line: usize, end_line: usize, symbol: Option<&str>) -> String {
    let span = if end_line > line {
        format!("{file}:{line}–{end_line}")
    } else {
        format!("{file}:{line}")
    };
    match symbol {
        Some(symbol) if !symbol.is_empty() => format!("{span} · {symbol}"),
        _ => span,
    }
}

/// Turns core's [`ClaimsAt`] into UI-ready records.
pub fn from_claims_at(found: ClaimsAt) -> LineClaimsSnapshot {
    let claims = found
        .claims
        .into_iter()
        .map(|(claim, check)| convert_claim(claim, check))
        .collect();
    let unreadable = found
        .unreadable
        .into_iter()
        .map(|(id, error)| UnreadableClaim { id, error })
        .collect();
    LineClaimsSnapshot { claims, unreadable }
}

fn convert_claim(claim: Claim, check: ClaimCheck) -> LineClaim {
    let needs_look = !check.is_current();
    let evidence = check.evidence.into_iter().map(convert_evidence).collect();
    LineClaim {
        id: claim.id,
        text: claim.text,
        writer: claim.writer,
        job: claim.job,
        created: claim.created,
        needs_look,
        evidence,
    }
}

fn convert_evidence(check: EvidenceCheck) -> LineEvidence {
    let count = check.evidence.excerpt.lines().count().max(1);
    let status = match &check.verdict {
        Verdict::Current(place) => EvidenceStatus::Current {
            file: place.file.clone(),
            line: place.line,
            end_line: place.line + count - 1,
        },
        Verdict::NeedsLook(reason) => EvidenceStatus::NeedsLook {
            reason: explain_reason(reason, &check.evidence),
        },
    };
    LineEvidence {
        file: check.evidence.file,
        line: check.evidence.line,
        revision: check.evidence.revision,
        uncommitted: check.evidence.uncommitted,
        symbol: check.evidence.symbol,
        excerpt: check.evidence.excerpt,
        status,
    }
}

/// Blocking lookup for `file:line` in `room`'s vault over `workspace`.
///
/// Works regardless of `[vault] wiki` and makes no AI calls. Call off the UI thread.
pub fn read(
    room: &Path,
    workspace: &Path,
    file: &str,
    line: usize,
) -> Result<LineClaimsSnapshot, String> {
    let vault = Vault::at(room, workspace);
    if !vault.exists() {
        return Ok(LineClaimsSnapshot::default());
    }
    let found = vault
        .claims_at(file, line)
        .map_err(|error| format!("{error:#}"))?;
    Ok(from_claims_at(found))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use roomia_core::vault::{NoteActor, Vault, claims::Place};
    use tempfile::TempDir;

    use super::*;

    const LOCK_FN: &str = "\
pub fn lock() -> u32 {
    let first = open();
    wait(first);
    first + 1
}
";

    fn lock_file() -> String {
        format!(
            "use std::fs;\n\n{LOCK_FN}\nfn open() -> u32 {{\n    let handle = 7;\n    handle * 2\n}}\n"
        )
    }

    struct Fixture {
        _dir: TempDir,
        workspace: PathBuf,
        room: PathBuf,
        vault: Vault,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical");
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room).expect("room");
            // Explicitly turn the wiki off to prove claims lookup works without it.
            fs::write(room.join("room.toml"), "[vault]\nwiki = false\n").expect("room.toml");
            let vault = Vault::init(&room, &workspace).expect("vault init");
            assert!(!vault.wiki(), "wiki should be off for this fixture");
            let fixture = Self {
                _dir: dir,
                workspace,
                room,
                vault,
            };
            fixture.write(".gitignore", ".roomia/\n");
            fixture.write("src/lock.rs", &lock_file());
            fixture.write("src/other.rs", "pub fn other() {\n    let z = 1;\n}\n");
            fixture.git(&["init", "--quiet", "--initial-branch=main"]);
            fixture.commit("Start");
            fixture
        }

        fn write(&self, rel: &str, body: &str) {
            let path = self.workspace.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, body).expect("write");
        }

        fn git(&self, args: &[&str]) {
            let out = roomia_platform::programs::git()
                .current_dir(&self.workspace)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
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
        }

        fn commit(&self, message: &str) {
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "-m", message]);
        }
    }

    #[test]
    fn generation_drops_stale_results_and_clear_closes() {
        let mut state = LineClaimsState::default();
        assert!(!state.is_open());
        assert_eq!(state.target(), None);

        let first = state.open("src/a.rs".into(), 4);
        assert!(state.is_open());
        assert_eq!(state.target(), Some(("src/a.rs", 4)));
        assert_eq!(*state.load(), LineClaimsLoad::Loading);

        let second = state.open("src/a.rs".into(), 9);
        assert_ne!(first, second);
        // Late response for the first line is dropped.
        assert!(!state.finish(first, Ok(LineClaimsSnapshot::default())));
        assert_eq!(*state.load(), LineClaimsLoad::Loading);
        // Response for the active line is accepted.
        assert!(state.finish(second, Ok(LineClaimsSnapshot::default())));
        assert_eq!(
            *state.load(),
            LineClaimsLoad::Ready(LineClaimsSnapshot::default())
        );

        let third = state.open("src/b.rs".into(), 2);
        state.clear();
        assert!(!state.is_open());
        assert!(!state.finish(third, Err("late error".into())));
    }

    #[test]
    fn read_returns_current_claim_with_wiki_off_and_after_line_shift() {
        let fixture = Fixture::new();
        let evidence = fixture.vault.quote("src/lock.rs", 4, 5).expect("quote");
        fixture
            .vault
            .file_claim(
                NoteActor::Agent {
                    writer: "codex",
                    job: "ab12c",
                },
                "Lock opens the handle before waiting so cleanup always sees it",
                vec![evidence],
            )
            .expect("file claim");

        let hit = read(&fixture.room, &fixture.workspace, "src/lock.rs", 4).expect("read");
        assert_eq!(hit.claims.len(), 1);
        let claim = &hit.claims[0];
        assert!(!claim.needs_look);
        assert_eq!(claim.writer, "codex");
        assert_eq!(claim.job.as_deref(), Some("ab12c"));
        assert_eq!(
            claim.evidence[0].status,
            EvidenceStatus::Current {
                file: "src/lock.rs".into(),
                line: 4,
                end_line: 5,
            }
        );

        let miss = read(&fixture.room, &fixture.workspace, "src/lock.rs", 1).expect("miss");
        assert!(miss.is_empty());

        // Shift the quoted lines down by 3 lines: the claim follows them and stays current.
        fixture.write("src/lock.rs", &format!("// a\n// b\n// c\n{}", lock_file()));
        let moved = read(&fixture.room, &fixture.workspace, "src/lock.rs", 8).expect("moved");
        assert_eq!(moved.claims.len(), 1);
        assert!(!moved.claims[0].needs_look);
        assert_eq!(
            moved.claims[0].evidence[0].status,
            EvidenceStatus::Current {
                file: "src/lock.rs".into(),
                line: 7,
                end_line: 8,
            }
        );
    }

    #[test]
    fn read_marks_needs_look_with_reason_and_old_excerpt() {
        let fixture = Fixture::new();
        let ev1 = fixture.vault.quote("src/lock.rs", 4, 5).expect("quote 1");
        let ev2 = fixture.vault.quote("src/other.rs", 2, 2).expect("quote 2");
        let old_excerpt = ev2.excerpt.clone();
        fixture
            .vault
            .file_claim(
                NoteActor::Leader("claude"),
                "Other depends on lock ordering",
                vec![ev1, ev2],
            )
            .expect("file claim");

        // Edit the second piece of evidence so the claim needs a look when tapping the first line.
        fixture.write("src/other.rs", "pub fn other() {\n    let z = 2;\n}\n");
        let found = read(&fixture.room, &fixture.workspace, "src/lock.rs", 4).expect("read");
        assert_eq!(found.claims.len(), 1);
        let claim = &found.claims[0];
        assert!(claim.needs_look);
        assert!(matches!(
            claim.evidence[0].status,
            EvidenceStatus::Current { .. }
        ));
        match &claim.evidence[1].status {
            EvidenceStatus::NeedsLook { reason } => {
                assert!(reason.contains("src/other.rs"), "reason: {reason}");
            }
            other => panic!("expected needs a look, got {other:?}"),
        }
        assert_eq!(claim.evidence[1].excerpt, old_excerpt);

        // Rename the enclosing symbol on src/lock.rs: the line is still found, now marked needs a look.
        fixture.write(
            "src/lock.rs",
            &lock_file().replace("fn lock()", "fn acquire()"),
        );
        let renamed = read(&fixture.room, &fixture.workspace, "src/lock.rs", 4).expect("read");
        assert_eq!(renamed.claims.len(), 1);
        assert!(renamed.claims[0].needs_look);
        match &renamed.claims[0].evidence[0].status {
            EvidenceStatus::NeedsLook { reason } => {
                assert!(reason.contains("acquire") && reason.contains("lock"));
            }
            other => panic!("expected needs a look for symbol change, got {other:?}"),
        }
        assert!(
            renamed.claims[0].evidence[0]
                .excerpt
                .contains("wait(first);")
        );
    }

    #[test]
    fn read_reports_unreadable_records_and_handles_missing_vault() {
        let dir = tempfile::tempdir().expect("tempdir");
        let room = dir.path().join(".roomia");
        fs::create_dir_all(&room).expect("room");
        let empty = read(&room, dir.path(), "src/a.rs", 1).expect("no vault");
        assert!(empty.is_empty());

        let fixture = Fixture::new();
        let claims_dir = fixture.vault.root().join("claims");
        fs::create_dir_all(&claims_dir).expect("claims dir");
        fs::write(claims_dir.join("broken.toml"), "text = ").expect("broken");
        let found = read(&fixture.room, &fixture.workspace, "src/lock.rs", 4).expect("read");
        assert_eq!(found.unreadable.len(), 1);
        assert_eq!(found.unreadable[0].id, "broken");
        assert!(!found.is_empty());
    }

    #[test]
    fn reason_and_format_helpers_cover_every_variant() {
        let evidence = Evidence {
            file: "src/lock.rs".into(),
            revision: Some("0123456789abcdef".into()),
            uncommitted: false,
            symbol: Some("lock".into()),
            line: 4,
            fingerprint: "fp".into(),
            excerpt: "wait(first);".into(),
        };
        let moved_place = Place {
            file: "src/new.rs".into(),
            line: 9,
        };
        assert!(explain_reason(&Reason::RecordEdited, &evidence).contains("fingerprint"));
        assert!(explain_reason(&Reason::FileGone, &evidence).contains("src/lock.rs"));
        assert!(
            explain_reason(
                &Reason::Changed {
                    file: "src/lock.rs".into()
                },
                &evidence
            )
            .contains("src/lock.rs")
        );
        assert!(
            explain_reason(&Reason::Moved(moved_place.clone()), &evidence).contains("src/new.rs:9")
        );
        assert!(
            explain_reason(
                &Reason::OtherSymbol {
                    now: Some("acquire".into()),
                    place: moved_place.clone(),
                },
                &evidence
            )
            .contains("`acquire`")
        );
        assert!(
            explain_reason(
                &Reason::OtherSymbol {
                    now: None,
                    place: moved_place,
                },
                &evidence
            )
            .contains("`lock`")
        );
        assert!(
            explain_reason(
                &Reason::Ambiguous {
                    file: "src/lock.rs".into(),
                    places: 3,
                },
                &evidence
            )
            .contains("3")
        );
        assert!(
            explain_reason(
                &Reason::Unparsed {
                    file: "src/lock.rs".into()
                },
                &evidence
            )
            .contains("src/lock.rs")
        );

        let mut line_ev = LineEvidence {
            file: "src/lock.rs".into(),
            line: 4,
            revision: None,
            uncommitted: false,
            symbol: Some("lock".into()),
            excerpt: "wait(first);".into(),
            status: EvidenceStatus::NeedsLook {
                reason: "changed".into(),
            },
        };
        assert_eq!(quoted_from(&line_ev), "quoted from src/lock.rs:4");
        line_ev.revision = Some("0123456789abcdef".into());
        assert_eq!(
            quoted_from(&line_ev),
            "quoted from src/lock.rs:4 at 0123456789"
        );
        line_ev.uncommitted = true;
        assert_eq!(
            quoted_from(&line_ev),
            "quoted from src/lock.rs:4 at 0123456789 plus uncommitted changes"
        );

        assert_eq!(
            place_range("src/lock.rs", 4, 5, Some("lock")),
            "src/lock.rs:4–5 · lock"
        );
        assert_eq!(place_range("src/lock.rs", 4, 4, None), "src/lock.rs:4");
    }
}
