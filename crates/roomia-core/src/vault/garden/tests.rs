use super::*;
use crate::vault::{
    inventory::{ImportedByEntry, ItemEntry, ItemKind, ModuleEntry, OutlineEntry},
    route::PRIORITY_FACTS,
};

const GOOD: &str = include_str!("../fixtures/garden/good.txt");
const MISSING_SECTION: &str = include_str!("../fixtures/garden/missing-section.txt");
const INVENTED: &str = include_str!("../fixtures/garden/invented-identifier.txt");
const WORD_COUNT: &str = include_str!("../fixtures/garden/word-count.txt");
const ALIAS_OF: &str = include_str!("../fixtures/garden/alias-of.txt");

fn item(name: &str) -> ItemEntry {
    ItemEntry {
        kind: ItemKind::Fn,
        name: name.into(),
        visibility: "pub".into(),
        signature: format!("pub fn {name}()"),
        doc: None,
        start_line: 1,
        end_line: 1,
    }
}

fn file(path: &str, lines: usize, names: &[&str]) -> FileEntry {
    FileEntry {
        path: path.into(),
        lines,
        lang: "rust".into(),
        defines: names.iter().map(|name| item(name)).collect(),
        ..FileEntry::default()
    }
}

fn inventory() -> Inventory {
    Inventory {
        files: vec![file(
            "src/merge_queue.rs",
            120,
            &["run_merge", "land_next", "MergeQueue"],
        )],
        ..Inventory::default()
    }
}

fn merge_item() -> BatchItem {
    BatchItem {
        note: "files/merge_queue.rs.md".into(),
        title: "merge_queue.rs".into(),
        kind: Kind::File,
        source: Some("src/merge_queue.rs".into()),
        lines: 120,
        outline: false,
        priority: PRIORITY_STUB + 1,
        reason: None,
        refresh: false,
    }
}

fn concept_item(title: &str) -> BatchItem {
    BatchItem {
        note: format!("concepts/{title}.md"),
        title: title.into(),
        kind: Kind::Concept,
        source: None,
        lines: 0,
        outline: false,
        priority: PRIORITY_STUB,
        reason: Some("candidate".into()),
        refresh: false,
    }
}

fn batch(items: Vec<BatchItem>) -> Batch {
    Batch {
        id: "src".into(),
        group: "src".into(),
        items,
    }
}

/// The reasons the single note of `reply` gets.
fn reasons(reply: &str) -> Vec<String> {
    let parsed = parse_reply(reply);
    assert_eq!(parsed.notes.len(), 1, "{parsed:?}");
    validate(&merge_item(), &parsed.notes[0], &inventory(), &|_| false)
}

#[test]
fn good_reply_parses_and_passes() {
    let parsed = parse_reply(GOOD);
    assert!(parsed.unreadable.is_empty(), "{:?}", parsed.unreadable);
    assert!(parsed.verdicts.is_empty());
    let note = &parsed.notes[0];
    assert_eq!(note.title, "merge_queue.rs");
    assert_eq!(
        note.summary.as_deref(),
        Some("Lands each finished job's checkout one at a time: merge, tests, then fast-forward.")
    );
    let names: Vec<&str> = note
        .sections
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "Where it lives",
            "What it does",
            "How it works",
            "How to change it safely",
            "Cautions",
            "Related"
        ]
    );
    // The fence around the whole reply is not part of the last section.
    assert_eq!(note.sections[5].1, "The job runner starts the queue.");
    assert_eq!(reasons(GOOD), Vec::<String>::new());
}

#[test]
fn missing_section_is_rejected() {
    assert_eq!(reasons(MISSING_SECTION), ["missing section How it works"]);
}

#[test]
fn invented_identifier_is_rejected_unless_the_workspace_has_it() {
    assert_eq!(
        reasons(INVENTED),
        ["mentions missing `merge_everything_now`"]
    );
    let parsed = parse_reply(INVENTED);
    let found = validate(&merge_item(), &parsed.notes[0], &inventory(), &|name| {
        name == "merge_everything_now"
    });
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn word_count_out_of_range_is_rejected() {
    let got = reasons(WORD_COUNT);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].ends_with("words (expected 60-250)"), "{got:?}");

    // A large file allows more words, but no section over 200.
    let long = format!(
        "=== note: merge_queue.rs ===\nsummary: Lands each finished job one at a time.\n\
         ## Where it lives\nIn the core crate.\n## What it does\n{}\n## How it works\nIt merges.\n",
        "word ".repeat(201)
    );
    let parsed = parse_reply(&long);
    let mut big = merge_item();
    big.lines = 400;
    let got = validate(&big, &parsed.notes[0], &inventory(), &|_| false);
    assert_eq!(got, ["section What it does has 201 words (at most 200)"]);
}

#[test]
fn summary_and_sections_are_checked() {
    let reply = "=== note: MERGE_QUEUE.RS ===\nsummary: merge_queue.rs\nand more\n\
                 ## Defines\n- x\n## Overview\ntext\n";
    let parsed = parse_reply(reply);
    let note = &parsed.notes[0];
    assert!(batch(vec![merge_item()]).item(&note.title).is_some());
    // A disambiguated name also matches by its bare name, unless two notes share it.
    let mut audit = merge_item();
    audit.title = "audit.rs (vault)".into();
    let mut other = merge_item();
    other.title = "core › lint.rs".into();
    other.note = "files/other.md".into();
    let both = batch(vec![audit, other]);
    assert_eq!(
        both.item("audit.rs").map(|i| i.title.as_str()),
        Some("audit.rs (vault)")
    );
    assert_eq!(
        both.item("lint.rs").map(|i| i.note.as_str()),
        Some("files/other.md")
    );
    let mut twin = merge_item();
    twin.title = "audit.rs (app)".into();
    assert!(
        batch(vec![merge_item(), twin.clone(), {
            let mut a = twin;
            a.title = "audit.rs (vault)".into();
            a
        }])
        .item("audit.rs")
        .is_none()
    );
    let got = validate(&merge_item(), note, &inventory(), &|_| false);
    for expected in [
        "the summary only repeats the name",
        "the summary is more than one line",
        "writes the generated section Defines",
        "unknown section Overview",
        "missing section Where it lives",
    ] {
        assert!(
            got.iter().any(|reason| reason == expected),
            "{expected}: {got:?}"
        );
    }
}

