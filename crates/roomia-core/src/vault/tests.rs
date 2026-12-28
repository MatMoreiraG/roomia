use chrono::DateTime;
use tempfile::TempDir;

use super::{
    index::{Cached, VaultIndex},
    note::{Frontmatter, wikilinks},
    stale::{WINDOW_LINES, needle_window, threshold},
    *,
};

/// A project folder with a room at `.roomia` and its vault, under /var/tmp.
struct Fixture {
    _dir: TempDir,
    workspace: PathBuf,
    room: PathBuf,
    vault: Vault,
}

impl Fixture {
    /// A git project with `src/lib.rs` committed.
    fn git() -> Self {
        let fixture = Self::plain();
        fixture.git_ok(&["init", "--quiet", "--initial-branch=main"]);
        fixture.write(".gitignore", ".roomia/\n");
        fixture.commit_all("Start");
        fixture
    }

    /// A project without git, with `src/lib.rs`.
    fn plain() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("roomia-vault-")
            .tempdir()
            .expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room folder");
        let vault = Vault::init(&room, &workspace).expect("vault init");
        let fixture = Self {
            _dir: dir,
            workspace,
            room,
            vault,
        };
        fixture.write("src/lib.rs", &source());
        fixture
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.workspace.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("folders");
        fs::write(path, text).expect("write");
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.workspace.join(rel)).expect("read")
    }

    fn write_note(&self, rel: &str, text: &str) {
        let path = self.vault.root().join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("folders");
        fs::write(path, text).expect("write note");
    }

    fn git_ok(&self, args: &[&str]) -> String {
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
        text(&out.stdout)
    }

    fn commit_all(&self, message: &str) -> String {
        self.git_ok(&["add", "--all"]);
        self.git_ok(&["commit", "--quiet", "-m", message]);
        self.git_ok(&["rev-parse", "HEAD"])
    }

    /// The state `roomia vault notes QUERY` gives the note, if it lists it.
    fn state(&self, query: &str, note: &str) -> Option<Staleness> {
        self.vault
            .notes(query)
            .expect("list notes")
            .into_iter()
            .find(|found| found.path == note)
            .map(|found| found.state)
    }

    fn listed(&self, query: &str) -> Vec<String> {
        self.vault
            .notes(query)
            .expect("list notes")
            .into_iter()
            .map(|found| found.path)
            .collect()
    }

    fn index(&self) -> VaultIndex {
        serde_json::from_slice(&fs::read(self.room.join("vault-index.json")).expect("index"))
            .expect("index json")
    }
}

/// Two small functions, then filler: 309 lines.
fn source() -> String {
    let mut text = String::from(
        "fn alpha() {\n    let a = 1;\n    let b = 2;\n}\n\nfn beta() {\n    let c = 3;\n}\n\n",
    );
    for line in 0..300 {
        let _ = writeln!(text, "// filler {line}");
    }
    text
}

/// `source()` with the first `count` filler lines edited.
fn edit_filler(text: &str, count: usize) -> String {
    let mut out = text.to_owned();
    for line in 0..count {
        out = out.replacen(
            &format!("// filler {line}\n"),
            &format!("// edited {line}\n"),
            1,
        );
    }
    out
}

/// An agent note anchored at `paths`, checked at `checked`.
fn agent_note(kind: &str, paths: &str, checked: &str) -> String {
    format!(
        "---\ntype: {kind}\nsummary: A {kind} about {paths}\npaths: [{paths}]\nstatus: active\n\
         writer: codex\ncreated: 2026-12-01\nchecked: {checked}\n---\nBody.\n"
    )
}

#[test]
fn notes_parse_and_render_round_trip() {
    let text = "---\n\
        type: trap   # agent\n\
        summary: \"Merge: never hold the lock\"\n\
        paths: [crates/roomia-core/src/jobs.rs#fn reap_children, app/, \"odd, name.rs\"]\n\
        keys:\n  - merge-queue\n  - 'lock'\n\
        scope: room\n\
        kind: bug\n\
        supersedes: old-slug\n\
        status: active\n\
        writer: codex\n\
        job: ab12c\n\
        created: 2026-12-05\n\
        checked: 27d5bb0\n\
        custom: kept\n\
        ---\n\
        See [[knowledge/other|the other]] and [[decisions/rule#Why]].\n";
    let note = Note::parse(text);
    assert_eq!(note.note_type(), Some("trap"));
    assert_eq!(note.summary(), Some("Merge: never hold the lock"));
    assert_eq!(
        note.paths(),
        [
            "crates/roomia-core/src/jobs.rs#fn reap_children",
            "app/",
            "odd, name.rs"
        ]
    );
    assert_eq!(note.keys(), ["merge-queue", "lock"]);
    assert_eq!(note.scope(), Some("room"));
    assert_eq!(note.issue_kind(), Some("bug"));
    assert_eq!(note.supersedes(), Some("old-slug"));
    assert_eq!(note.status(), Some("active"));
    assert_eq!(note.writer(), Some("codex"));
    assert_eq!(note.job(), Some("ab12c"));
    assert_eq!(note.created(), Some("2026-12-05"));
    assert_eq!(note.checked(), Some("27d5bb0"));
    assert_eq!(note.field("custom"), Some("kept"));
    assert!(!note.belongs_to_user());
    assert_eq!(note.links(), ["knowledge/other", "decisions/rule"]);

    let rendered = note.render();
    assert!(rendered.contains("summary: \"Merge: never hold the lock\"\n"));
    assert!(rendered.contains("\"odd, name.rs\""));
    let again = Note::parse(&rendered);
    assert_eq!(again, note);
    assert_eq!(again.render(), rendered);
}

#[test]
fn files_without_frontmatter_are_the_users() {
    let text = "lembrar: tela meio feia\n---\nnot a fence\n";
    let note = Note::parse(text);
    assert!(note.frontmatter.is_none());
    assert!(note.belongs_to_user());
    assert_eq!(note.render(), text);
    let unclosed = Note::parse("---\ntype: how\nno closing fence\n");
    assert!(unclosed.frontmatter.is_none());
    let no_writer = Note::parse("---\ntype: how\nsummary: x\n---\n");
    assert!(no_writer.belongs_to_user());
}

#[test]
fn frontmatter_values_that_need_quotes_survive() {
    let mut front = Frontmatter::default();
    for (key, value) in [
        ("a", "has: colon"),
        ("b", "- dash"),
        ("c", "ends with:"),
        ("d", "with # hash"),
        ("e", "line\nbreak"),
        ("f", "quote \" and \\ slash"),
        ("g", "file.rs#needle"),
    ] {
        front.set(key, Value::Text(value.to_owned()));
    }
    front.set(
        "list",
        Value::List(vec!["a, b".into(), "[x]".into(), "plain".into()]),
    );
    let parsed = Frontmatter::parse(&front.render());
    assert_eq!(parsed, front);
    assert!(front.render().contains("g: file.rs#needle\n"));
}

#[test]
fn wikilinks_skip_code_blocks_and_repeats() {
    let text = "[[a]] [[b|B]] [[a]]\n```\n[[code]]\n```\n[[c#h]] [[ ]] [[open";
    assert_eq!(wikilinks(text), ["a", "b", "c"]);
}

#[test]
fn init_lays_out_the_vault_with_its_own_git() {
    let fixture = Fixture::plain();
    let root = fixture.vault.root();
    for folder in FOLDERS {
        assert!(root.join(folder).is_dir(), "{folder}");
    }
    assert!(root.join(".git").is_dir());
    let index = Note::parse(&fs::read_to_string(root.join("index.md")).expect("index.md"));
    assert_eq!(index.writer(), Some(CODE_WRITER));
    let author = output(
        fixture
            .vault
            .vault_git()
            .args(["log", "-1", "--format=%an %ae"]),
    )
    .map(|out| text(&out));
    assert_eq!(author.as_deref(), Some("roomia roomia@roomia.invalid"));
    // A second run keeps what is there and makes no new commit.
    fs::write(
        root.join("index.md"),
        "---\nwriter: roomia\n---\nChanged.\n",
    )
    .expect("write");
    fixture.vault.commit(CODE_WRITER, "Change").expect("commit");
    let head = fixture.vault.head();
    Vault::init(&fixture.room, &fixture.workspace).expect("init again");
    assert_eq!(fixture.vault.head(), head);
    assert!(
        fs::read_to_string(root.join("index.md"))
            .expect("index.md")
            .contains("Changed.")
    );
    // Drafts stay out of the vault's history.
    fs::create_dir_all(root.join(".drafts/ab12c")).expect("drafts");
    fs::write(root.join(".drafts/ab12c/note.md"), "draft").expect("draft");
    fixture
        .vault
        .commit(CODE_WRITER, "Nothing")
        .expect("commit");
    assert_eq!(fixture.vault.head(), head);
}

