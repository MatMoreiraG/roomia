use std::path::PathBuf;

use tempfile::TempDir;

use super::super::{output, text};
use super::*;

const LOCK_FN: &str = "\
pub fn lock() -> u32 {
    let first = open();
    wait(first);
    first + 1
}
";

/// `lock` starts at line 3; its lines 4 and 5 are what the tests quote.
fn lock_file() -> String {
    format!(
        "use std::fs;\n\n{LOCK_FN}\nfn open() -> u32 {{\n    let handle = 7;\n    handle * 2\n}}\n"
    )
}

struct Fixture {
    _dir: TempDir,
    workspace: PathBuf,
    vault: Vault,
}

impl Fixture {
    /// A committed project with `src/lock.rs` and `src/other.rs`, and an empty vault.
    fn new() -> Self {
        let fixture = Self::without_git();
        fixture.git(&["init", "--quiet", "--initial-branch=main"]);
        fixture.commit("Start");
        fixture
    }

    fn without_git() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("roomia-claims-")
            .tempdir()
            .expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room");
        let vault = Vault::init(&room, &workspace).expect("vault init");
        let fixture = Self {
            _dir: dir,
            workspace,
            vault,
        };
        fixture.write(".gitignore", ".roomia/\n");
        fixture.write("src/lock.rs", &lock_file());
        fixture.write("src/other.rs", "pub fn other() {}\n");
        fixture
    }

    fn write(&self, rel: &str, body: &str) {
        let path = self.workspace.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("folders");
        fs::write(path, body).expect("write");
    }

    fn remove(&self, rel: &str) {
        fs::remove_file(self.workspace.join(rel)).expect("remove");
    }

    /// Renames without telling git.
    fn rename(&self, from: &str, to: &str) {
        fs::rename(self.workspace.join(from), self.workspace.join(to)).expect("rename");
    }

    fn git(&self, args: &[&str]) {
        let out = crate::test_git(&self.workspace)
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
            .expect("run git");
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

    fn quote(&self) -> Evidence {
        self.vault.quote("src/lock.rs", 4, 5).expect("quote")
    }

    fn check(&self, evidence: &Evidence) -> EvidenceCheck {
        let claim = Claim {
            id: "claim".into(),
            text: "The lock waits".into(),
            writer: "claude2".into(),
            job: None,
            created: "2026-12-27".into(),
            evidence: vec![evidence.clone()],
        };
        let mut checks = self.vault.check_claims(&[claim]);
        checks.remove(0).evidence.remove(0)
    }

    fn verdict(&self, evidence: &Evidence) -> Verdict {
        self.check(evidence).verdict
    }
}

fn place(file: &str, line: usize) -> Place {
    Place {
        file: file.into(),
        line,
    }
}

fn current(file: &str, line: usize) -> Verdict {
    Verdict::Current(place(file, line))
}

fn changed(file: &str) -> Verdict {
    Verdict::NeedsLook(Reason::Changed { file: file.into() })
}

#[test]
fn a_claim_is_one_readable_file_and_changes_no_note() {
    let fixture = Fixture::new();
    let note = fixture.vault.root().join("knowledge/lock.md");
    fs::write(&note, "---\nwriter: codex\n---\nThe lock.\n").expect("note");
    fixture.vault.commit("codex", "A note").expect("commit");
    let notes = |vault: &Vault| -> Vec<String> {
        let listed = vault.all_notes(false).expect("notes");
        listed.into_iter().map(|note| note.path).collect()
    };
    let before = notes(&fixture.vault);

    let evidence = fixture.quote();
    assert_eq!(evidence.symbol.as_deref(), Some("lock"));
    assert_eq!(evidence.line, 4);
    assert!(evidence.revision.is_some() && !evidence.uncommitted);
    let actor = NoteActor::Agent {
        writer: "claude2",
        job: "j4x9z",
    };
    let filed = fixture
        .vault
        .file_claim(
            actor,
            "The lock waits for the first handle",
            vec![evidence.clone()],
        )
        .expect("file claim");
    assert_eq!(filed.id, "the-lock-waits-for-the-first");
    let again = fixture
        .vault
        .file_claim(actor, "The lock waits for the first handle", vec![evidence])
        .expect("file claim");
    assert_eq!(again.id, "the-lock-waits-for-the-first-2");

    let record = fixture.vault.root().join("claims").join(&filed.id);
    let raw = fs::read_to_string(record.with_extension("toml")).expect("record");
    for part in [
        "text = \"The lock waits for the first handle\"\n",
        "writer = \"claude2\"\n",
        "job = \"j4x9z\"\n",
        "[[evidence]]\n",
        "file = \"src/lock.rs\"\n",
        "\n    let first = open();\n    wait(first);",
    ] {
        assert!(raw.contains(part), "{part:?} missing in:\n{raw}");
    }

    let stored = fixture.vault.claims().expect("claims");
    assert_eq!(stored.claims, [filed, again]);
    assert!(stored.unreadable.is_empty());
    let checks = fixture.vault.check_claims(&stored.claims);
    assert!(checks.iter().all(ClaimCheck::is_current));
    assert_eq!(checks[0].label(), "current");

    assert_eq!(notes(&fixture.vault), before);
    let git = |args: &[&str]| {
        output(fixture.vault.vault_git().args(args))
            .map(|out| text(&out))
            .expect("vault git")
    };
    assert_eq!(git(&["status", "--porcelain"]), "");
    assert_eq!(
        git(&["show", "--format=%an", "--name-only", "HEAD"]),
        "claude2\n\nclaims/the-lock-waits-for-the-first-2.toml"
    );
}