#[test]
fn alias_of_verdict_is_parsed_and_judged() {
    let parsed = parse_reply(ALIAS_OF);
    assert!(parsed.notes.is_empty());
    assert_eq!(
        parsed.verdicts,
        [
            ReplyVerdict {
                title: "Chair stub".into(),
                verdict: Verdict::AliasOf("Chair".into()),
            },
            ReplyVerdict {
                title: "Seat thing".into(),
                verdict: Verdict::NotAConcept,
            },
        ]
    );
    let notes = vec![
        (
            "concepts/Chair.md".to_owned(),
            "---\ntype: concept\nwriter: roomia\n---\nChair.\n".to_owned(),
        ),
        (
            "concepts/Chair stub.md".to_owned(),
            "---\ntype: concept\nwriter: roomia\n---\nStub.\n".to_owned(),
        ),
    ];
    let batch = batch(vec![
        concept_item("Chair stub"),
        concept_item("Seat thing"),
        concept_item("Lonely"),
        merge_item(),
    ]);
    let reply = format!(
        "{ALIAS_OF}=== verdict: merge_queue.rs | not a concept ===\n=== verdict: Lonely | alias-of: Nowhere ===\n"
    );
    let (judged, stray) = judge_reply(
        &batch,
        &parse_reply(&reply),
        &inventory(),
        &|_| false,
        &notes,
    );
    assert!(stray.is_empty());
    let outcome = |note: &str| {
        judged
            .iter()
            .find(|(item, _)| item.note == note)
            .map(|(_, outcome)| match outcome {
                Outcome::Alias(target) => format!("alias {target}"),
                Outcome::Remove => "remove".to_owned(),
                Outcome::Reject(reasons) => reasons.join("; "),
                Outcome::File => "file".to_owned(),
            })
            .unwrap_or_default()
    };
    assert_eq!(outcome("concepts/Chair stub.md"), "alias concepts/Chair.md");
    assert_eq!(outcome("concepts/Seat thing.md"), "remove");
    assert_eq!(
        outcome("concepts/Lonely.md"),
        "alias-of names no note: Nowhere"
    );
    assert_eq!(
        outcome("files/merge_queue.rs.md"),
        "a verdict is only for concept notes"
    );
}

#[test]
fn a_note_missing_from_the_reply_and_a_stray_block_are_reported() {
    let batch = batch(vec![merge_item(), concept_item("Chair")]);
    let reply = format!("{GOOD}\n=== note: other.rs ===\nsummary: x\n");
    let (judged, stray) = judge_reply(&batch, &parse_reply(&reply), &inventory(), &|_| false, &[]);
    assert_eq!(stray, ["other.rs"]);
    assert!(matches!(judged[0].1, Outcome::File));
    assert!(
        matches!(&judged[1].1, Outcome::Reject(reasons) if reasons == &["missing from the reply"])
    );
}

fn stub(kind: &str, extra: &str, status: &str) -> Note {
    Note::parse(&format!(
        "---\ntype: {kind}\nsummary: \"x: not described yet\"\nwriter: roomia\nstatus: {status}\n{extra}---\nx\n"
    ))
}

#[test]
fn batches_follow_folders_limits_outlines_and_the_queue() {
    let mut files: Vec<FileEntry> = (0..10)
        .map(|n| file(&format!("src/a/f{n}.rs"), 100, &[]))
        .collect();
    files.push(file("src/a/big.rs", 1_200, &[]));
    files.push(file("src/b/one.rs", 2_000, &[]));
    files.push(file("src/b/two.rs", 1_500 - 600, &[]));
    files.push(file("src/b/three.rs", 900, &[]));
    let inventory = Inventory {
        files,
        modules: vec![ModuleEntry {
            path: "src/a".into(),
            crate_name: None,
            is_crate: false,
            title: "a".into(),
            files: Vec::new(),
            submodules: Vec::new(),
        }],
        ..Inventory::default()
    };
    let mut notes: Vec<(String, Note)> = (0..10)
        .map(|n| {
            (
                format!("files/f{n}.rs.md"),
                stub("file", &format!("path: src/a/f{n}.rs\n"), "stub"),
            )
        })
        .collect();
    notes.push((
        "files/big.rs.md".into(),
        stub("file", "path: src/a/big.rs\n", "stub"),
    ));
    notes.push((
        "modules/a.md".into(),
        stub("module", "path: src/a\n", "stub"),
    ));
    for name in ["one", "two", "three"] {
        notes.push((
            format!("files/{name}.rs.md"),
            stub("file", &format!("path: src/b/{name}.rs\n"), "stub"),
        ));
    }
    // Written and not queued: nothing to do. Written and queued: a refresh.
    notes.push((
        "files/done.rs.md".into(),
        stub("file", "path: src/a/f1.rs\n", "written"),
    ));
    notes.push((
        "concepts/Chair.md".into(),
        stub("concept", "sources: [src/b/one.rs]\n", "written"),
    ));
    // The person's own note is never gardened.
    notes.push((
        "files/mine.rs.md".into(),
        Note::parse("---\ntype: file\nstatus: stub\npath: src/a/f2.rs\n---\nx\n"),
    ));
    // Small top-level commands share one batch; nine `roomia vault` ones need two.
    for name in ["roomia cost", "roomia call"] {
        notes.push((
            format!("commands/{name}.md"),
            stub("command", "surface: cli\n", "stub"),
        ));
    }
    for n in 0..9 {
        notes.push((
            format!("commands/roomia vault c{n}.md"),
            stub("command", "surface: cli\n", "stub"),
        ));
    }
    let queue = vec![entry(
        "concepts/Chair.md",
        PRIORITY_FACTS,
        "2 facts".into(),
        None,
        "t",
    )];

    let batches = plan_batches(&inventory, &notes, &queue, None);
    let ids: Vec<&str> = batches.iter().map(|batch| batch.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "concepts",
            "commands roomia call, cost",
            "commands roomia vault #1",
            "commands roomia vault #2",
            "src/a #1",
            "src/a #2",
            "src/a/big.rs",
            "src/b",
            "src/b/one.rs"
        ]
    );
    assert_eq!(batches[1].items.len(), 2);
    assert!(batches[0].items[0].refresh);
    assert_eq!(batches[0].items[0].reason.as_deref(), Some("2 facts"));
    assert_eq!(batches[4].items.len(), BATCH_NOTES);
    // The module note comes last in its folder.
    let last = batches[5].items.last().expect("an item");
    assert_eq!(last.kind, Kind::Module);
    assert!(batches[6].items[0].outline);
    // `one.rs` (2,000 lines) is over 900 lines: an outline batch of its own.
    let b: Vec<&str> = batches[7]
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(b, ["three.rs", "two.rs"]);
    assert!(batches.iter().all(|batch| batch.lines() <= BATCH_LINES));

    let only = plan_batches(&inventory, &notes, &queue, Some("src/b/"));
    let ids: Vec<&str> = only.iter().map(|batch| batch.id.as_str()).collect();
    assert_eq!(ids, ["concepts", "src/b", "src/b/one.rs"]);
}

#[test]
fn outline_keeps_signatures_and_bodies_other_files_import() {
    let source: String = (1..=1_000).map(|n| format!("line {n}\n")).collect();
    let entry = FileEntry {
        path: "src/big.rs".into(),
        lines: 1_000,
        doc: Some("Big file.".into()),
        outline: vec![
            OutlineEntry {
                kind: ItemKind::Fn,
                name: "used".into(),
                visibility: "pub".into(),
                signature: "pub fn used()".into(),
                doc: Some("Used elsewhere.".into()),
                start_line: 10,
                end_line: 12,
            },
            OutlineEntry {
                kind: ItemKind::Fn,
                name: "local".into(),
                visibility: String::new(),
                signature: "fn local()".into(),
                doc: None,
                start_line: 20,
                end_line: 30,
            },
        ],
        imported_by: vec![ImportedByEntry {
            from_file: "src/other.rs".into(),
            path: "crate::big::used".into(),
            reexport: false,
        }],
        ..FileEntry::default()
    };
    let text = outline_text(&entry, &source);
    assert!(text.starts_with("//! Big file."));
    assert!(text.contains("L10-12 pub fn used() — Used elsewhere."));
    assert!(text.contains("L20-30 fn local()"));
    assert!(text.contains("Body of `used` (L10-12)"));
    assert!(text.contains("line 10\nline 11\nline 12"));
    assert!(!text.contains("line 20"));
}