/// Every file under `root` (not `.git`) with its text, sorted.
fn snapshot(root: &Path) -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        for entry in fs::read_dir(dir).expect("read dir").flatten() {
            let path = entry.path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push((path.clone(), fs::read_to_string(&path).unwrap_or_default()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

#[test]
fn init_twice_gives_the_same_files() {
    let fixture = Fixture::plain();
    let root = fixture.vault.root();
    assert!(root.join("Guide.md").is_file());
    assert!(root.join("Start.md").is_file());
    for kind in schema::Kind::ALL {
        if kind != schema::Kind::Map {
            let name = format!("{}.md", kind.name());
            assert!(root.join(schema::TEMPLATES_FOLDER).join(name).is_file());
        }
    }
    let before = snapshot(root);
    let head = fixture.vault.head();
    Vault::init(&fixture.room, &fixture.workspace).expect("init again");
    assert_eq!(snapshot(root), before);
    assert_eq!(fixture.vault.head(), head);
}

#[test]
fn an_edited_template_is_not_overwritten() {
    let fixture = Fixture::plain();
    let path = fixture.vault.root().join("templates/concept.md");
    fs::write(&path, "---\ntype: concept\n---\nMy own template.\n").expect("edit");
    fs::remove_file(fixture.vault.root().join("templates/day.md")).expect("remove");
    Vault::init(&fixture.room, &fixture.workspace).expect("init again");
    assert!(
        fs::read_to_string(&path)
            .expect("template")
            .contains("My own template.")
    );
    // What is missing comes back.
    assert!(fixture.vault.root().join("templates/day.md").is_file());
}

#[test]
fn init_replaces_the_old_index_sentence() {
    let fixture = Fixture::plain();
    let index = fixture.vault.root().join("index.md");
    fs::write(&index, OLD_INDEX_NOTE).expect("old index");
    fixture
        .vault
        .commit(CODE_WRITER, "Old index")
        .expect("commit");
    Vault::init(&fixture.room, &fixture.workspace).expect("init again");
    assert_eq!(fs::read_to_string(&index).expect("index.md"), INDEX_NOTE);
}

#[test]
fn init_leaves_a_different_index_alone() {
    let fixture = Fixture::plain();
    let index = fixture.vault.root().join("index.md");
    let custom = "---\nwriter: roomia\n---\n# Vault\n\nMy own words.\n";
    fs::write(&index, custom).expect("index");
    fixture
        .vault
        .commit(CODE_WRITER, "Custom index")
        .expect("commit");
    Vault::init(&fixture.room, &fixture.workspace).expect("init again");
    assert_eq!(fs::read_to_string(&index).expect("index.md"), custom);
}

#[test]
fn slugs_take_six_words() {
    assert_eq!(
        slug("Reap must skip processes holding a jobs/*.run lock"),
        "reap-must-skip-processes-holding-a"
    );
    assert_eq!(
        slug("Merge queue keeps no readable log"),
        "merge-queue-keeps-no-readable-log"
    );
    assert_eq!(slug("Tela de memória: ação"), "tela-de-memoria-acao");
    assert_eq!(slug("  --!!  "), "note");
}

#[test]
fn filing_stamps_the_note_and_never_takes_a_name() {
    let fixture = Fixture::git();
    let draft = Note::parse(
        "---\ntype: trap\nsummary: Never hold the workspace lock across merge\n\
         paths: [src/lib.rs#fn alpha]\nwriter: forged\n---\nThe worker deadlocks.\n",
    );
    let stamp = Stamp {
        writer: "codex",
        job: Some("ab12c"),
        created: "2026-12-05",
        checked: Some("abc123"),
    };
    // A file the user put at the slug's name is left alone.
    let user_text = "my own text\n";
    fixture.write_note(
        "knowledge/never-hold-the-workspace-lock-across.md",
        user_text,
    );
    let first = fixture.vault.file(&draft, &stamp).expect("file");
    let second = fixture.vault.file(&draft, &stamp).expect("file again");
    assert_eq!(first, "knowledge/never-hold-the-workspace-lock-across-2.md");
    assert_eq!(
        second,
        "knowledge/never-hold-the-workspace-lock-across-3.md"
    );
    assert_eq!(
        fs::read_to_string(
            fixture
                .vault
                .root()
                .join("knowledge/never-hold-the-workspace-lock-across.md")
        )
        .expect("user file"),
        user_text
    );
    let filed = Note::parse(&fs::read_to_string(fixture.vault.root().join(&first)).expect("filed"));
    assert_eq!(filed.writer(), Some("codex"));
    assert_eq!(filed.job(), Some("ab12c"));
    assert_eq!(filed.created(), Some("2026-12-05"));
    assert_eq!(filed.checked(), Some("abc123"));
    assert_eq!(filed.status(), Some("active"));
    assert_eq!(filed.body, "The worker deadlocks.\n");

    let decision = Note::parse("---\ntype: decision\nsummary: Use one vault\n---\n");
    let path = fixture
        .vault
        .file(&decision, &stamp)
        .expect("file decision");
    assert_eq!(path, "decisions/use-one-vault.md");
    let filed = Note::parse(&fs::read_to_string(fixture.vault.root().join(&path)).expect("read"));
    assert_eq!(filed.status(), Some("proposed"));
    let issue = Note::parse("---\ntype: issue\nkind: bug\nsummary: Queue loses jobs\n---\n");
    assert_eq!(
        fixture.vault.file(&issue, &stamp).expect("file issue"),
        "open/queue-loses-jobs.md"
    );

    for bad in [
        "---\nsummary: no type\n---\n",
        "---\ntype: gossip\nsummary: x\n---\n",
        "---\ntype: how\n---\n",
        "---\ntype: how\nsummary: x\nkeys: [a, b, c, d]\n---\n",
    ] {
        assert!(
            fixture.vault.file(&Note::parse(bad), &stamp).is_err(),
            "{bad}"
        );
    }
    let long = format!("---\ntype: how\nsummary: {}\n---\n", "x".repeat(121));
    assert!(fixture.vault.file(&Note::parse(&long), &stamp).is_err());
}

#[test]
fn inferred_decisions_stay_proposed_on_repeated_writes() -> Result<()> {
    let fixture = Fixture::git();
    let stamp = Stamp {
        writer: "leader",
        job: None,
        created: "2026-12-27",
        checked: None,
    };
    let candidate = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\nstatus: accepted\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nUse alpha.\n",
    );
    let first = fixture
        .vault
        .record_decision(&candidate, &stamp, DecisionProvenance::Inferred)?
        .expect("record candidate");
    let repeated = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\nstatus: accepted\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nUse beta.\n",
    );
    let second = fixture
        .vault
        .record_decision(&repeated, &stamp, DecisionProvenance::Inferred)?
        .expect("record repeated candidate");

    assert_eq!(first, second);
    let stored = fs::read_to_string(first)?;
    let stored_note = Note::parse(&stored);
    assert_eq!(stored_note.status(), Some("proposed"));
    assert!(stored_note.body.contains("Use alpha."));
    assert!(!stored_note.body.contains("Use beta."));
    Ok(())
}

#[test]
fn owner_confirmed_decisions_are_accepted_when_filed() -> Result<()> {
    let fixture = Fixture::git();
    let stamp = Stamp {
        writer: "leader",
        job: None,
        created: "2026-12-27",
        checked: None,
    };
    let confirmed = Note::parse(
        "---\ntype: decision\nsummary: Keep beta\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nKeep beta.\n",
    );
    let path = fixture
        .vault
        .record_decision(&confirmed, &stamp, DecisionProvenance::OwnerConfirmed)?
        .expect("record confirmed decision");

    assert_eq!(
        Note::parse(&fs::read_to_string(path)?).status(),
        Some("accepted")
    );
    Ok(())
}

#[test]
fn owner_confirmation_rejects_same_summary_with_different_body() -> Result<()> {
    let fixture = Fixture::git();
    let stamp = Stamp {
        writer: "leader",
        job: None,
        created: "2026-12-27",
        checked: None,
    };
    let proposed = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nUse alpha.\n",
    );
    let path = fixture
        .vault
        .record_decision(&proposed, &stamp, DecisionProvenance::Inferred)?
        .expect("record candidate");
    let before = fs::read_to_string(&path)?;
    let different = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nUse beta instead.\n",
    );

    let error = fixture
        .vault
        .record_decision(&different, &stamp, DecisionProvenance::OwnerConfirmed)
        .expect_err("different decision must not be confirmed");

    assert!(error.to_string().contains("decision conflict"), "{error}");
    assert_eq!(fs::read_to_string(&path)?, before);
    assert_eq!(
        Note::parse(&fs::read_to_string(path)?).status(),
        Some("proposed")
    );
    Ok(())
}

#[test]
fn owner_confirmation_rejects_same_summary_with_different_scope() -> Result<()> {
    let fixture = Fixture::git();
    let stamp = Stamp {
        writer: "leader",
        job: None,
        created: "2026-12-27",
        checked: None,
    };
    let proposed = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nUse alpha.\n",
    );
    let path = fixture
        .vault
        .record_decision(&proposed, &stamp, DecisionProvenance::Inferred)?
        .expect("record candidate");
    let before = fs::read_to_string(&path)?;
    let different_scope = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\n\
         date: 2026-12-27\nsources: [session]\nby: owner\nscope: room\n---\n\
         ## Decision\nUse alpha.\n",
    );

    let error = fixture
        .vault
        .record_decision(
            &different_scope,
            &stamp,
            DecisionProvenance::OwnerConfirmed,
        )
        .expect_err("different scope must not be confirmed");

    assert!(error.to_string().contains("decision conflict"), "{error}");
    assert_eq!(fs::read_to_string(&path)?, before);
    assert_eq!(
        Note::parse(&fs::read_to_string(path)?).status(),
        Some("proposed")
    );
    Ok(())
}

#[test]
fn inferred_decisions_do_not_replace_owner_confirmed_decisions() -> Result<()> {
    let fixture = Fixture::git();
    let stamp = Stamp {
        writer: "leader",
        job: None,
        created: "2026-12-27",
        checked: None,
    };
    let inferred = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nUse alpha.\n",
    );
    let path = fixture
        .vault
        .record_decision(&inferred, &stamp, DecisionProvenance::Inferred)?
        .expect("record candidate");
    let proposed = fs::read_to_string(&path)?;
    fixture
        .vault
        .record_decision(&inferred, &stamp, DecisionProvenance::OwnerConfirmed)?
        .expect("confirm candidate");

    let later_inference = Note::parse(
        "---\ntype: decision\nsummary: Use alpha\n\
         date: 2026-12-27\nsources: [session]\nby: owner\n---\n\
         ## Decision\nUse beta instead.\n",
    );
    let repeated = fixture
        .vault
        .record_decision(&later_inference, &stamp, DecisionProvenance::Inferred)?
        .expect("record later inference");

    assert_eq!(path, repeated);
    let stored = fs::read_to_string(path)?;
    let stored_note = Note::parse(&stored);
    assert_eq!(stored_note.status(), Some("accepted"));
    assert!(stored_note.body.contains("Use alpha."));
    assert!(!stored_note.body.contains("Use beta instead."));
    assert_eq!(
        stored,
        proposed.replacen("\nstatus: proposed\n", "\nstatus: accepted\n", 1)
    );
    Ok(())
}