#[test]
fn moved_lines_stay_current_committed_or_not() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    fixture.write(
        "src/lock.rs",
        &format!("//! Locks.\n\nfn before() {{}}\n\n{}", lock_file()),
    );
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 8));
    fixture.commit("Add lines above");
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 8));
    // An edit in the same function, outside the quoted lines.
    fixture.write(
        "src/lock.rs",
        &lock_file().replace("first + 1", "first + 2"),
    );
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 4));
}

#[test]
fn an_edit_needs_a_look_with_the_original_excerpt() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    fixture.write(
        "src/lock.rs",
        &lock_file().replace("wait(first)", "skip(first)"),
    );
    let check = fixture.check(&evidence);
    assert_eq!(check.verdict, changed("src/lock.rs"));
    let revision = evidence.revision.as_deref().expect("revision");
    let expected = format!(
        "needs a look: the quoted lines are no longer in src/lock.rs\n\
         quoted from src/lock.rs:4 at {}:\n\
         \x20       let first = open();\n\
         \x20       wait(first);",
        &revision[..10]
    );
    assert_eq!(check.describe(), expected);
    fixture.commit("Skip the wait");
    assert_eq!(fixture.verdict(&evidence), changed("src/lock.rs"));
    // Putting the lines back settles it.
    fixture.write("src/lock.rs", &lock_file());
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 4));
}

#[test]
fn renames_are_followed() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    // Not staged: the new file has the same content.
    fixture.rename("src/lock.rs", "src/held.rs");
    assert_eq!(fixture.verdict(&evidence), current("src/held.rs", 4));
    // Staged, then committed, with an edit elsewhere in the file.
    fixture.write("src/held.rs", &format!("// Moved.\n{}", lock_file()));
    fixture.git(&["add", "--all"]);
    assert_eq!(fixture.verdict(&evidence), current("src/held.rs", 5));
    fixture.commit("Rename");
    assert_eq!(fixture.verdict(&evidence), current("src/held.rs", 5));
    // The renamed file is edited on the quoted lines.
    fixture.write("src/held.rs", &lock_file().replace("wait(first)", "skip()"));
    assert_eq!(fixture.verdict(&evidence), changed("src/held.rs"));
}

#[test]
fn a_rename_git_cannot_confirm_is_not_guessed() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    // Renamed and edited, not staged: the lines are shown where they are, but need a look.
    fixture.remove("src/lock.rs");
    fixture.write("src/held.rs", &format!("// Moved.\n{}", lock_file()));
    assert_eq!(
        fixture.verdict(&evidence),
        Verdict::NeedsLook(Reason::Moved(place("src/held.rs", 5)))
    );
    // Two equal copies: neither is picked.
    fixture.write("src/held.rs", &lock_file());
    fixture.write("src/twin.rs", &lock_file());
    assert_eq!(
        fixture.verdict(&evidence),
        Verdict::NeedsLook(Reason::FileGone)
    );
}

#[test]
fn lines_moved_to_another_file_need_a_look() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    fixture.write("src/lock.rs", &lock_file().replace(LOCK_FN, ""));
    fixture.write("src/other.rs", &format!("pub fn other() {{}}\n\n{LOCK_FN}"));
    let moved = Verdict::NeedsLook(Reason::Moved(place("src/other.rs", 4)));
    assert_eq!(fixture.verdict(&evidence), moved);
    fixture.commit("Move the lock");
    assert_eq!(fixture.verdict(&evidence), moved);
}

#[test]
fn deletions_need_a_look() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    fixture.write("src/lock.rs", &lock_file().replace(LOCK_FN, ""));
    assert_eq!(fixture.verdict(&evidence), changed("src/lock.rs"));
    let gone = Verdict::NeedsLook(Reason::FileGone);
    fixture.remove("src/lock.rs");
    assert_eq!(fixture.verdict(&evidence), gone);
    fixture.commit("Delete");
    assert_eq!(fixture.verdict(&evidence), gone);
}