#[test]
fn queueing_keeps_the_most_urgent_entry_and_drops_missing_notes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let room = temp.path();
    let vault = room.join("vault");
    fs::create_dir_all(vault.join("files"))?;
    fs::write(vault.join("files/a.rs.md"), "a")?;
    fs::write(vault.join("files/b.rs.md"), "b")?;
    let at = "2026-12-07T10:00:00+00:00";

    let raised = queue_notes(
        room,
        &vault,
        vec![
            entry("files/a.rs.md", PRIORITY_STUB, "stub".into(), None, at),
            entry(
                "files/b.rs.md",
                PRIORITY_FACTS,
                "fact".into(),
                Some("j1"),
                at,
            ),
            entry("files/gone.rs.md", PRIORITY_STALE, "stale".into(), None, at),
        ],
    )?;
    assert_eq!(raised, 3);
    let queue = read_queue(room)?;
    let paths: Vec<&str> = queue.iter().map(|entry| entry.path.as_str()).collect();
    assert_eq!(paths, ["files/b.rs.md", "files/a.rs.md"]);

    // A more urgent reason moves the note up; a less urgent one changes nothing.
    let raised = queue_notes(
        room,
        &vault,
        vec![
            entry("files/a.rs.md", PRIORITY_MARKED, "marked".into(), None, at),
            entry("files/b.rs.md", PRIORITY_STUB, "stub".into(), None, at),
        ],
    )?;
    assert_eq!(raised, 1);
    let queue = read_queue(room)?;
    assert_eq!(queue[0].path, "files/a.rs.md");
    assert_eq!(queue[0].priority, PRIORITY_MARKED);
    assert_eq!(queue[1].priority, PRIORITY_FACTS);
    assert_eq!(queue_notes(room, &vault, Vec::new())?, 0);
    Ok(())
}

#[test]
fn the_daily_budget_sums_the_log_by_day() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let run = |date: &str, tokens| GardenRun {
        date: date.into(),
        tokens,
        ..GardenRun::default()
    };
    record_run(temp.path(), &run("2026-12-07", 1_000))?;
    record_run(temp.path(), &run("2026-12-07", 500))?;
    record_run(temp.path(), &run("2026-12-06", 9_000))?;
    assert_eq!(spent_on(temp.path(), "2026-12-07"), 1_500);
    assert_eq!(spent_on(temp.path(), "2026-12-05"), 0);
    assert_eq!(
        estimate_tokens(&"x".repeat(4_000), 2),
        1_000 + 2 * OUTPUT_TOKENS_PER_NOTE
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Ingest, against a real vault
// ---------------------------------------------------------------------------------------------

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

## Defines

<!-- roomia:gen defines -->
- `run_merge`
<!-- roomia:end defines -->

## Imports

<!-- roomia:gen imports -->
<!-- roomia:end imports -->

## Imported by

<!-- roomia:gen imported-by -->
<!-- roomia:end imported-by -->

## Sessions

<!-- roomia:gen sessions -->
<!-- roomia:end sessions -->

## From sessions

<!-- roomia:gen From sessions -->
- 2026-12-06 job x: merges hold the lock
<!-- roomia:end From sessions -->

## Related

";

struct Fixture {
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    room: PathBuf,
    vault: Vault,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("roomia-garden-")
            .tempdir()
            .expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical folder");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room");
        fs::create_dir_all(workspace.join("src")).expect("src");
        fs::write(workspace.join(".gitignore"), ".roomia/\n").expect("ignore");
        fs::write(
            workspace.join("src/merge_queue.rs"),
            "pub struct MergeQueue;\npub fn run_merge() {}\npub fn land_next() {}\n",
        )
        .expect("source");
        let git = |args: &[&str]| {
            let out = crate::test_git(&workspace)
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
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "Add the merge queue"]);
        let vault = Vault::init(&room, &workspace).expect("vault");
        Self {
            _dir: dir,
            workspace,
            room,
            vault,
        }
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.vault.root().join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        fs::write(path, text).expect("note");
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.vault.root().join(rel)).expect("note")
    }

    fn last_author(&self) -> String {
        let out = self
            .vault
            .vault_git()
            .args(["log", "-1", "--format=%an %s"])
            .output()
            .expect("git log");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit_workspace(&self, message: &str) {
        let config = [
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ];
        let run = |args: &[&str]| {
            let mut all = config.to_vec();
            all.extend_from_slice(args);
            let out = crate::test_git(&self.workspace)
                .args(all)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["add", "--all"]);
        run(&["commit", "--quiet", "-m", message]);
    }
}

#[test]
fn a_good_reply_is_filed_with_regions_kept_and_a_bad_one_annotated() -> Result<()> {
    let fixture = Fixture::new();
    fixture.put("files/merge_queue.rs.md", STUB);
    fixture.vault.commit(CODE_WRITER, "Stubs")?;
    fs::write(
        fixture.room.join(QUEUE_FILE),
        serde_json::to_string(&[entry(
            "files/merge_queue.rs.md",
            PRIORITY_STUB,
            "stub".into(),
            None,
            "t",
        )])?,
    )?;
    let batch = batch(vec![merge_item()]);
    let by = GardenAuthor {
        account: "opencode",
        job: Some("j1"),
    };

    // The packet carries the format, the stub, the commit subjects and the source.
    let packet = fixture.vault.garden_packet(&batch, &inventory())?;
    for wanted in [
        "=== note: TITLE ===",
        "### 1. merge_queue.rs\nA file note",
        "Current note:",
        "merges hold the lock",
        "Where it lives (required)",
        "Length: 60-250 words",
        "Add the merge queue",
        "pub fn run_merge() {}",
    ] {
        assert!(packet.contains(wanted), "{wanted} not in\n{packet}");
    }

    let done = fixture
        .vault
        .garden_ingest(&batch, INVENTED, &by, &inventory())?;
    assert_eq!(done.filed, Vec::<String>::new());
    assert_eq!(
        done.rejected[0].reasons,
        ["mentions missing `merge_everything_now`"]
    );
    let text = fixture.read("files/merge_queue.rs.md");
    assert!(text.contains("<!-- garden: not filed "), "{text}");
    assert!(text.contains("status: stub"));
    assert!(fixture.last_author().starts_with("roomia Garden src"));
    assert_eq!(read_queue(&fixture.room)?.len(), 1);

    let done = fixture
        .vault
        .garden_ingest(&batch, GOOD, &by, &inventory())?;
    assert_eq!(done.filed, ["files/merge_queue.rs.md"]);
    assert!(done.warnings.is_empty(), "{:?}", done.warnings);
    let text = fixture.read("files/merge_queue.rs.md");
    let note = Note::parse(&text);
    assert_eq!(note.status(), Some("written"));
    assert_eq!(note.list("authors"), ["opencode"]);
    assert_eq!(note.list("verified_by"), Vec::<&str>::new());
    assert_eq!(note.checked(), fixture.vault.project_head().as_deref());
    assert!(!text.contains("<!-- garden:"), "{text}");
    assert!(
        note.body
            .starts_with("Lands each finished job's checkout one at a time")
    );
    assert!(
        text.contains("<!-- roomia:gen defines -->\n- `run_merge`\n<!-- roomia:end defines -->")
    );
    let from = text.find("## From sessions").expect("From sessions kept");
    let related = text.find("## Related").expect("Related");
    assert!(from < related, "{text}");
    assert!(text.contains("## How it works\n\n`run_merge` takes the next job"));
    assert!(
        fixture
            .last_author()
            .starts_with("opencode Garden src (job j1)")
            || fixture.last_author().starts_with("roomia Link")
    );
    assert!(read_queue(&fixture.room)?.is_empty());
    let _ = &fixture.workspace;
    Ok(())
}