#[test]
fn code_never_writes_into_a_note_without_writer() {
    let fixture = Fixture::git();
    let user_plain = "lembrar: ver depois\n";
    let user_front = "---\ntype: how\nsummary: mine\nstatus: active\n---\nMine.\n";
    fixture.write_note("user/ideias.md", user_plain);
    fixture.write_note("knowledge/mine.md", user_front);
    for (path, before) in [
        ("user/ideias.md", user_plain),
        ("knowledge/mine.md", user_front),
    ] {
        let error = fixture
            .vault
            .change_note(NoteActor::Leader("leader"), path, NoteChange::Ok)
            .expect_err("refused");
        if path.starts_with("knowledge/") {
            assert!(error.to_string().contains("belongs to the user"), "{error}");
        }
        assert_eq!(
            fs::read_to_string(fixture.vault.root().join(path)).expect("read"),
            before
        );
    }
    assert!(
        fixture
            .vault
            .change_note(NoteActor::Leader("leader"), "../x.md", NoteChange::Ok)
            .is_err()
    );
}

#[test]
fn needle_windows_follow_indentation_and_prose() {
    let code = [
        "impl Thing {",
        "    fn reap(&self) {",
        "        let a = 1;",
        "",
        "        let b = 2;",
        "    }",
        "    fn other(&self) {}",
        "}",
    ];
    assert_eq!(needle_window(&code, "fn reap", false), Some(1..5));
    assert_eq!(needle_window(&code, "impl Thing", false), Some(0..7));
    assert_eq!(needle_window(&code, "fn other", false), Some(6..7));
    assert_eq!(needle_window(&code, "missing", false), None);

    let long: Vec<String> = std::iter::once("fn big() {".to_owned())
        .chain((0..100).map(|i| format!("    line {i}")))
        .chain(std::iter::once("}".to_owned()))
        .collect();
    let long: Vec<&str> = long.iter().map(String::as_str).collect();
    assert_eq!(needle_window(&long, "fn big", false), Some(0..WINDOW_LINES));

    let prose = [
        "# Title",
        "Intro line.",
        "## Setup",
        "Step one.",
        "",
        "Step two.",
        "### Detail",
        "More.",
        "## Next",
        "A paragraph",
        "goes on.",
        "",
        "Another.",
    ];
    assert_eq!(needle_window(&prose, "## Setup", true), Some(2..8));
    assert_eq!(needle_window(&prose, "A paragraph", true), Some(9..11));
}

#[test]
fn thresholds_are_twenty_lines_or_a_tenth() {
    assert_eq!(threshold(0), 20);
    assert_eq!(threshold(200), 20);
    assert_eq!(threshold(309), 31);
    assert_eq!(threshold(1000), 100);
}

#[test]
fn a_note_checked_at_head_is_fresh() {
    let fixture = Fixture::git();
    // Changes before `checked` (the note's own job) never flag it.
    fixture.write("src/lib.rs", &edit_filler(&source(), 100));
    let head = fixture.commit_all("Job lands");
    fixture.write_note(
        "knowledge/file.md",
        &agent_note("trap", "src/lib.rs", &head),
    );
    fixture.write_note(
        "knowledge/needle.md",
        &agent_note("trap", "src/lib.rs#fn alpha", &head),
    );
    fixture.write_note("knowledge/folder.md", &agent_note("trap", "src/", &head));
    for note in [
        "knowledge/file.md",
        "knowledge/needle.md",
        "knowledge/folder.md",
    ] {
        assert_eq!(
            fixture.state("src/lib.rs", note),
            Some(Staleness::Fresh),
            "{note}"
        );
    }
}

#[test]
fn file_anchors_drift_below_the_threshold() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    fixture.write_note(
        "knowledge/file.md",
        &agent_note("trap", "src/lib.rs", &head),
    );
    let note = "knowledge/file.md";
    // 309 lines: the threshold is 31 changed lines. An edited line counts once.
    fixture.write("src/lib.rs", &edit_filler(&source(), 30));
    assert_eq!(fixture.state("src/lib.rs", note), Some(Staleness::Drift));
    fixture.write("src/lib.rs", &edit_filler(&source(), 31));
    assert_eq!(
        fixture.state("src/lib.rs", note),
        Some(Staleness::MaybeOutdated)
    );
    // Committed changes count the same as uncommitted ones.
    fixture.write("src/lib.rs", &edit_filler(&source(), 5));
    fixture.commit_all("Small edit");
    assert_eq!(fixture.state("src/lib.rs", note), Some(Staleness::Drift));
    // The drift flag is not worth showing outside the app.
    assert!(!Staleness::Drift.is_stale());
    assert!(Staleness::MaybeOutdated.is_stale());
}

#[test]
fn needle_anchors_flag_only_their_window() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    let note = "knowledge/needle.md";
    fixture.write_note(note, &agent_note("trap", "src/lib.rs#fn alpha", &head));
    // Edits outside the window, however large, leave it fresh.
    let outside = edit_filler(&source(), 200).replace("let c = 3;", "let c = 4;");
    fixture.write("src/lib.rs", &outside);
    assert_eq!(fixture.state("src/lib.rs", note), Some(Staleness::Fresh));
    // One edited line inside the window is enough.
    fixture.write("src/lib.rs", &source().replace("let b = 2;", "let b = 5;"));
    assert_eq!(
        fixture.state("src/lib.rs", note),
        Some(Staleness::MaybeOutdated)
    );
    // The needle gone, or the file gone, loses the anchor.
    fixture.write("src/lib.rs", &source().replace("fn alpha", "fn gamma"));
    assert_eq!(
        fixture.state("src/lib.rs", note),
        Some(Staleness::AnchorLost)
    );
    fs::remove_file(fixture.workspace.join("src/lib.rs")).expect("remove");
    assert_eq!(
        fixture.state("src/lib.rs", note),
        Some(Staleness::AnchorLost)
    );
}

#[test]
fn folder_anchors_cover_everything_under_them() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    let note = "knowledge/folder.md";
    fixture.write_note(note, &agent_note("how", "src/", &head));
    // Listed for any file under the folder, and for the folder or the workspace.
    assert_eq!(fixture.listed("src/deep/new.rs"), [note]);
    assert_eq!(fixture.listed("src"), [note]);
    assert_eq!(fixture.listed(""), [note]);
    assert!(fixture.listed("app/x.rs").is_empty());
    assert!(fixture.listed("srcx/lib.rs").is_empty());
    // A new file counts whole: 3 lines is drift, 40 is past the threshold.
    fixture.write("src/small.rs", "a\nb\nc\n");
    assert_eq!(fixture.state("src/lib.rs", note), Some(Staleness::Drift));
    fixture.write("src/big.rs", &"x\n".repeat(40));
    assert_eq!(
        fixture.state("src/lib.rs", note),
        Some(Staleness::MaybeOutdated)
    );
    fs::remove_dir_all(fixture.workspace.join("src")).expect("remove");
    assert_eq!(fixture.state("src", note), Some(Staleness::AnchorLost));
}

#[test]
fn renamed_anchors_are_followed() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    let note = "knowledge/needle.md";
    fixture.write_note(note, &agent_note("trap", "src/lib.rs#fn alpha", &head));
    fixture.git_ok(&["mv", "src/lib.rs", "src/core.rs"]);
    fixture.commit_all("Rename");
    assert_eq!(fixture.state("src/core.rs", note), Some(Staleness::Fresh));
    assert_eq!(fixture.listed("src/lib.rs"), [note]);
    let index = fixture.index();
    let anchor = &index.notes[note].anchors[0];
    assert_eq!(anchor.current.as_deref(), Some("src/core.rs"));
    // An edit in the window at the new place still counts.
    fixture.write(
        "src/core.rs",
        &fixture
            .read("src/core.rs")
            .replace("let a = 1;", "let a = 9;"),
    );
    assert_eq!(
        fixture.state("src/core.rs", note),
        Some(Staleness::MaybeOutdated)
    );
}

#[test]
fn notes_without_a_checked_commit_are_unknown() {
    let fixture = Fixture::git();
    fixture.write_note(
        "user/anchored.md",
        "---\npaths: [src/lib.rs]\n---\nMy note about lib.\n",
    );
    assert_eq!(
        fixture.state("src/lib.rs", "user/anchored.md"),
        Some(Staleness::Unknown)
    );
}

#[test]
fn projects_without_git_compare_with_hashes() {
    let fixture = Fixture::plain();
    // A note roomia did not file has no baseline.
    fixture.write_note(
        "knowledge/by-hand.md",
        &agent_note("trap", "src/lib.rs", "abc1"),
    );
    assert_eq!(
        fixture.state("src/lib.rs", "knowledge/by-hand.md"),
        Some(Staleness::Unknown)
    );
    let stamp = Stamp {
        writer: "codex",
        job: None,
        created: "2026-12-05",
        checked: None,
    };
    let needle = fixture
        .vault
        .file(
            &Note::parse(
                "---\ntype: trap\nsummary: Alpha sets b\npaths: [src/lib.rs#fn alpha]\n---\n",
            ),
            &stamp,
        )
        .expect("file needle note");
    let whole = fixture
        .vault
        .file(
            &Note::parse("---\ntype: how\nsummary: Lib layout\npaths: [src/lib.rs]\n---\n"),
            &stamp,
        )
        .expect("file whole note");
    assert_eq!(fixture.state("src/lib.rs", &needle), Some(Staleness::Fresh));
    assert_eq!(fixture.state("src/lib.rs", &whole), Some(Staleness::Fresh));

    fixture.write("src/lib.rs", &source().replace("let c = 3;", "let c = 4;"));
    assert_eq!(fixture.state("src/lib.rs", &needle), Some(Staleness::Fresh));
    assert_eq!(fixture.state("src/lib.rs", &whole), Some(Staleness::Drift));

    fixture.write("src/lib.rs", &source().replace("let b = 2;", "let b = 5;"));
    assert_eq!(
        fixture.state("src/lib.rs", &needle),
        Some(Staleness::MaybeOutdated)
    );
    fixture.write(
        "src/lib.rs",
        &format!("{}{}", source(), "// more\n".repeat(40)),
    );
    assert_eq!(
        fixture.state("src/lib.rs", &whole),
        Some(Staleness::MaybeOutdated)
    );
    fs::remove_file(fixture.workspace.join("src/lib.rs")).expect("remove");
    assert_eq!(
        fixture.state("src/lib.rs", &whole),
        Some(Staleness::AnchorLost)
    );
    // No git, no cache.
    assert!(fixture.index().cache.key.is_none());
}