#[test]
fn copies_are_told_apart_by_symbol_or_not_at_all() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    let copy = LOCK_FN.replace("fn lock", "fn again");
    fixture.write("src/lock.rs", &format!("{copy}\n{}", lock_file()));
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 10));
    // The function that held the lines has another name now.
    fixture.write("src/lock.rs", &lock_file().replace("fn lock", "fn again"));
    assert_eq!(
        fixture.verdict(&evidence),
        Verdict::NeedsLook(Reason::OtherSymbol {
            now: Some("again".into()),
            place: place("src/lock.rs", 4),
        })
    );

    // Plain text has no symbols: a second copy leaves nothing to tell them apart.
    fixture.write("notes.txt", "alpha one\nbeta two\n");
    let evidence = fixture.vault.quote("notes.txt", 1, 1).expect("quote");
    assert_eq!(evidence.symbol, None);
    fixture.write("notes.txt", "alpha one\nbeta two\nalpha one\n");
    assert_eq!(
        fixture.verdict(&evidence),
        Verdict::NeedsLook(Reason::Ambiguous {
            file: "notes.txt".into(),
            places: 2,
        })
    );
    assert!(fixture.vault.quote("notes.txt", 1, 1).is_err());
}

#[test]
fn a_file_that_does_not_parse_needs_a_look() {
    let fixture = Fixture::new();
    let evidence = fixture.quote();
    fixture.write("src/lock.rs", &format!("{}fn broken( {{\n", lock_file()));
    assert_eq!(
        fixture.verdict(&evidence),
        Verdict::NeedsLook(Reason::Unparsed {
            file: "src/lock.rs".into(),
        })
    );
}

#[test]
fn evidence_from_uncommitted_changes_says_so_and_survives_the_commit() {
    let fixture = Fixture::new();
    fixture.write(
        "src/lock.rs",
        &lock_file().replace("wait(first)", "park(first)"),
    );
    let evidence = fixture.quote();
    assert!(evidence.uncommitted);
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 4));
    fixture.commit("Park");
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 4));

    // A file git has never seen.
    fixture.write("src/new.rs", LOCK_FN);
    let evidence = fixture.vault.quote("src/new.rs", 2, 3).expect("quote");
    assert!(evidence.uncommitted);
    assert_eq!(fixture.verdict(&evidence), current("src/new.rs", 2));
}

#[test]
fn a_lost_revision_still_checks_by_text() {
    let fixture = Fixture::new();
    let mut evidence = fixture.quote();
    evidence.revision = Some("0123456789abcdef0123456789abcdef01234567".into());
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 4));
}

#[test]
fn projects_without_git_are_checked_by_text() {
    let fixture = Fixture::without_git();
    let evidence = fixture.quote();
    assert!(evidence.revision.is_none() && !evidence.uncommitted);
    fixture.write("src/lock.rs", &format!("// Above.\n{}", lock_file()));
    assert_eq!(fixture.verdict(&evidence), current("src/lock.rs", 5));
    fixture.write("src/lock.rs", "// Nothing left.\n");
    assert_eq!(fixture.verdict(&evidence), changed("src/lock.rs"));
    fixture.remove("src/lock.rs");
    assert_eq!(
        fixture.verdict(&evidence),
        Verdict::NeedsLook(Reason::FileGone)
    );
}

#[test]
fn records_edited_by_hand_are_noticed() {
    let fixture = Fixture::new();
    let mut evidence = fixture.quote();
    evidence.excerpt = evidence.excerpt.replace("wait", "skip");
    assert_eq!(
        fixture.verdict(&evidence),
        Verdict::NeedsLook(Reason::RecordEdited)
    );

    let folder = fixture.vault.root().join("claims");
    fs::create_dir_all(&folder).expect("claims folder");
    fs::write(folder.join("broken.toml"), "text = ").expect("write");
    let outside = "text = \"x\"\nwriter = \"x\"\ncreated = \"2026-12-27\"\n\n[[evidence]]\n\
                   file = \"../secret\"\nline = 1\nfingerprint = \"x\"\nexcerpt = \"x\"\n";
    fs::write(folder.join("outside.toml"), outside).expect("write");
    let stored = fixture.vault.claims().expect("claims");
    assert!(stored.claims.is_empty());
    let ids: Vec<&str> = stored
        .unreadable
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(ids, ["broken", "outside"]);
}

#[test]
fn quotes_that_cannot_be_kept_are_refused() {
    let fixture = Fixture::new();
    fixture.write(
        "src/keys.rs",
        "const KEY: &str = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\";\n",
    );
    for (file, first, last) in [
        ("src/keys.rs", 1, 1),
        ("../outside.rs", 1, 1),
        ("src/missing.rs", 1, 1),
        ("src/lock.rs", 0, 1),
        ("src/lock.rs", 5, 4),
        ("src/lock.rs", 4, 400),
        // Only a closing brace.
        ("src/lock.rs", 7, 7),
    ] {
        let quoted = fixture.vault.quote(file, first, last);
        assert!(quoted.is_err(), "{file} {first}-{last}: {quoted:?}");
    }
    // Blank lines around the quoted ones are dropped.
    let evidence = fixture.vault.quote("src/lock.rs", 2, 3).expect("quote");
    assert_eq!(evidence.line, 3);
    assert_eq!(evidence.excerpt, "pub fn lock() -> u32 {");
}