#[test]
fn an_alias_verdict_moves_the_stub_to_the_trash_and_names_the_note() -> Result<()> {
    let fixture = Fixture::new();
    fixture.put(
        "concepts/Chair.md",
        "---\ntype: concept\nsummary: A slot for one running job.\naliases: [seat]\nwriter: roomia\nstatus: written\n---\nA slot.\n",
    );
    fixture.put(
        "concepts/Chair stub.md",
        "---\ntype: concept\nsummary: \"Chair stub: not described yet\"\naliases: [chair slot]\nwriter: roomia\nstatus: stub\n---\nx\n",
    );
    fixture.vault.commit(CODE_WRITER, "Concepts")?;
    let batch = batch(vec![concept_item("Chair stub")]);
    let by = GardenAuthor {
        account: "sonnet",
        job: None,
    };
    let done = fixture
        .vault
        .garden_ingest(&batch, ALIAS_OF, &by, &Inventory::default())?;
    assert_eq!(
        done.aliased,
        [(
            "concepts/Chair stub.md".to_owned(),
            "concepts/Chair.md".to_owned()
        )]
    );
    assert_eq!(done.stray, ["Seat thing"]);
    assert!(!fixture.vault.root().join("concepts/Chair stub.md").exists());
    assert!(fixture.vault.root().join(".trash/Chair stub.md").exists());
    let chair = Note::parse(&fixture.read("concepts/Chair.md"));
    assert_eq!(chair.aliases(), ["seat", "Chair stub", "chair slot"]);
    Ok(())
}

#[test]
fn review_scores_average_and_set_verified_by() {
    let review = parse_review("correct: 8\nclear: 7\ncomplete: 9\nsentence: Solid.").unwrap();
    assert_eq!(review.score, 8.0);
    assert_eq!(review.sentence, "Solid.");
    assert!(review.score >= REVIEW_VERIFIED);
    let text = "---\nsummary: x\nverified_by: []\n---\nBody\n";
    let verified = verified_text(text, "claude2");
    assert!(verified.contains("claude2"), "{verified}");
    assert_eq!(verified_text(&verified, "claude2"), verified);
    assert!(parse_review("correct: 8\nclear: 7").is_none());
    assert!(parse_review("correct: 8\nclear: 7\ncomplete: 11").is_none());
    assert!(
        parse_review("correct: 3\nclear: 4\ncomplete: 5")
            .unwrap()
            .score
            < REVIEW_REQUEUE
    );
}

#[test]
fn review_targets_take_every_critical_note() {
    let filed = vec![
        "files/core/a.rs.md".to_owned(),
        "files/ui/b.rs.md".to_owned(),
    ];
    let critical = vec!["files/core".to_owned()];
    let picked = pick_review_targets(&filed, &critical);
    assert!(picked.contains(&filed[0]));
    assert_eq!(picked, pick_review_targets(&filed, &critical));
}

#[test]
fn a_review_logs_the_score_commits_verified_by_and_requeues_a_weak_note() -> Result<()> {
    let fixture = Fixture::new();
    fixture.put("files/merge_queue.rs.md", STUB);
    fixture.vault.commit(CODE_WRITER, "Stubs")?;
    let by = ReviewAuthor {
        reviewer: "claude2",
        author: "opencode",
        model: "m1",
        job: Some("j9"),
        tokens: 0,
    };
    let note = "files/merge_queue.rs.md";

    // No readable scores: nothing is written.
    assert_eq!(fixture.vault.garden_review(note, "looks fine", &by)?, None);
    assert!(
        !fixture
            .room
            .join(crate::vault::metrics::REVIEWS_FILE)
            .exists()
    );

    // 8/10: logged, `verified_by` set and committed as the reviewer, not queued.
    let good = "correct: 8\nclear: 8\ncomplete: 8\nsentence: Good.";
    let done = fixture
        .vault
        .garden_review(note, good, &by)?
        .expect("a review");
    assert_eq!((done.verified, done.requeued), (true, false));
    assert_eq!(
        Note::parse(&fixture.read(note)).list("verified_by"),
        ["claude2"]
    );
    let author = fixture.last_author();
    assert!(
        author.starts_with("claude2 Review files/merge_queue.rs.md (job j9)"),
        "{author}"
    );
    assert!(read_queue(&fixture.room)?.is_empty());

    // 3/10: logged, not verified again, and queued with the sentence.
    let weak = "correct: 3\nclear: 3\ncomplete: 3\nsentence: Wrong.";
    let done = fixture
        .vault
        .garden_review(note, weak, &by)?
        .expect("a review");
    assert_eq!((done.verified, done.requeued), (false, true));
    let queue = read_queue(&fixture.room)?;
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].path, note);
    assert!(queue[0].reason.contains("Wrong."), "{:?}", queue[0].reason);
    let scores = crate::vault::metrics::model_scores(&fixture.room)?;
    assert_eq!(scores, [("m1".to_owned(), 2, 5.5)]);
    Ok(())
}

#[test]
fn the_guide_and_the_rules_state_the_validator_limits() {
    let guide = guide_excerpt();
    assert!(guide.contains(&format!("at most {SECTION_WORDS} words")));
    assert!(RULES.contains(&format!("more than {SECTION_WORDS} words")));
    for (kind, lines) in [
        (Kind::File, 0),
        (Kind::File, SMALL_FILE_LINES),
        (Kind::Module, 0),
        (Kind::Command, 0),
        (Kind::Concept, 0),
    ] {
        let (min, max) = word_bounds(kind, lines).expect("bounds");
        let range = format!("{min}-{max}");
        assert!(guide.contains(&range), "Guide lacks {range}");
        assert!(RULES.contains(&range), "rules lack {range}");
    }
    assert_eq!(
        word_bounds(Kind::File, SMALL_FILE_LINES - 1),
        Some((60, 250))
    );
    assert!(guide.contains("under 300 lines") && SMALL_FILE_LINES == 300);
    for kind in [Kind::File, Kind::Module] {
        for name in required_sections(kind) {
            assert!(guide.contains(name), "Guide lacks section {name}");
            assert!(RULES.contains(name), "rules lack section {name}");
        }
    }
    assert!(RULES.contains("Never copy long literals"));
}

// ---------------------------------------------------------------------------------------------
// Plan summary
// ---------------------------------------------------------------------------------------------