#[test]
fn listing_skips_retired_notes_and_ranks_by_type() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    let with = |kind: &str, paths: &str, status: &str, extra: &str| {
        format!(
            "---\ntype: {kind}\nsummary: s\npaths: [{paths}]\n{extra}status: {status}\n\
             writer: codex\ncreated: 2026-12-01\nchecked: {head}\n---\n"
        )
    };
    let notes = [
        (
            "knowledge/how.md",
            with("how", "src/lib.rs", "active", "supersedes: old\n"),
        ),
        ("knowledge/old.md", with("how", "src/lib.rs", "active", "")),
        (
            "open/issue.md",
            with("issue", "src/lib.rs", "open", "kind: bug\n"),
        ),
        (
            "decisions/decision.md",
            with("decision", "src/lib.rs", "accepted", ""),
        ),
        (
            "knowledge/trap-folder.md",
            with("trap", "src/", "active", ""),
        ),
        (
            "knowledge/trap.md",
            with("trap", "src/lib.rs", "active", ""),
        ),
        (
            "decisions/scoped.md",
            with("rule", "src/", "accepted", "scope: room\n"),
        ),
        (
            "knowledge/wrong.md",
            with("trap", "src/lib.rs", "wrong", ""),
        ),
        (
            "knowledge/outdated.md",
            with("trap", "src/lib.rs", "outdated", ""),
        ),
        (
            "knowledge/superseded.md",
            with("trap", "src/lib.rs", "superseded", ""),
        ),
        (
            "decisions/proposed.md",
            with("decision", "src/lib.rs", "proposed", ""),
        ),
        (
            "decisions/rejected.md",
            with("decision", "src/lib.rs", "rejected", ""),
        ),
        ("open/done.md", with("issue", "src/lib.rs", "done", "")),
        (
            "open/dropped.md",
            with("issue", "src/lib.rs", "dropped", ""),
        ),
        ("log/2026-12-05.md", with("job", "src/lib.rs", "merged", "")),
        ("knowledge/elsewhere.md", with("trap", "app/", "active", "")),
        ("user/plain.md", "no paths here\n".to_owned()),
        (
            "user/anchored.md",
            "---\npaths: [src/lib.rs]\n---\nMine.\n".to_owned(),
        ),
    ];
    for (path, text) in &notes {
        fixture.write_note(path, text);
    }
    assert_eq!(
        fixture.listed("src/lib.rs"),
        [
            "decisions/scoped.md",
            "knowledge/trap.md",
            "knowledge/trap-folder.md",
            "decisions/decision.md",
            "open/issue.md",
            "knowledge/how.md",
            "user/anchored.md",
        ]
    );
    // Fresh before stale within a type.
    fixture.write_note(
        "knowledge/trap.md",
        &with("trap", "src/lib.rs#fn alpha", "active", ""),
    );
    fixture.write_note(
        "knowledge/trap-2.md",
        &with("trap", "src/lib.rs#fn beta", "active", ""),
    );
    fixture.write("src/lib.rs", &source().replace("let a = 1;", "let a = 9;"));
    let found = fixture.vault.notes("src/lib.rs").expect("notes");
    let traps: Vec<(&str, Staleness)> = found
        .iter()
        .filter(|found| found.kind() == "trap")
        .map(|found| (found.path.as_str(), found.state))
        .collect();
    assert_eq!(
        traps,
        [
            ("knowledge/trap-2.md", Staleness::Fresh),
            ("knowledge/trap.md", Staleness::MaybeOutdated),
            // One edited line under the folder.
            ("knowledge/trap-folder.md", Staleness::Drift),
        ]
    );
    let user = found
        .iter()
        .find(|found| found.path == "user/anchored.md")
        .expect("user note");
    assert_eq!(user.kind(), "note");
    assert_eq!(user.summary(), "Mine.");
}

#[test]
fn the_index_keeps_writers_and_caches_by_head_and_changes() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    let note = "knowledge/file.md";
    fixture.write_note(note, &agent_note("trap", "src/lib.rs", &head));
    fixture
        .vault
        .commit("codex", "File a note")
        .expect("commit");
    assert_eq!(fixture.state("src/lib.rs", note), Some(Staleness::Fresh));
    let index = fixture.index();
    let entry = &index.notes[note];
    assert_eq!(entry.last_writer.as_deref(), Some("codex"));
    assert_eq!(entry.writer.as_deref(), Some("codex"));
    assert_eq!(entry.checked.as_deref(), Some(head.as_str()));
    let key = index.cache.key.clone().expect("cache key");
    assert!(key.starts_with(&format!("{head}:")), "{key}");

    // While HEAD and the uncommitted changes stay the same, the cached state is used.
    let mut planted = fixture.index();
    planted.cache.states.insert(
        note.to_owned(),
        Cached {
            anchors: planted.notes[note].anchors_key(),
            state: Staleness::AnchorLost,
        },
    );
    fs::write(
        fixture.room.join("vault-index.json"),
        serde_json::to_vec(&planted).expect("json"),
    )
    .expect("write index");
    assert_eq!(
        fixture.state("src/lib.rs", note),
        Some(Staleness::AnchorLost)
    );
    // Any edit in the project changes the key and the state is computed again.
    fixture.write("src/other.rs", "fn other() {}\n");
    assert_eq!(fixture.state("src/lib.rs", note), Some(Staleness::Fresh));
    assert_ne!(fixture.index().cache.key, Some(key));

    // Notes that disappear leave the index.
    fs::remove_file(fixture.vault.root().join(note)).expect("remove");
    assert!(fixture.listed("src/lib.rs").is_empty());
    assert!(fixture.index().notes.is_empty());
}

#[test]
fn pointers_golden_with_matches_stale_and_cap_of_five() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    let write = |rel: &str, kind: &str, status: &str, paths: &str, extra: &str, summary: &str| {
        fixture.write_note(
            rel,
            &format!(
                "---\ntype: {kind}\nsummary: {summary}\npaths: [{paths}]\nstatus: {status}\n\
                 writer: codex\ncreated: 2026-12-05\nchecked: {head}\n{extra}---\n"
            ),
        );
    };
    write(
        "decisions/r1.md",
        "rule",
        "accepted",
        "",
        "scope: room\n",
        "Never put secrets in notes.",
    );
    write(
        "knowledge/trap-stale.md",
        "trap",
        "active",
        "src/lib.rs#fn alpha",
        "",
        "Alpha must stay pure.",
    );
    write(
        "knowledge/trap-folder.md",
        "trap",
        "active",
        "src/",
        "",
        "Folder trap comes after exact.",
    );
    write(
        "decisions/d1.md",
        "decision",
        "accepted",
        "src/lib.rs",
        "",
        "Keep alpha small.",
    );
    write(
        "open/i1.md",
        "issue",
        "open",
        "src/lib.rs",
        "kind: bug\n",
        "Alpha panics on empty.",
    );
    write(
        "knowledge/h1.md",
        "how",
        "active",
        "src/lib.rs",
        "",
        "Run cargo test.",
    );
    // Sixth path match should be dropped by the cap of 5.
    write(
        "knowledge/h2.md",
        "how",
        "active",
        "src/",
        "",
        "Extra how dropped by cap.",
    );

    // Edit alpha window so trap-stale becomes MaybeOutdated.
    fixture.write("src/lib.rs", &source().replace("let a = 1;", "let a = 9;"));

    let pointers = fixture
        .vault
        .pointers("Update src/lib.rs", &["src/lib.rs".to_owned()])
        .expect("pointers");
    let expected = "\
Vault (open a note only if it matters; run `roomia vault notes PATH` before editing outside these paths):
- rule decisions/r1.md: Never put secrets in notes.
- trap knowledge/trap-stale.md: Alpha must stay pure. [maybe outdated: roomia note ok trap-stale if still true]
- trap knowledge/trap-folder.md: Folder trap comes after exact.
- decision decisions/d1.md: Keep alpha small.
- issue open/i1.md: Alpha panics on empty.
- how knowledge/h1.md: Run cargo test.";
    assert_eq!(pointers.block, expected);
    assert_eq!(pointers.lines, 6);
    assert_eq!(pointers.stale, 1);
    assert_eq!(
        pointers.shown,
        [
            "decisions/r1.md",
            "knowledge/trap-stale.md",
            "knowledge/trap-folder.md",
            "decisions/d1.md",
            "open/i1.md",
            "knowledge/h1.md",
        ]
    );
}

#[test]
fn pointers_with_no_match_and_keys_fill_remaining_slots() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    let empty = fixture
        .vault
        .pointers("Refactor something unrelated", &[])
        .expect("empty pointers");
    assert_eq!(empty.block, "");
    assert_eq!(empty.lines, 0);
    assert_eq!(empty.tokens, 0);

    // Key match fills remaining slots under 5; user notes without paths are excluded.
    fixture.write_note(
        "knowledge/queue-trap.md",
        &format!(
            "---\ntype: trap\nsummary: Hold no lock across merge.\nkeys: [merge-queue]\n\
             status: active\nwriter: codex\ncreated: 2026-12-05\nchecked: {head}\n---\n"
        ),
    );
    fixture.write_note("user/no-paths.md", "merge-queue personal reminder\n");
    let pointers = fixture
        .vault
        .pointers("Investigate the merge-queue deadlock", &[])
        .expect("key pointers");
    assert_eq!(pointers.shown, ["knowledge/queue-trap.md"]);
    assert!(
        pointers
            .block
            .contains("- trap knowledge/queue-trap.md: Hold no lock across merge.")
    );
}