/// A plan of batches of `sizes` notes, each note 400 characters and each head 4,000, with
/// `spent` of `limit` tokens used today.
fn plan(sizes: &[usize], spent: u64, limit: u64) -> GardenPlan {
    GardenPlan {
        costs: sizes
            .iter()
            .map(|&size| BatchCost {
                head: 4_000,
                items: vec![400; size],
                calls: vec![1; size],
            })
            .collect(),
        spent,
        limit,
        agents: vec!["opencode".into()],
        order: Vec::new(),
        refresh: 0,
    }
}

/// [`BatchCost::estimate`] by hand: `(head + notes line + 400 per note) / 4` plus 700 per note.
fn by_hand(notes: usize) -> u64 {
    let len = 4_000 + format!("\nNotes to write ({notes}):\n").len() + 400 * notes;
    (len as u64).div_ceil(4) + 700 * notes as u64
}

#[test]
fn summary_for_several_counts() {
    let plan = plan(&[8, 8, 3], 0, 1_000_000);
    assert_eq!(plan.notes(), 19);

    let none = garden_summary(&plan, 0);
    assert_eq!((none.notes, none.batches, none.tokens), (0, 0, 0));
    assert_eq!(none.budget_left, 1_000_000);
    assert!(!none.over_budget);
    assert_eq!(none.agents, ["opencode"]);

    let one = garden_summary(&plan, 1);
    assert_eq!((one.notes, one.batches, one.tokens), (1, 1, by_hand(1)));

    let whole = garden_summary(&plan, 8);
    assert_eq!(
        (whole.notes, whole.batches, whole.tokens),
        (8, 1, by_hand(8))
    );

    let part = garden_summary(&plan, 11);
    assert_eq!(
        (part.notes, part.batches, part.tokens),
        (11, 2, by_hand(8) + by_hand(3))
    );
    assert_eq!(part.budget_left, 1_000_000 - part.tokens);

    let all = garden_summary(&plan, 19);
    let expected = 2 * by_hand(8) + by_hand(3);
    assert_eq!((all.notes, all.batches, all.tokens), (19, 3, expected));
    assert_eq!(
        garden_summary(&plan, 5_000),
        all,
        "a count above the plan is all"
    );
}

#[test]
fn summary_says_over_budget_and_leaves_nothing() {
    let plan = plan(&[8], 9_000, 10_000);
    let summary = garden_summary(&plan, 8);
    assert!(summary.tokens > 1_000);
    assert!(summary.over_budget);
    assert_eq!(summary.budget_left, 0);
}

#[test]
fn fitting_count_is_capped_by_the_budget_left_and_the_notes() {
    // Everything fits: the count is every note.
    assert_eq!(plan(&[8, 3], 0, 1_000_000).fitting_count(), 11);
    // Room for the first batch and two notes of the second.
    let left = by_hand(8) + by_hand(2) + 10;
    let capped = plan(&[8, 8], 500, 500 + left);
    assert_eq!(capped.fitting_count(), 10);
    assert!(!garden_summary(&capped, 10).over_budget);
    assert!(garden_summary(&capped, 11).over_budget);
    // A spent day fits nothing, and so does a limit of 0.
    assert_eq!(plan(&[8], 300_000, 300_000).fitting_count(), 0);
    assert_eq!(plan(&[8], 0, 0).fitting_count(), 0);
    assert_eq!(plan(&[], 0, 300_000).fitting_count(), 0);
}

fn age(note: &str, first: bool, touched: i64) -> NoteAge {
    NoteAge {
        note: note.into(),
        first,
        touched,
    }
}

#[test]
fn order_puts_group_one_first_then_the_oldest_and_keeps_ties_stable() {
    let ages = [
        age("new-plain", false, 300),
        age("old-plain", false, 100),
        age("new-changed", true, 200),
        age("old-changed", true, 50),
        age("tie-a", false, 100),
        age("tie-b", true, 50),
    ];
    let names: Vec<&str> = order_notes(&ages)
        .into_iter()
        .map(|index| ages[index].note.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "old-changed",
            "tie-b",
            "new-changed",
            "old-plain",
            "tie-a",
            "new-plain"
        ]
    );
    // N cuts from the front, never the newest.
    let first_two: Vec<usize> = order_notes(&ages).into_iter().take(2).collect();
    assert_eq!(first_two, [3, 5]);
    assert!(order_notes(&[]).is_empty());
}

#[test]
fn note_age_takes_the_later_of_write_and_review_and_marks_group_one() {
    let critical = vec!["files/core".to_owned(), "src/hot/".to_owned()];
    // Written at 100, reviewed at 300: touched 300; a source change at 200 is older.
    let quiet = note_age(
        "files/a.md",
        Some("src/a.rs"),
        Some(100),
        Some(300),
        Some(200),
        &[],
    );
    assert_eq!((quiet.first, quiet.touched), (false, 300));
    // The source changed after the review: group 1.
    let changed = note_age(
        "files/a.md",
        Some("src/a.rs"),
        Some(100),
        Some(300),
        Some(400),
        &[],
    );
    assert!(changed.first);
    // Unknown times count as the oldest.
    assert_eq!(
        note_age("files/a.md", None, None, None, None, &[]).touched,
        0
    );
    // Critical by vault path or by source folder.
    assert!(note_age("files/core/x.md", None, Some(1), None, None, &critical).first);
    assert!(
        note_age(
            "files/y.md",
            Some("src/hot/y.rs"),
            Some(1),
            None,
            None,
            &critical
        )
        .first
    );
    assert!(
        !note_age(
            "files/y.md",
            Some("src/cold/y.rs"),
            Some(1),
            None,
            None,
            &critical
        )
        .first
    );
}

#[test]
fn take_notes_follows_the_order_and_keeps_batch_ids() {
    let first = Batch {
        id: "src".into(),
        group: "src".into(),
        items: vec![merge_item(), concept_item("Gate")],
    };
    let second = Batch {
        id: "concepts".into(),
        group: "concepts".into(),
        items: vec![
            concept_item("Lane"),
            concept_item("Seal"),
            concept_item("Mark"),
        ],
    };
    let batches = [first.clone(), second.clone()];
    // Without an order: whole batches, then part of the last.
    assert!(take_notes(&batches, &[], 0).is_empty());
    assert_eq!(take_notes(&batches, &[], 2), std::slice::from_ref(&first));
    let part = take_notes(&batches, &[], 3);
    assert_eq!(part.len(), 2);
    assert_eq!(part[1].id, "concepts", "the part keeps its batch id");
    assert_eq!(part[1].items, [concept_item("Lane")]);
    assert_eq!(take_notes(&batches, &[], 9), batches);
    let note = |index: usize, batch: &Batch| batch.items[index].note.clone();
    let ages = [
        age(&note(0, &first), false, 500),
        age(&note(1, &first), false, 400),
        age(&note(0, &second), false, 100),
        // Changed since written: group 1, first despite being newest.
        age(&note(2, &second), true, 900),
        age(&note(1, &second), false, 300),
    ];
    let one = take_notes(&batches, &ages, 1);
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].id, "concepts");
    assert_eq!(one[0].items, [concept_item("Mark")]);
    let three = take_notes(&batches, &ages, 3);
    assert_eq!(three.len(), 1, "Mark, Lane and Seal are one batch");
    assert_eq!(three[0], second, "the whole batch, in its own order");
    let four = take_notes(&batches, &ages, 4);
    assert_eq!(four[1].id, "src");
    assert_eq!(four[1].items, [concept_item("Gate")]);
    assert_eq!(take_notes(&batches, &ages, 99).len(), 2);

    // The plan prices the same notes the run takes.
    let costs = vec![
        BatchCost {
            head: 4_000,
            items: vec![400; 2],
            calls: vec![1; 2],
        },
        BatchCost {
            head: 4_000,
            items: vec![400; 3],
            calls: vec![1; 3],
        },
    ];
    let order = plan_order(&batches, &ages);
    assert_eq!(order[..2], [(1, 2), (1, 0)]);
    let plan = GardenPlan {
        costs,
        spent: 0,
        limit: 1_000_000,
        agents: Vec::new(),
        order,
        refresh: 0,
    };
    let summary = garden_summary(&plan, 4);
    assert_eq!((summary.notes, summary.batches), (4, 2));
    assert_eq!(summary.tokens, by_hand(3) + by_hand(1));
    let tight = GardenPlan {
        limit: by_hand(3) + by_hand(1) - 1,
        ..plan.clone()
    };
    assert_eq!(tight.fitting_count(), 3);
}

#[test]
fn review_state_and_pending() {
    assert_eq!(review_state(Some(10), None, None), ReviewState::Never);
    assert_eq!(
        review_state(Some(10), Some(20), Some(15)),
        ReviewState::Current
    );
    assert_eq!(review_state(Some(30), Some(20), None), ReviewState::Changed);
    assert_eq!(
        review_state(Some(10), Some(20), Some(25)),
        ReviewState::Changed
    );
    assert!(ReviewState::Never.pending() && ReviewState::Changed.pending());
    assert!(!ReviewState::Current.pending());
}

fn pending(note: &str, tokens: u64) -> PendingReview {
    PendingReview {
        note: note.into(),
        tokens,
        ..PendingReview::default()
    }
}

#[test]
fn review_summary_counts_one_call_per_note_and_the_budget() {
    let plan = ReviewPlan {
        pending: vec![
            pending("a", 1_000),
            pending("b", 2_000),
            pending("c", 3_000),
        ],
        spent: 500,
        limit: 4_000,
        ..ReviewPlan::default()
    };
    assert_eq!(plan.fitting_count(), 2);
    let two = review_summary(&plan, 2);
    assert_eq!((two.notes, two.batches, two.tokens), (2, 2, 3_000));
    assert_eq!(two.budget_left, 500);
    assert!(!two.over_budget);
    let all = review_summary(&plan, 99);
    assert_eq!(all.notes, 3);
    assert!(all.over_budget);
    assert_eq!(all.budget_left, 0);
    assert_eq!(plan.take(1)[0].note, "a");
    assert_eq!(review_estimate(400), 100 + REVIEW_OUTPUT_TOKENS);
}

#[test]
fn the_default_reviewer_is_the_strongest_with_quota_left() {
    let agent = |name: &str, heavy: bool, weight: i64, quota_left: bool| ReviewAgent {
        agent: name.into(),
        heavy,
        weight,
        quota_left,
        ..ReviewAgent::default()
    };
    let mut agents = vec![
        agent("cheap", false, 9, true),
        agent("spent", true, 5, false),
        agent("strong", true, 3, true),
        agent("strong2", true, 3, true),
    ];
    rank_reviewers(&mut agents);
    let names: Vec<&str> = agents.iter().map(|a| a.agent.as_str()).collect();
    assert_eq!(names, ["spent", "strong", "strong2", "cheap"]);
    assert_eq!(default_reviewer(&agents), Some(1));
    assert_eq!(default_reviewer(&[agent("x", true, 1, false)]), None);
    let mut agents = vec![
        agent("strong", true, 9, true),
        agent("mine", false, 8, true),
        agent("cheap", false, 3, true),
        agent("spent", false, 5, false),
    ];
    agents[1].leader = true;
    assert_eq!(cheap_reviewer(&agents), Some(2));
    assert_eq!(cheap_reviewer(&agents[..2]), Some(0));
    assert_eq!(cheap_reviewer(&agents[1..2]), None);
}

#[test]
fn a_review_selection_keeps_the_chosen_states_in_order() {
    let note = |name: &str, state, tokens| PendingReview {
        state,
        ..pending(name, tokens)
    };
    let plan = ReviewPlan {
        pending: vec![
            note("a", ReviewState::Changed, 1_000),
            note("b", ReviewState::Never, 2_000),
            note("c", ReviewState::Changed, 3_000),
        ],
        never: 1,
        changed: 2,
        limit: 10_000,
        ..ReviewPlan::default()
    };
    assert_eq!(plan.selected(ReviewSelection::default()), plan);
    let only = |never, changed| plan.selected(ReviewSelection { never, changed });
    let changed = only(false, true);
    assert_eq!((changed.never, changed.changed, changed.notes()), (0, 2, 2));
    assert_eq!(changed.pending[0].note, "a");
    assert_eq!(changed.pending[1].note, "c");
    assert_eq!(review_summary(&changed, 9).tokens, 4_000);
    let never = only(true, false);
    assert_eq!((never.never, never.changed, never.notes()), (1, 0, 1));
    assert_eq!(review_summary(&never, 9).tokens, 2_000);
    assert_eq!(only(false, false).notes(), 0);
}

#[test]
fn a_garden_selection_leaves_out_empty_or_stale_notes() -> Result<()> {
    let fixture = Fixture::new();
    fixture.put("files/merge_queue.rs.md", STUB);
    fixture.put(
        "concepts/Gate.md",
        "---\ntype: concept\nwriter: roomia\nstatus: written\n---\n# Gate\n",
    );
    queue_notes(
        &fixture.room,
        fixture.vault.root(),
        vec![entry(
            "concepts/Gate.md",
            PRIORITY_STALE,
            "stale".into(),
            None,
            "2026-12-07T00:00:00Z",
        )],
    )?;
    let notes = |empty, stale| -> Result<Vec<String>> {
        let selection = GardenSelection { empty, stale };
        let batches = fixture
            .vault
            .garden_plan_selected(&inventory(), None, selection)?;
        assert!(batches.iter().all(|batch| !batch.items.is_empty()));
        let mut notes: Vec<String> = batches
            .into_iter()
            .flat_map(|batch| batch.items)
            .map(|item| item.note)
            .collect();
        notes.sort();
        Ok(notes)
    };
    assert_eq!(
        notes(true, true)?,
        ["concepts/Gate.md", "files/merge_queue.rs.md"]
    );
    assert_eq!(notes(true, false)?, ["files/merge_queue.rs.md"]);
    assert_eq!(notes(false, true)?, ["concepts/Gate.md"]);
    assert!(notes(false, false)?.is_empty());
    Ok(())
}

#[test]
fn last_commits_take_the_newest_sighting() {
    let log = "\u{1}300\n\nsrc/a.rs\n\u{1}200\n\nsrc/a.rs\nsrc/b.rs\n";
    let times = parse_last_commits(log);
    assert_eq!(times.get("src/a.rs"), Some(&300));
    assert_eq!(times.get("src/b.rs"), Some(&200));
}