#[test]
fn room_rule_cap_of_three_enforced_at_write() {
    let fixture = Fixture::git();
    for n in 1..=3 {
        let filed = fixture
            .vault
            .new_note(
                NoteActor::Leader("leader"),
                NoteType::Rule,
                &format!("Room rule number {n}"),
                None,
                Some("room"),
            )
            .expect("rule under cap");
        assert!(filed.is_some());
    }
    let err = fixture
        .vault
        .new_note(
            NoteActor::Leader("leader"),
            NoteType::Rule,
            "Fourth room rule",
            None,
            Some("room"),
        )
        .expect_err("fourth room rule must fail");
    assert!(err.to_string().contains("3 standing rules"), "{err}");

    // Retiring one frees a slot.
    fixture
        .vault
        .change_note(
            NoteActor::User,
            "room-rule-number-1",
            NoteChange::Mark {
                status: "outdated".into(),
                reason: None,
            },
        )
        .expect("retire");
    assert!(
        fixture
            .vault
            .new_note(
                NoteActor::Leader("leader"),
                NoteType::Rule,
                "Fourth room rule",
                None,
                Some("room"),
            )
            .is_ok()
    );
    assert!(
        fixture
            .vault
            .change_note(
                NoteActor::Leader("leader"),
                "room-rule-number-1",
                NoteChange::Status("accepted".into()),
            )
            .is_err()
    );
}

#[test]
fn a_batch_accept_moves_three_proposed_decisions() -> Result<()> {
    let fixture = Fixture::git();
    let vault = &fixture.vault;
    for name in ["one", "two", "three"] {
        fixture.write_note(
            &format!("decisions/{name}.md"),
            &format!(
                "---\ntype: decision\nsummary: D {name}\nwriter: chair\nstatus: proposed\n---\nD.\n"
            ),
        );
    }
    vault.commit("chair", "File notes")?;
    assert_eq!(vault.proposed_decisions_count()?, 3);
    for name in ["one", "two", "three"] {
        vault.change_note(
            NoteActor::Leader("leader"),
            name,
            NoteChange::Status("accepted".into()),
        )?;
    }
    assert_eq!(vault.proposed_decisions_count()?, 0);
    for name in ["one", "two", "three"] {
        let text = fs::read_to_string(vault.root().join(format!("decisions/{name}.md")))?;
        assert!(text.contains("status: accepted"), "{name}: {text}");
    }
    Ok(())
}

#[test]
fn accepting_a_decision_changes_only_its_status_line() -> Result<()> {
    let fixture = Fixture::git();
    let vault = &fixture.vault;
    let path = "decisions/use-alpha.md";
    let body = "# Use alpha\n\nKeep the existing callers.\n\n```yaml\nstatus: proposed\n```\n";
    let original = format!(
        "---\ntype: decision\nsummary: Use alpha\nwriter: chair\nstatus: proposed\n---\n{body}"
    );
    fixture.write_note(path, &original);
    vault.commit("chair", "File note")?;

    vault.change_note(
        NoteActor::Leader("leader"),
        "use-alpha",
        NoteChange::Status("accepted".into()),
    )?;

    let updated = fs::read_to_string(vault.root().join(path))?;
    assert_eq!(Note::parse(&updated).body, body);
    assert_eq!(
        updated,
        original.replacen("\nstatus: proposed\n", "\nstatus: accepted\n", 1)
    );
    Ok(())
}

#[test]
fn leader_status_and_user_copy_and_delete_are_committed() -> Result<()> {
    let fixture = Fixture::git();
    let vault = &fixture.vault;
    let decision = "---\ntype: decision\nsummary: Use alpha\nwriter: chair\nstatus: proposed\n---\nUse alpha.\n";
    fixture.write_note("decisions/use-alpha.md", decision);
    fixture.write_note(
        "open/fix-alpha.md",
        "---\ntype: issue\nwriter: chair\nstatus: open\n---\nFix alpha.\n",
    );
    vault.commit("chair", "File notes")?;

    let leader = NoteActor::Leader("lead-account");
    let agent = NoteActor::Agent {
        writer: "chair",
        job: "test1",
    };
    assert!(
        vault
            .change_note(agent, "use-alpha", NoteChange::Edit(decision.into()))
            .is_err()
    );
    vault.prepare_draft("test1")?;
    let other = NoteActor::Agent {
        writer: "other",
        job: "test1",
    };
    assert!(
        vault
            .change_note(other, "use-alpha", NoteChange::Edit(decision.into()))
            .is_err()
    );
    vault.change_note(
        agent,
        "use-alpha",
        NoteChange::Edit(decision.replace("Use alpha.\n", "Use alpha in callers.\n")),
    )?;
    assert_eq!(
        fs::read_to_string(vault.root().join("decisions/use-alpha.md"))?,
        decision
    );
    assert!(
        vault
            .change_note(
                NoteActor::User,
                "use-alpha",
                NoteChange::Status("accepted".into())
            )
            .is_err()
    );
    assert!(
        vault
            .change_note(leader, "fix-alpha", NoteChange::Status("accepted".into()))
            .is_err()
    );
    vault.change_note(leader, "use-alpha", NoteChange::Status("accepted".into()))?;
    vault.change_note(leader, "fix-alpha", NoteChange::Status("done".into()))?;
    assert_eq!(
        Note::parse(&fs::read_to_string(
            vault.root().join("decisions/use-alpha.md")
        )?)
        .status(),
        Some("accepted")
    );
    assert_eq!(
        Note::parse(&fs::read_to_string(vault.root().join("open/fix-alpha.md"))?).status(),
        Some("done")
    );

    assert!(vault.copy_note(agent, "use-alpha", None).is_err());
    assert!(vault.delete_note(leader, "use-alpha").is_err());
    let copy = vault
        .copy_note(NoteActor::User, "use-alpha", Some("My edited copy.\n"))?
        .context("copy")?;
    let copy = Note::parse(&fs::read_to_string(copy)?);
    assert!(copy.belongs_to_user());
    assert_eq!(copy.field("copied_from"), Some("decisions/use-alpha.md"));
    assert_eq!(copy.body, "My edited copy.\n");
    let trash = vault
        .delete_note(NoteActor::User, "use-alpha")?
        .context("trash")?;
    assert!(trash.starts_with(vault.root().join(".trash")));
    assert!(!vault.root().join("decisions/use-alpha.md").exists());
    assert_eq!(
        Note::parse(&fs::read_to_string(trash)?).status(),
        Some("accepted")
    );
    vault.save_user_note(NoteActor::User, "user/personal.md", "Personal text.\n")?;
    assert_eq!(
        fs::read_to_string(vault.root().join("user/personal.md"))?,
        "Personal text.\n"
    );
    Ok(())
}

#[test]
fn audit_preserves_both_versions_of_a_dirty_authored_note_and_the_user_index() -> Result<()> {
    let fixture = Fixture::plain();
    let vault = &fixture.vault;
    let authored = "knowledge/target.md";
    let personal = "knowledge/personal.md";
    let original = "---\nwriter: chair\n---\nOriginal.\n";
    fixture.write_note(authored, original);
    fixture.write_note(personal, "Mine.\n");
    vault.commit("user", "Seed the vault")?;
    fixture.write_note(authored, "---\nwriter: chair\n---\nStaged.\n");
    fixture.write_note(personal, "My staged text.\n");
    vault.git(&["add", "--", authored, personal])?;
    fixture.write_note(authored, "Unstaged and writer removed.\n");
    let user_text = "---\nwriter: my pen name\n---\nMy unsaved text.\n";
    fixture.write_note(personal, user_text);
    vault.audit_after_job("chair1")?;

    let quarantine = fixture.room.join("vault-quarantine");
    assert_eq!(
        fs::read_to_string(quarantine.join("target.md"))?,
        "Unstaged and writer removed.\n"
    );
    assert_eq!(
        fs::read_to_string(quarantine.join("target-2.md"))?,
        "---\nwriter: chair\n---\nStaged.\n"
    );
    assert_eq!(fs::read_to_string(vault.root().join(authored))?, original);
    assert_eq!(fs::read_to_string(vault.root().join(personal))?, user_text);
    let staged = output(vault.vault_git().args(["show", &format!(":{personal}")]))
        .context("missing index entry")?;
    assert_eq!(staged, b"My staged text.\n");
    Ok(())
}

#[test]
fn adding_a_comment_preserves_frontmatter_and_other_sections_byte_for_byte() -> Result<()> {
    let fixture = Fixture::plain();
    let path = "knowledge/raw.md";
    let before = "---\r\nwriter: chair\r\n# keep this comment\r\nkeys: [one, two]\r\n---\r\n\
                  ```md\r\n## Comments\r\n```\r\n\r\n## Comments\r\n- Previous comment.\r\n";
    let after = "## References\r\nLeave this alone.\r\n";
    fixture.write_note(path, &format!("{before}{after}"));
    fixture.vault.commit("chair", "File the note")?;
    fixture.vault.change_note(
        NoteActor::User,
        path,
        NoteChange::Comment("New comment.\nOne line.".into()),
    )?;
    let text = fs::read_to_string(fixture.vault.root().join(path))?;
    let added = text
        .strip_prefix(before)
        .and_then(|text| text.strip_suffix(after))
        .context("original bytes changed")?;
    assert!(added.ends_with("user: New comment. One line.\r\n\r\n"));
    Ok(())
}

#[test]
fn misses_and_metrics_stats_thresholds() {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    fixture.write_note(
        "knowledge/alpha.md",
        &agent_note("trap", "src/lib.rs", &head),
    );
    fixture.write_note(
        "knowledge/own-job.md",
        &format!(
            "---\ntype: trap\nsummary: Own note\npaths: [src/lib.rs]\nstatus: active\n\
             writer: codex\njob: job1\nchecked: {head}\n---\n"
        ),
    );
    let misses = fixture
        .vault
        .misses(&["src/lib.rs".to_owned()], &[], "job1")
        .expect("misses");
    assert_eq!(misses, 1);
    let no_misses = fixture
        .vault
        .misses(
            &["src/lib.rs".to_owned()],
            &["knowledge/alpha.md".to_owned()],
            "job1",
        )
        .expect("no misses");
    assert_eq!(no_misses, 0);

    let now = chrono::Utc::now().fixed_offset();
    super::metrics::append_metric(
        &fixture.room,
        &super::metrics::JobMetric {
            job: "j1".into(),
            at: now,
            lines: 2,
            tokens: 60,
            stale: 1,
            stale_share: 0.5,
            shown: vec!["knowledge/a.md".into(), "knowledge/b.md".into()],
            misses: 1,
            draft_filled: Some(false),
            struggle: true,
        },
    )
    .expect("append metric");
    let stats = super::metrics::load_stats(&fixture.room).expect("load stats");
    let formatted = super::metrics::format_stats(&stats);
    assert!(formatted.contains("Vault metrics (1 jobs):"), "{formatted}");
    assert!(formatted.contains("misses above 10%"), "{formatted}");
    assert!(formatted.contains("stale above 30%"), "{formatted}");
    assert!(
        formatted.contains("struggling empty drafts above 50%"),
        "{formatted}"
    );
}