#[test]
fn the_review_plan_lists_written_notes_never_reviewed_and_changed() -> Result<()> {
    let fixture = Fixture::new();
    let written = "---\ntype: file\nstatus: written\nwriter: roomia\nauthors: [opencode]\npath: src/merge_queue.rs\n---\nBody\n";
    // `files/review.rs.md` is one of the sampled notes (see `in_review_sample`).
    fixture.put("files/review.rs.md", written);
    fixture.put("files/stub.rs.md", STUB);
    fixture.vault.commit(CODE_WRITER, "Notes")?;
    let plan = fixture.vault.review_plan()?;
    assert_eq!((plan.never, plan.changed, plan.current), (1, 0, 0));
    assert_eq!(plan.pending.len(), 1);
    assert_eq!(plan.pending[0].note, "files/review.rs.md");
    assert_eq!(plan.pending[0].author, "opencode");
    assert!(plan.pending[0].tokens > REVIEW_OUTPUT_TOKENS);

    let by = ReviewAuthor {
        reviewer: "claude2",
        author: "opencode",
        model: "",
        job: None,
        tokens: 1_234,
    };
    let good = "correct: 8\nclear: 8\ncomplete: 8\nsentence: Good.";
    fixture
        .vault
        .garden_review("files/review.rs.md", good, &by)?
        .expect("a review");
    let plan = fixture.vault.review_plan()?;
    assert_eq!(
        (plan.never, plan.changed, plan.current),
        (0, 0, 1),
        "its own verified_by commit does not make it changed"
    );
    assert!(plan.spent >= 1_234, "review tokens count against today");
    Ok(())
}

#[test]
fn the_review_sample_keeps_every_decision_and_about_one_in_ten() {
    for rel in ["decisions/a.md", "decisions/b.md", "decisions/c.md"] {
        assert!(in_review_sample(Kind::Decision, rel), "{rel}");
    }
    let paths: Vec<String> = (0..2_000).map(|i| format!("files/n{i}.rs.md")).collect();
    let pick = |paths: &[String]| -> Vec<bool> {
        paths
            .iter()
            .map(|rel| in_review_sample(Kind::File, rel))
            .collect()
    };
    let first = pick(&paths);
    assert_eq!(first, pick(&paths), "a rerun picks the same notes");
    let count = first.iter().filter(|taken| **taken).count();
    assert!(
        (140..=260).contains(&count),
        "{count} of 2000 is not about one in ten"
    );
}

#[test]
fn the_review_plan_leaves_out_notes_outside_the_sample() -> Result<()> {
    let fixture = Fixture::new();
    let written = "---\ntype: file\nstatus: written\nwriter: roomia\nauthors: [opencode]\npath: src/a.rs\n---\nBody\n";
    assert!(in_review_sample(Kind::File, "files/review.rs.md"));
    assert!(!in_review_sample(Kind::File, "files/merge_queue.rs.md"));
    fixture.put("files/review.rs.md", written);
    fixture.put("files/merge_queue.rs.md", written);
    fixture.vault.commit(CODE_WRITER, "Notes")?;
    let plan = fixture.vault.review_plan()?;
    assert_eq!(plan.never, 1, "the counts cover the sample only");
    assert_eq!(plan.pending.len(), 1);
    assert_eq!(plan.pending[0].note, "files/review.rs.md");
    Ok(())
}