#[test]
fn lint_passes_a_connected_vault() {
    let fixture = Fixture::plain();
    fixture.write_note(
        "index.md",
        "---\nwriter: roomia\n---\n# Vault\n\nStart at [[knowledge/a]].\n",
    );
    fixture.write_note(
        "knowledge/a.md",
        "---\ntype: how\nsummary: Note A\nstatus: active\nwriter: codex\n---\n\
         About A. See [[knowledge/b]] and [[index]].\n",
    );
    fixture.write_note(
        "knowledge/b.md",
        "---\ntype: trap\nsummary: Note B\nstatus: active\nwriter: codex\n---\n\
         About B. See [[knowledge/a]].\n",
    );
    let report = fixture.vault.lint().expect("lint");
    assert!(report.broken_links.is_empty(), "{:?}", report.broken_links);
    assert!(report.orphans.is_empty(), "{:?}", report.orphans);
    assert!(report.uncited.is_empty(), "{:?}", report.uncited);
    assert!(report.duplicates.is_empty(), "{:?}", report.duplicates);
    assert!(
        report.missing_summary.is_empty(),
        "{:?}",
        report.missing_summary
    );
    assert_eq!(report.components, 1);
    assert!(report.smaller_components.is_empty());
    assert!(!report.failed());
}

#[test]
fn lint_counts_link_components() {
    let fixture = Fixture::plain();
    fixture.write_note("index.md", "# Vault\n\n[[knowledge/a]]\n");
    fixture.write_note("knowledge/a.md", "See [[knowledge/b]].\n");
    fixture.write_note("knowledge/b.md", "See [[knowledge/a]].\n");
    fixture.write_note("knowledge/isle-a.md", "Only [[knowledge/isle-b]].\n");
    fixture.write_note("knowledge/isle-b.md", "Only [[knowledge/isle-a]].\n");
    let report = fixture.vault.lint().expect("lint");
    assert_eq!(report.components, 2);
    assert_eq!(
        report.smaller_components,
        vec![vec![
            "knowledge/isle-a.md".to_owned(),
            "knowledge/isle-b.md".to_owned()
        ]]
    );
    assert!(report.failed());
}

#[test]
fn lint_reports_broken_links() {
    let fixture = Fixture::plain();
    fixture.write_note("index.md", "# Vault\n\n[[knowledge/a]]\n");
    fixture.write_note(
        "knowledge/a.md",
        "Links [[knowledge/a|itself]], [[missing-note]] and [[gone#Heading]].\n",
    );
    let report = fixture.vault.lint().expect("lint");
    assert_eq!(report.broken_links.len(), 2, "{:?}", report.broken_links);
    assert!(
        report
            .broken_links
            .contains(&("knowledge/a.md".to_owned(), "missing-note".to_owned()))
    );
    assert!(
        report
            .broken_links
            .contains(&("knowledge/a.md".to_owned(), "gone".to_owned()))
    );
}

#[test]
fn lint_reports_orphans_and_uncited() {
    let fixture = Fixture::plain();
    fixture.write_note("index.md", "# Vault\n\n[[knowledge/a]]\n");
    fixture.write_note("knowledge/a.md", "See [[index]].\n");
    fixture.write_note("knowledge/lonely.md", "No links here.\n");
    let report = fixture.vault.lint().expect("lint");
    let lonely = "knowledge/lonely.md".to_owned();
    assert!(report.orphans.contains(&lonely), "{:?}", report.orphans);
    assert!(report.uncited.contains(&lonely), "{:?}", report.uncited);
}

#[test]
fn lint_resolves_aliases_case_insensitively() {
    let fixture = Fixture::plain();
    fixture.write_note("index.md", "# Vault\n\n[[knowledge/a]]\n");
    fixture.write_note(
        "knowledge/a.md",
        "---\ntype: how\nsummary: Alpha\n---\nSee [[old-b]] and [[knowledge/b#Details]].\n",
    );
    fixture.write_note(
        "knowledge/b.md",
        "---\ntype: trap\nsummary: Beta\naliases: [Old-B]\n---\nSee [[index]].\n",
    );
    let report = fixture.vault.lint().expect("lint");
    assert!(report.broken_links.is_empty(), "{:?}", report.broken_links);
    assert!(!report.uncited.contains(&"knowledge/b.md".to_owned()));
    assert_eq!(report.components, 1);
}

#[test]
fn lint_prefers_titles_and_keeps_paths_in_their_folder() {
    let fixture = Fixture::plain();
    fixture.write_note(
        "index.md",
        "# Vault\n\n[[Chair]] [[knowledge/Chair\\|seat]] [[files/Chair]]\n",
    );
    fixture.write_note("archive.md", "---\naliases: [Chair]\n---\nNothing.\n");
    fixture.write_note("concepts/Chair.md", "Nothing.\n");
    fixture.write_note("knowledge/Chair.md", "Nothing.\n");
    let report = fixture.vault.lint().expect("lint");
    assert_eq!(
        report.broken_links,
        [("index.md".to_owned(), "files/Chair".to_owned())]
    );
    assert!(!report.uncited.contains(&"concepts/Chair.md".to_owned()));
    assert!(!report.uncited.contains(&"knowledge/Chair.md".to_owned()));
    assert!(report.uncited.contains(&"archive.md".to_owned()));
}

#[test]
fn lint_ignores_links_in_code_and_frontmatter() {
    let fixture = Fixture::plain();
    fixture.write_note("index.md", "# Vault\n\n[[knowledge/a]]\n");
    fixture.write_note(
        "knowledge/a.md",
        "---\ntype: how\nsummary: Alpha\nnote: \"[[ghost-front]]\"\n---\n\
         Real link [[index]]. `inline [[ghost-inline]] code`.\n\
         ```\n[[ghost-fenced]]\n```\n\
         ~~~\n[[ghost-tilde]]\n~~~\n",
    );
    let report = fixture.vault.lint().expect("lint");
    assert!(report.broken_links.is_empty(), "{:?}", report.broken_links);
}

#[test]
fn lint_flags_duplicate_names_and_missing_summaries() {
    let fixture = Fixture::plain();
    fixture.write_note("index.md", "# Vault\n\n[[knowledge/a]]\n");
    fixture.write_note(
        "knowledge/a.md",
        "---\ntype: how\nsummary: Alpha\naliases: [shared]\n---\nSee [[index]].\n",
    );
    fixture.write_note(
        "knowledge/b.md",
        "---\ntype: trap\nsummary: Beta\naliases: [Shared]\n---\nSee [[knowledge/a]].\n",
    );
    fixture.write_note("knowledge/x.md", "Knowledge x.\n");
    fixture.write_note("user/x.md", "User x.\n");
    fixture.write_note("knowledge/empty.md", "---\ntype: how\n---\n");
    let report = fixture.vault.lint().expect("lint");
    assert!(
        report.duplicates.contains(&(
            "shared".to_owned(),
            vec!["knowledge/a.md".to_owned(), "knowledge/b.md".to_owned()]
        )),
        "{:?}",
        report.duplicates
    );
    assert!(
        report.duplicates.contains(&(
            "x".to_owned(),
            vec!["knowledge/x.md".to_owned(), "user/x.md".to_owned()]
        )),
        "{:?}",
        report.duplicates
    );
    assert!(
        report
            .missing_summary
            .contains(&"knowledge/empty.md".to_owned()),
        "{:?}",
        report.missing_summary
    );
}

#[test]
fn lint_never_writes_and_skips_drafts() {
    let fixture = Fixture::plain();
    fixture.write_note("index.md", "# Vault\n\n[[knowledge/a]]\n");
    fixture.write_note("knowledge/a.md", "See [[index]].\n");
    fixture.write_note("user/ideias.md", "Lembrar: tela meio feia\n");
    fixture.write_note(".drafts/job1/note.md", "[[broken-draft-link]]\n");
    let user_before = fs::read(fixture.vault.root().join("user/ideias.md")).expect("user note");
    let report = fixture.vault.lint().expect("lint");
    assert!(
        !report
            .broken_links
            .iter()
            .any(|(_, target)| target == "broken-draft-link"),
        "{:?}",
        report.broken_links
    );
    assert_eq!(report.notes, 3, "{}", report.notes);
    assert_eq!(
        fs::read(fixture.vault.root().join("user/ideias.md")).expect("user note"),
        user_before
    );
    assert!(!fixture.room.join("vault-index.json").exists());
}

fn ingest_job<'a>(id: &'a str, account: &'a str, reply: &'a str) -> JobNote<'a> {
    JobNote {
        id,
        agent: "claude",
        account,
        model: None,
        effort: None,
        role: None,
        status: "merged",
        seconds: 1,
        plan: None,
        merge_commit: None,
        at: DateTime::parse_from_rfc3339("2026-12-07T10:00:00+01:00").unwrap(),
        reply,
        changes: &[],
        checked: None,
        ingest: true,
        task: "Write a note.",
        error: None,
        violation: None,
        workspace_warning: None,
        merge: None,
        chair: None,
        parent_session: None,
        plan_task: None,
        tokens: None,
        attempt: 1,
        started: DateTime::parse_from_rfc3339("2026-12-07T09:59:00+01:00").unwrap(),
        finished: DateTime::parse_from_rfc3339("2026-12-07T10:00:00+01:00").unwrap(),
        report: true,
        not_landed: false,
        conversation: None,
    }
}

#[test]
fn ingest_files_the_draft_then_relinks_older_notes_in_a_link_commit() -> Result<()> {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    fixture.write_note(
        "knowledge/older.md",
        &format!(
            "---\ntype: how\nsummary: Older note\nwriter: codex\nstatus: active\nchecked: {head}\n---\n\
             The merge queue runs one job at a time.\n"
        ),
    );
    fixture.vault.commit("codex", "Seed the vault")?;

    fixture.vault.prepare_draft("t14a")?;
    fs::write(
        fixture.vault.root().join(".drafts/t14a/note.md"),
        "---\ntype: concept\ntitle: Merge queue\nsummary: Runs finished jobs merges one at a time.\n\
         paths: auto\n---\nThe queue itself.\n",
    )?;
    fixture
        .vault
        .record_job(&ingest_job("t14a", "codex", "Done: Wrote the note."))?;

    let older = fs::read_to_string(fixture.vault.root().join("knowledge/older.md"))?;
    assert!(older.contains("[[Merge queue"), "{older}");

    // The link commit is a separate `roomia` commit carrying the Roomia-Kind: link trailer.
    let log = output(fixture.vault.vault_git().args([
        "log",
        "-3",
        "--format=%an%x01%s%x01%(trailers:key=Roomia-Kind,valueonly)",
    ]))
    .context("git log")?;
    let log = String::from_utf8(log)?;
    let mut lines = log.lines().filter(|line| !line.trim().is_empty());
    let link_commit = lines.next().context("link commit")?;
    assert!(link_commit.starts_with("roomia\u{1}"), "{link_commit}");
    assert!(link_commit.contains("Link vault notes"), "{link_commit}");
    assert!(link_commit.ends_with("\u{1}link"), "{link_commit}");
    let filed_commit = lines.next().context("file commit")?;
    assert!(filed_commit.starts_with("codex\u{1}"), "{filed_commit}");

    // last_writers skips the link commit: the note keeps its prose writer.
    fixture.listed("src/lib.rs");
    let index = fixture.index();
    assert_eq!(
        index.notes["knowledge/older.md"].last_writer.as_deref(),
        Some("codex")
    );
    Ok(())
}

#[test]
fn ingest_redacts_secret_lines_before_they_are_committed() -> Result<()> {
    let fixture = Fixture::git();
    fixture.vault.prepare_draft("t14b")?;
    fs::write(
        fixture.vault.root().join(".drafts/t14b/note.md"),
        "---\ntype: trap\nsummary: Key handling\npaths: auto\n---\n\
         The key is sk-abcdefghijklmnopqrstuvwxyz0123456789.\n",
    )?;
    let reply = "Done: noted.\nToken ghp_abcdefghijklmnopqrstuvwxyz0123456789 here.";
    fixture
        .vault
        .record_job(&ingest_job("t14b", "codex", reply))?;

    let note = fs::read_to_string(fixture.vault.root().join("knowledge/key-handling.md"))?;
    assert!(note.contains("[redacted: api-key]"), "{note}");
    assert!(!note.contains("sk-abc"), "{note}");
    let session = fs::read_to_string(
        fixture
            .vault
            .root()
            .join("sessions/2026-12/Job t14b (2026-12-07).md"),
    )?;
    assert!(session.contains("[redacted: github-token]"), "{session}");
    assert!(!session.contains("ghp_"), "{session}");
    assert!(!fixture.vault.root().join("log").exists());
    Ok(())
}

#[test]
fn record_job_writes_the_session_and_its_pages_and_nothing_in_log() -> Result<()> {
    let fixture = Fixture::git();
    // A new vault has no `log/` at all.
    assert!(!fixture.vault.root().join("log").exists());
    fixture
        .vault
        .record_job(&ingest_job("t22a", "codex", "Done: Fixed it."))?;

    let root = fixture.vault.root();
    assert!(!root.join("log").exists(), "log/ was created");
    assert!(
        root.join("sessions/2026-12/Job t22a (2026-12-07).md")
            .is_file()
    );
    let day = fs::read_to_string(root.join("bulletin/2026-12-07.md"))?;
    assert!(day.contains("[[Job t22a (2026-12-07)]]"), "{day}");
    let agent = fs::read_to_string(root.join("agents/codex.md"))?;
    assert!(agent.contains("[[Job t22a (2026-12-07)]]"), "{agent}");
    // No commit of the vault names a `log/` path.
    let names = output(
        fixture
            .vault
            .vault_git()
            .args(["log", "--name-only", "--format="]),
    )
    .context("git log")?;
    let names = String::from_utf8(names)?;
    assert!(
        !names.lines().any(|line| line.starts_with("log/")),
        "{names}"
    );
    Ok(())
}

#[test]
fn the_filed_note_is_linked_from_the_session_and_a_retry_keeps_the_link() -> Result<()> {
    let fixture = Fixture::git();
    fixture.vault.prepare_draft("t22b")?;
    fs::write(
        fixture.vault.root().join(".drafts/t22b/note.md"),
        "---\ntype: concept\ntitle: Landing order\nsummary: Jobs land one at a time.\n\
         paths: auto\n---\nThe order.\n",
    )?;
    fixture
        .vault
        .record_job(&ingest_job("t22b", "codex", "Done: Wrote the note."))?;

    let session = fixture
        .vault
        .root()
        .join("sessions/2026-12/Job t22b (2026-12-07).md");
    let text = fs::read_to_string(&session)?;
    assert_eq!(
        super::session::filed_link(&text),
        Some("Notes: [[concepts/Landing order]]"),
        "{text}"
    );
    assert!(text.contains("## Filed notes"), "{text}");

    // A merge retry records the job again with a new draft: the first note stays the only one.
    fixture.vault.prepare_draft("t22b")?;
    fs::write(
        fixture.vault.root().join(".drafts/t22b/note.md"),
        "---\ntype: concept\ntitle: Second try\nsummary: Not filed twice.\npaths: auto\n---\nNo.\n",
    )?;
    let mut retry = ingest_job("t22b", "codex", "Done: Wrote the note.");
    retry.attempt = 2;
    fixture.vault.record_job(&retry)?;
    let again = fs::read_to_string(&session)?;
    assert_eq!(
        super::session::filed_link(&again),
        Some("Notes: [[concepts/Landing order]]"),
        "{again}"
    );
    assert_eq!(again.matches("## Filed notes").count(), 1, "{again}");
    assert!(!fixture.vault.root().join("concepts/Second try.md").exists());
    assert!(!fixture.vault.root().join("log").exists());
    Ok(())
}

#[test]
fn a_not_landed_draft_is_filed_with_the_tag_and_summary_prefix() -> Result<()> {
    let fixture = Fixture::git();
    fixture.vault.prepare_draft("nl001")?;
    fs::write(
        fixture.vault.root().join(".drafts/nl001/note.md"),
        "---\ntype: trap\nsummary: Queue order\npaths: auto\n---\nThe order.\n",
    )?;
    let mut job = ingest_job("nl001", "codex", "Done: tried.\nWent wrong: it failed.");
    job.status = "failed";
    job.not_landed = true;
    fixture.vault.record_job(&job)?;

    let filed = "knowledge/not-landed-queue-order.md";
    let text = fs::read_to_string(fixture.vault.root().join(filed))?;
    let note = Note::parse(&text);
    assert_eq!(note.summary(), Some("Not landed: Queue order"), "{text}");
    assert!(note.list("tags").contains(&"not-landed"), "{text}");
    let session = fs::read_to_string(
        fixture
            .vault
            .root()
            .join("sessions/2026-12/Job nl001 (2026-12-07).md"),
    )?;
    assert!(
        session.contains("Notes: [[knowledge/not-landed-queue-order]]"),
        "{session}"
    );
    assert!(!fixture.vault.root().join(".drafts/nl001/note.md").exists());
    Ok(())
}

#[test]
fn an_untouched_not_landed_draft_is_dropped() -> Result<()> {
    let fixture = Fixture::git();
    fixture.vault.prepare_draft("nl002")?;
    let mut job = ingest_job("nl002", "codex", "Done: tried.\nWent wrong: it failed.");
    job.status = "failed";
    job.not_landed = true;
    fixture.vault.record_job(&job)?;

    let filed: Vec<_> = fs::read_dir(fixture.vault.root().join("knowledge"))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
        .collect();
    assert!(filed.is_empty(), "{filed:?}");
    assert!(!fixture.vault.root().join(".drafts/nl002/note.md").exists());
    Ok(())
}

#[test]
fn a_landed_draft_is_filed_without_the_not_landed_mark() -> Result<()> {
    let fixture = Fixture::git();
    fixture.vault.prepare_draft("nl003")?;
    fs::write(
        fixture.vault.root().join(".drafts/nl003/note.md"),
        "---\ntype: trap\nsummary: Queue order\npaths: auto\n---\nThe order.\n",
    )?;
    fixture
        .vault
        .record_job(&ingest_job("nl003", "codex", "Done: Wrote the note."))?;

    let text = fs::read_to_string(fixture.vault.root().join("knowledge/queue-order.md"))?;
    let note = Note::parse(&text);
    assert_eq!(note.summary(), Some("Queue order"), "{text}");
    assert!(!note.list("tags").contains(&"not-landed"), "{text}");
    Ok(())
}