#[test]
fn costs_estimate_what_the_packet_of_the_first_notes_would() -> Result<()> {
    let fixture = Fixture::new();
    fixture.put("files/merge_queue.rs.md", STUB);
    fixture.put("concepts/Gate.md", "---\ntype: concept\n---\n# Gate\n");
    let batch = batch(vec![merge_item(), concept_item("Gate")]);
    let costs = fixture
        .vault
        .garden_costs(std::slice::from_ref(&batch), &inventory())?;
    for notes in 1..=2 {
        let part = &take_notes(std::slice::from_ref(&batch), &[], notes)[0];
        let packet = fixture.vault.garden_packet(part, &inventory())?;
        assert_eq!(costs[0].estimate(notes), estimate_tokens(&packet, notes));
    }
    assert_eq!(costs[0].estimate(0), 0);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Refresh in chunks
// ---------------------------------------------------------------------------------------------

#[test]
fn a_diff_over_the_cap_is_cut_into_chunks_that_cover_it() {
    let mut diff = String::from("diff --git a/src/x.rs b/src/x.rs\n");
    for hunk in 0..5 {
        diff.push_str(&format!("@@ -{hunk} +{hunk} @@\n"));
        for line in 0..140 {
            diff.push_str(&format!("+line {hunk} {line}\n"));
        }
    }
    let chunks = diff_chunks(&diff);
    assert!(chunks.len() > 1, "{chunks:?}");
    assert!(
        chunks
            .iter()
            .all(|chunk| chunk.lines().count() <= DIFF_LINES),
        "{chunks:?}"
    );
    assert_eq!(chunks.join("\n"), diff.trim_end_matches('\n'));
    // A diff within the cap is one chunk, byte for byte.
    let small = "diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b\n";
    assert_eq!(diff_chunks(small), vec![small.to_owned()]);
    assert!(diff_chunks("").is_empty());

    // 2.5 * DIFF_LINES diff lines and no hunk or file boundary inside: three chunks of
    // 300, 300 and 150 lines, in order, with no line lost or repeated.
    let mut diff = String::from("diff --git a/src/x.rs b/src/x.rs\n");
    for n in 0..(DIFF_LINES * 5 / 2 - 1) {
        diff.push_str(&format!("+line {n}\n"));
    }
    assert_eq!(diff.lines().count(), DIFF_LINES * 5 / 2);
    let chunks = diff_chunks(&diff);
    assert_eq!(chunks.len(), 3, "{chunks:?}");
    assert!(
        chunks
            .iter()
            .all(|chunk| chunk.lines().count() <= DIFF_LINES),
        "{chunks:?}"
    );
    assert_eq!(chunks.join("\n"), diff.trim_end_matches('\n'));

    // A diff under the cap is still one chunk, byte for byte.
    let small = diff.lines().take(DIFF_LINES).collect::<Vec<_>>().join("\n");
    assert_eq!(diff_chunks(&small), vec![small]);
}

/// A written file note anchored at `src/merge_queue.rs`, checked at the workspace's first
/// commit, plus a change of `lines` added source lines.
fn refresh_fixture(lines: usize) -> Result<Fixture> {
    let fixture = Fixture::new();
    let checked = fixture.vault.project_head().expect("a project head");
    let note = format!(
        "---\ntype: file\nsummary: \"merge_queue.rs: lands each job one at a time.\"\nstatus: written\nwriter: roomia\nauthors: [roomia]\npath: src/merge_queue.rs\nchecked: {checked}\n---\nOld merge_queue note.\n\n## Where it lives\n\nIn `src/merge_queue.rs`.\n\n## What it does\n\nIt merges.\n\n## How it works\n\nIt runs.\n"
    );
    fixture.put("files/merge_queue.rs.md", &note);
    fixture.vault.commit(CODE_WRITER, "Note")?;
    let source: String = (0..lines)
        .map(|n| format!("pub fn f{n}() {{}}\n"))
        .collect();
    fs::write(fixture.workspace.join("src/merge_queue.rs"), source)?;
    fixture.commit_workspace("Source change");
    Ok(fixture)
}

#[test]
fn a_large_refresh_is_applied_in_chunks_and_committed_once() -> Result<()> {
    let fixture = refresh_fixture(400)?;
    let mut item = merge_item();
    item.refresh = true;
    let batch = batch(vec![item]);
    let expected = fixture.vault.refresh_chunks(&batch.items[0])?;
    assert!(expected.len() > 1, "several chunks, got {expected:?}");

    let mut calls = 0;
    let mut packets: Vec<String> = Vec::new();
    let done = fixture
        .vault
        .garden_refresh(&batch, &inventory(), &mut |packet| {
            calls += 1;
            packets.push(packet.to_owned());
            let text = GOOD.replace(
                "Lands each finished job's checkout one at a time: merge, tests, then fast-forward.",
                &format!("Lands each finished job one at a time, chunk {calls}."),
            );
            Ok(GardenReply {
                text,
                account: "opencode".into(),
                job: Some("j1".into()),
            })
        })?;

    assert_eq!(calls, expected.len());
    assert_eq!(done.filed, ["files/merge_queue.rs.md"]);
    for (index, packet) in packets.iter().enumerate() {
        assert!(
            packet.contains(&format!("(part {} of {})", index + 1, expected.len())),
            "{packet}"
        );
        if index > 0 {
            assert!(
                packet.contains(&format!("chunk {index}.")),
                "packet {index} does not show the previous chunk:\n{packet}"
            );
        }
    }
    let text = fixture.read("files/merge_queue.rs.md");
    let note = Note::parse(&text);
    assert_eq!(note.status(), Some("written"));
    assert_eq!(note.checked(), fixture.vault.project_head().as_deref());
    assert!(text.contains(&format!("chunk {calls}.")));
    let author = fixture.last_author();
    assert!(
        author.starts_with("opencode Garden src (job j1)") || author.starts_with("roomia Link"),
        "{author}"
    );
    assert!(read_queue(&fixture.room)?.is_empty());
    Ok(())
}

#[test]
fn a_refresh_within_the_cap_stays_one_chunk() -> Result<()> {
    let fixture = refresh_fixture(2)?;
    let mut item = merge_item();
    item.refresh = true;
    let chunks = fixture.vault.refresh_chunks(&item)?;
    assert_eq!(chunks.len(), 1);
    let batch = batch(vec![item]);
    let packet = fixture.vault.garden_packet(&batch, &inventory())?;
    assert!(
        packet.contains("Changes to `src/merge_queue.rs` since the note was checked:"),
        "{packet}"
    );
    assert!(!packet.contains("(part 1 of 1)"), "{packet}");
    Ok(())
}

#[test]
fn the_plan_estimate_counts_every_chunk_of_a_large_refresh() -> Result<()> {
    let fixture = refresh_fixture(700)?;
    let mut item = merge_item();
    item.refresh = true;
    let batch = batch(vec![item]);
    let chunks = fixture.vault.refresh_chunks(&batch.items[0])?;
    assert!(chunks.len() > 1, "several chunks, got {chunks:?}");
    let costs = fixture
        .vault
        .garden_costs(std::slice::from_ref(&batch), &inventory())?;
    assert_eq!(costs[0].calls, vec![chunks.len()]);

    // What the calls really cost: one estimate per chunk packet. The plan's estimate
    // rounds once for all of them, so it is short by less than one chunk's rounding.
    let text = fixture.read("files/merge_queue.rs.md");
    let per_call: u64 = chunks
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            fixture
                .vault
                .chunk_packet(
                    &batch.items[0],
                    &inventory(),
                    &text,
                    chunk,
                    index + 1,
                    chunks.len(),
                )
                .map(|packet| estimate_tokens(&packet, 1))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .sum();
    let estimate = costs[0].estimate(1);
    assert!(
        estimate <= per_call && per_call - estimate < chunks.len() as u64,
        "estimate {estimate}, the {per_call} tokens of {} calls",
        chunks.len()
    );
    Ok(())
}

fn queued_in(folder: &str, count: usize) -> Vec<BatchItem> {
    (0..count)
        .map(|n| BatchItem {
            note: format!("files/{folder}-{n}.rs.md"),
            title: format!("{folder}-{n}.rs"),
            kind: Kind::File,
            source: Some(format!("{folder}/f{n}.rs")),
            lines: 10,
            outline: false,
            priority: PRIORITY_STUB,
            reason: Some("stale".into()),
            refresh: true,
        })
        .collect()
}

fn folder_batch(folder: &str, count: usize) -> Batch {
    Batch {
        id: folder.into(),
        group: folder.into(),
        items: queued_in(folder, count),
    }
}

#[test]
fn a_folder_starts_a_batch_only_at_the_note_threshold() {
    let batches = [folder_batch("src", AUTO_BATCH_NOTES - 1)];
    assert!(auto_batches(&batches, 2, 4, 300_000, &|_| 1).is_empty());

    let batches = [folder_batch("src", AUTO_BATCH_NOTES)];
    let started = auto_batches(&batches, 2, 4, 300_000, &|_| 1);
    assert_eq!(started, batches);
}

#[test]
fn queued_notes_in_different_folders_do_not_count_together() {
    let batches = [folder_batch("src", 5), folder_batch("lib", 5)];
    assert!(auto_batches(&batches, 2, 4, 300_000, &|_| 1).is_empty());
}

#[test]
fn auto_batches_respect_parallel_chairs_and_tokens() {
    let batches = [
        folder_batch("a", 8),
        folder_batch("b", 8),
        folder_batch("c", 8),
    ];
    let free =
        |parallel, chairs, tokens| auto_batches(&batches, parallel, chairs, tokens, &|_| 100).len();
    assert_eq!(free(2, 5, 1_000), 2);
    assert_eq!(free(5, 1, 1_000), 1);
    assert_eq!(free(5, 5, 250), 2);
    assert_eq!(free(5, 0, 1_000), 0);
}

#[test]
fn review_models_uses_cached_opencode_catalog_unless_routing_lists_models() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let room = crate::room::Room::init(dir.path().join("room"))?;
    let cache = dir.path().join("opencode-models.json");
    let config = crate::adapter::Config {
        home: dir.path().to_owned(),
        ..crate::adapter::Config::default()
    };

    let settings = crate::route::Settings::load(room.path())?;
    let opencode = crate::instances::Instance::resolve(&room, &settings, "opencode")?;

    // Missing cache returns empty without running the CLI.
    assert!(review_models_with(&opencode, &settings, &config, Some(&cache)).is_empty());

    // Cached catalog fills ReviewAgent.models when routing.toml has no models list.
    fs::write(
        &cache,
        r#"{"models":["cheapllm/deepseek-v4","opencode/big-pickle"],"disabled":["paid/off"]}"#,
    )?;
    assert_eq!(
        review_models_with(&opencode, &settings, &config, Some(&cache)),
        ["cheapllm/deepseek-v4", "opencode/big-pickle"]
    );

    // An explicit routing.toml models list overrides the cached catalog.
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nmodels = [\"opencode/only\"]\n",
    )?;
    let restricted = crate::route::Settings::load(room.path())?;
    let opencode = crate::instances::Instance::resolve(&room, &restricted, "opencode")?;
    assert_eq!(
        review_models_with(&opencode, &restricted, &config, Some(&cache)),
        ["opencode/only"]
    );
    Ok(())
}