#[test]
fn a_vault_with_an_old_log_still_reads_and_lints_and_the_log_is_left_alone() -> Result<()> {
    let fixture = Fixture::git();
    let job_log = "---\ntype: job\nwriter: roomia\nagent: claude\nstatus: merged\n\
                   paths: [src/lib.rs]\n---\nReply: Old job.\n";
    let day_log = "- 09:00 old01 claude: merged, Old job.\n";
    fixture.write_note("log/jobs/2026-12/old01.md", job_log);
    fixture.write_note("log/2026-12-05.md", day_log);
    fixture.write_note("log/now.md", "now\n");
    fixture.vault.commit(CODE_WRITER, "Old log")?;

    fixture
        .vault
        .record_job(&ingest_job("t22c", "codex", "Done: Fixed it."))?;

    let root = fixture.vault.root();
    assert_eq!(
        fs::read_to_string(root.join("log/jobs/2026-12/old01.md"))?,
        job_log
    );
    assert_eq!(fs::read_to_string(root.join("log/2026-12-05.md"))?, day_log);
    assert!(!root.join("log/2026-12-07.md").exists());
    assert!(!root.join("log/jobs/2026-12/t22c.md").exists());

    let with_logs: Vec<_> = fixture
        .vault
        .all_notes(true)?
        .into_iter()
        .map(|listed| listed.path)
        .collect();
    assert!(
        with_logs.contains(&"log/jobs/2026-12/old01.md".to_owned()),
        "{with_logs:?}"
    );
    assert!(
        with_logs.contains(&"log/2026-12-05.md".to_owned()),
        "{with_logs:?}"
    );
    assert!(
        with_logs.iter().any(|path| path.starts_with("sessions/")),
        "{with_logs:?}"
    );
    let without_logs: Vec<_> = fixture
        .vault
        .all_notes(false)?
        .into_iter()
        .map(|listed| listed.path)
        .collect();
    assert!(
        !without_logs.iter().any(|path| path.starts_with("log/")),
        "{without_logs:?}"
    );

    // Lint reads the old notes: no broken link, and no check holds a `log/` note against the
    // new schema (they are legacy `job` notes). Being unlinked, they are orphans as before.
    let report = fixture.vault.lint()?;
    assert!(report.broken_links.is_empty(), "{:?}", report.broken_links);
    let flagged: Vec<&String> = report
        .missing_properties
        .iter()
        .chain(&report.missing_sections)
        .chain(&report.bad_status)
        .chain(&report.unquoted_links)
        .map(|(note, _)| note)
        .chain(&report.long_summary)
        .chain(&report.missing_summary)
        .chain(report.secrets.iter().map(|(note, _)| note))
        .filter(|note| note.starts_with("log/"))
        .collect();
    assert!(flagged.is_empty(), "{flagged:?}");
    assert!(
        report.orphans.contains(&"log/now.md".to_owned()),
        "{:?}",
        report.orphans
    );
    Ok(())
}

#[test]
fn vault_link_reports_then_applies_and_last_writers_skips_the_commit() -> Result<()> {
    let fixture = Fixture::git();
    let head = fixture.git_ok(&["rev-parse", "HEAD"]);
    fixture.write_note(
        "knowledge/merge-queue.md",
        &format!(
            "---\ntype: how\nsummary: Merge queue\nwriter: codex\nstatus: active\nchecked: {head}\n---\n\
             The queue.\n"
        ),
    );
    fixture.write_note(
        "knowledge/mentions.md",
        &format!(
            "---\ntype: how\nsummary: Mentions\nwriter: codex\nstatus: active\nchecked: {head}\n---\n\
             All about merge-queue today.\n"
        ),
    );
    fixture.vault.commit("codex", "Seed the vault")?;

    let dry = fixture.vault.link(None, false)?;
    assert_eq!(dry.changed, ["knowledge/mentions.md"], "{dry:?}");
    assert_eq!(dry.added, 1);
    let before = fs::read_to_string(fixture.vault.root().join("knowledge/mentions.md"))?;
    assert!(!before.contains("[["), "{before}");

    let applied = fixture.vault.link(None, true)?;
    assert_eq!(applied.changed, ["knowledge/mentions.md"]);
    let after = fs::read_to_string(fixture.vault.root().join("knowledge/mentions.md"))?;
    assert!(after.contains("[[merge-queue]]"), "{after}");
    let log =
        output(fixture.vault.vault_git().args(["log", "-1", "--format=%B"])).context("git log")?;
    let log = String::from_utf8(log)?;
    assert!(log.contains("Roomia-Kind: link"), "{log}");

    // Idempotent, and last_writers keeps the prose writer of the relinked note.
    let again = fixture.vault.link(None, true)?;
    assert!(again.changed.is_empty(), "{again:?}");
    fixture.listed("src/lib.rs");
    let index = fixture.index();
    assert_eq!(
        index.notes["knowledge/mentions.md"].last_writer.as_deref(),
        Some("codex")
    );
    Ok(())
}

fn seed_merge_queue_note(fixture: &Fixture) -> Result<()> {
    fixture.write_note(
        "concepts/Merge queue.md",
        "---\ntype: concept\nsummary: Lands finished jobs one at a time.\nwriter: roomia\n\
         status: written\n---\nLands finished jobs one at a time.\n\n## What it is\n\nThe queue.\n\n\
         ## Related\n\n- [[index]]\n",
    );
    fixture.vault.commit(CODE_WRITER, "Seed the vault")
}

fn read_json_file(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(path).expect("json file")).expect("valid json")
}

#[test]
fn a_learned_fact_reaches_from_sessions_and_queues_the_note() -> Result<()> {
    let fixture = Fixture::git();
    seed_merge_queue_note(&fixture)?;
    let reply = "Done: Fixed it.\nLearned: Merge queue: retries a conflict once before failing\n\
                 Left: nothing";
    fixture
        .vault
        .record_job(&ingest_job("t19a", "codex", reply))?;

    let note = fs::read_to_string(fixture.vault.root().join("concepts/Merge queue.md"))?;
    let region = super::generated::get_region(&note, "From sessions").context("region")?;
    assert_eq!(
        region, "- 2026-12-07 [[Job t19a (2026-12-07)]]: retries a conflict once before failing",
        "{note}"
    );
    assert!(
        note.find("## From sessions").context("heading")?
            < note.find("## Related").context("related")?,
        "{note}"
    );
    assert!(note.contains("status: written"), "{note}");
    // Committed, so the audit leaves it alone.
    let status =
        output(fixture.vault.vault_git().args(["status", "--porcelain"])).context("git status")?;
    let status = String::from_utf8(status)?;
    assert!(!status.contains("Merge queue"), "{status}");

    let queue = read_json_file(&fixture.room.join("vault-queue.json"));
    assert_eq!(queue[0]["path"], "concepts/Merge queue.md", "{queue}");
    assert_eq!(queue[0]["priority"], 3, "{queue}");
    assert!(!fixture.room.join("vault-candidates.json").exists());
    Ok(())
}

#[test]
fn a_wrong_correction_marks_the_note_outdated_and_queues_it() -> Result<()> {
    let fixture = Fixture::git();
    seed_merge_queue_note(&fixture)?;
    let reply = "Done: Checked.\nLearned: [[Merge queue]]: wrong: it lands two jobs at once now\n\
                 Left: nothing";
    fixture
        .vault
        .record_job(&ingest_job("t19b", "codex", reply))?;

    let note = fs::read_to_string(fixture.vault.root().join("concepts/Merge queue.md"))?;
    assert!(note.contains("status: outdated"), "{note}");
    assert!(
        note.contains("codex (job t19b): marked outdated: it lands two jobs at once now"),
        "{note}"
    );
    assert!(
        note.contains("[[Job t19b (2026-12-07)]]: wrong: it lands two jobs at once now"),
        "{note}"
    );
    let queue = read_json_file(&fixture.room.join("vault-queue.json"));
    assert_eq!(queue.as_array().map(Vec::len), Some(1), "{queue}");
    assert_eq!(queue[0]["path"], "concepts/Merge queue.md");
    assert_eq!(queue[0]["priority"], 1, "{queue}");
    Ok(())
}

#[test]
fn an_unknown_term_waits_as_a_candidate_until_a_second_session_names_it() -> Result<()> {
    let fixture = Fixture::git();
    let stub = fixture.vault.root().join("concepts/Quota window.md");
    fixture.vault.record_job(&ingest_job(
        "t19c",
        "codex",
        "Done: Read quota.\nLearned: Quota window: resets five hours after the first call\n\
         Learned: this is a whole sentence, not a term: so it stays\nLeft: nothing",
    ))?;
    let candidates = read_json_file(&fixture.room.join("vault-candidates.json"));
    assert_eq!(
        candidates["quota window"]["name"], "Quota window",
        "{candidates}"
    );
    assert_eq!(
        candidates["quota window"]["sessions"],
        serde_json::json!(["t19c"])
    );
    assert_eq!(
        candidates.as_object().map(|map| map.len()),
        Some(1),
        "{candidates}"
    );
    assert!(!stub.exists());

    // The same session again is not a second session.
    fixture.vault.record_job(&ingest_job(
        "t19c",
        "codex",
        "Done: Read quota.\nLearned: Quota window: resets five hours after the first call\nLeft: nothing",
    ))?;
    assert!(!stub.exists());

    fixture.vault.record_job(&ingest_job(
        "t19d",
        "claude2",
        "Done: Waited.\nLearned: quota window: the app shows it as a ring\nLeft: nothing",
    ))?;
    let note = fs::read_to_string(&stub)?;
    assert!(note.contains("type: concept"), "{note}");
    assert!(note.contains("status: stub"), "{note}");
    assert!(note.contains("writer: roomia"), "{note}");
    let region = super::generated::get_region(&note, "From sessions").context("region")?;
    assert!(
        region.contains("[[Job t19c (2026-12-07)]]: resets five hours"),
        "{note}"
    );
    assert!(
        region.contains("[[Job t19d (2026-12-07)]]: the app shows it as a ring"),
        "{note}"
    );
    let candidates = read_json_file(&fixture.room.join("vault-candidates.json"));
    assert!(candidates.get("quota window").is_none(), "{candidates}");
    let queue = read_json_file(&fixture.room.join("vault-queue.json"));
    assert_eq!(queue[0]["path"], "concepts/Quota window.md", "{queue}");
    assert_eq!(queue[0]["priority"], 4, "{queue}");

    // A third session now routes to the stub like any known note.
    fixture.vault.record_job(&ingest_job(
        "t19e",
        "codex",
        "Done: More.\nLearned: Quota window: is per account\nLeft: nothing",
    ))?;
    let note = fs::read_to_string(&stub)?;
    assert!(
        note.contains("[[Job t19e (2026-12-07)]]: is per account"),
        "{note}"
    );
    Ok(())
}
