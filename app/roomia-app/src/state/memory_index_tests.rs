//! Tests for `memory_index`: the cached answers equal the plain functions in `memory.rs`.

use std::{path::Path, sync::Arc, time::Instant};

use roomia_core::vault::{note::Note, stale::Staleness};

use super::{
    memory::{
        MemoryNote, MemoryTab, Snapshot, backlinks, bulletin_entries, search,
        tests::synthetic_notes,
    },
    memory_index::{Backlinks, ResolveIndex},
    note_tree,
};

fn note(path: &str, front: &str, body: &str) -> MemoryNote {
    MemoryNote {
        path: path.into(),
        note: Note::parse(&format!("---\n{front}\n---\n{body}")),
        state: Staleness::Fresh,
    }
}

/// Links of every kind the app resolves: path, with and without `.md`, `./`, `#heading`,
/// `|alias`, alias, stem, summary (any case), a link to itself, a dead link, a twin path.
fn tricky() -> Vec<MemoryNote> {
    vec![
        note(
            "files/a.md",
            "summary: Alpha note",
            "[[b]] [[./files/c.md]] [[Zed]]",
        ),
        note(
            "files/b.md",
            "aliases: [Bee, Bravo]",
            "[[a#Heading]] [[b]] [[nowhere]]",
        ),
        note(
            "concepts/c.md",
            "summary: The C",
            "[[the c]] [[BEE]] [[a|shown]]",
        ),
        note("files/c.md", "", "[[c]] [[files/b]] [[alpha NOTE]]"),
        note("files/dup.md", "", "[[b]]"),
        note("files/dup.md", "", "[[dup]] [[b]]"),
        note(
            "other.md",
            "aliases: [Zed]",
            "[[ ]] [[#only]] [[concepts/c]]",
        ),
    ]
}

fn snapshot(notes: Vec<MemoryNote>) -> Snapshot {
    Snapshot::new("/v".into(), notes, false, vec![], 0)
}

fn tab_with(notes: Vec<MemoryNote>) -> MemoryTab {
    let room = Path::new("/tmp/room");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    tab.set_snapshot(room, Ok(snapshot(notes)));
    tab.settle_graph();
    tab
}

/// The rows the way `tree_rows` computed them before the cache.
fn old_rows(tab: &MemoryTab) -> Vec<note_tree::Row> {
    let notes = tab.notes();
    let paths: Vec<String> = search(notes, &tab.search)
        .iter()
        .map(|&i| notes[i].path.clone())
        .collect();
    note_tree::flatten(
        &note_tree::build_tree(&paths),
        &tab.open_folders_for_test(),
        !tab.search.trim().is_empty(),
    )
}

#[test]
fn links_resolve_by_path_then_title_then_alias_then_summary() {
    let notes = vec![
        note("archive/old/Chair.md", "", ""),
        note("decisions/seat.md", "aliases: [Chair, Bench]", ""),
        note("knowledge/Chair.md", "summary: Bench", ""),
        note("concepts/Chair.md", "summary: Stool", ""),
    ];
    let index = ResolveIndex::new(&notes);
    for (link, wanted) in [
        // Title beats alias; the shallowest, then alphabetically first, title wins.
        ("chair", Some(3)),
        ("knowledge/Chair", Some(2)),
        ("./knowledge/chair.md#Limits|here", Some(2)),
        ("knowledge/Chair\\|seat", Some(2)),
        // A path never opens a note in another folder.
        ("files/Chair", None),
        ("bench", Some(1)),
        ("stool", Some(3)),
        ("", None),
    ] {
        assert_eq!(index.resolve(link), wanted, "{link:?}");
    }
}

#[test]
fn wiki_pages_are_reached_by_path_and_never_by_title() {
    let notes = vec![
        note("decisions/lib.rs.md", "", ""),
        note("wiki/Home.md", "", ""),
        note("wiki/files/notes.md.md", "", ""),
        note("wiki/files/src/lib.rs.md", "", ""),
        note("zeta/last.md", "", ""),
    ];
    let index = ResolveIndex::new(&notes);
    for (link, wanted) in [
        ("lib.rs", Some(0)),
        ("Home", None),
        ("wiki/home", Some(1)),
        ("wiki/files/notes.md", Some(2)),
        ("wiki/files/src/lib.rs|the library", Some(3)),
        ("wiki/files/src/lib.rs.md", Some(3)),
        ("wiki/files/gone.rs", None),
        ("last", Some(4)),
    ] {
        assert_eq!(index.resolve(link), wanted, "{link:?}");
    }
}

#[test]
fn backlinks_index_equals_the_old_function_on_fixtures() {
    for notes in [
        tricky(),
        synthetic_notes(400, 7),
        synthetic_notes(1, 1),
        Vec::new(),
    ] {
        let index = Backlinks::build(&notes);
        for note in &notes {
            assert_eq!(
                index.to(&note.path),
                backlinks(&notes, &note.path),
                "{}",
                note.path
            );
        }
        assert_eq!(index.to("missing.md"), backlinks(&notes, "missing.md"));
    }
}

#[test]
fn cached_lists_equal_the_plain_functions_and_search_is_unchanged() {
    let mut tab = tab_with(synthetic_notes(300, 3));
    for query in ["", "  ", "n-1", "FILES/", "writer", "zzz-none", " n-2 "] {
        tab.search = query.to_owned();
        assert_eq!(
            tab.visible_indices(),
            search(tab.notes(), query),
            "{query:?}"
        );
        assert_eq!(*tab.tree_rows(), old_rows(&tab), "{query:?}");
        assert_eq!(*tab.tree_rows(), old_rows(&tab), "second call, {query:?}");
    }
    tab.search.clear();
    tab.toggle_folder("files");
    assert_eq!(*tab.tree_rows(), old_rows(&tab), "an opened folder");
    tab.toggle_folder("files");
    assert_eq!(*tab.tree_rows(), old_rows(&tab), "a closed folder");
    assert_eq!(
        *tab.bulletin_entries(),
        bulletin_entries(tab.notes(), None, &tab.bulletin_filter)
    );
}

#[test]
fn backlinks_of_the_selection_match_and_the_caches_follow_the_snapshot() {
    let mut tab = tab_with(tricky());
    tab.select("files/b.md");
    assert_eq!(tab.backlinks(), backlinks(tab.notes(), "files/b.md"));
    assert!(!tab.backlinks().is_empty());
    tab.search = "files".into();
    let before = tab.tree_rows();
    assert!(
        Arc::ptr_eq(&before, &tab.tree_rows()),
        "a second call reuses the rows"
    );

    // A new read: one more note that links to b and matches the search.
    let mut notes = tricky();
    notes.push(note("files/new.md", "", "[[b]]"));
    let room = Path::new("/tmp/room");
    tab.set_snapshot(room, Ok(snapshot(notes)));
    tab.settle_graph();
    assert_eq!(tab.backlinks(), backlinks(tab.notes(), "files/b.md"));
    assert!(tab.backlinks().contains(&7));
    assert!(
        !Arc::ptr_eq(&before, &tab.tree_rows()),
        "the snapshot changed"
    );
    assert_eq!(*tab.tree_rows(), old_rows(&tab));
    assert!(tab.tree_rows().iter().any(|row| row.path == "files/new.md"));

    // Another room starts empty.
    tab.show_room(Path::new("/tmp/other"));
    assert!(tab.tree_rows().is_empty());
    assert!(tab.backlinks().is_empty());
}

#[test]
fn bulletin_caches_follow_the_filter_and_the_snapshot() {
    let session = |path: &str, agent: &str| {
        note(
            path,
            &format!("type: session\nagent: {agent}\noutcome: ok"),
            "done",
        )
    };
    let mut tab = tab_with(vec![
        session("sessions/a.md", "x"),
        session("sessions/b.md", "y"),
    ]);
    assert_eq!(
        *tab.all_bulletin_entries(),
        bulletin_entries(tab.notes(), None, &Default::default())
    );
    let all = tab.all_bulletin_entries().len();
    assert_eq!(tab.bulletin_agents().len(), if all == 0 { 0 } else { 2 });
    tab.bulletin_filter.agent = Some("x".into());
    assert_eq!(
        *tab.bulletin_entries(),
        bulletin_entries(tab.notes(), None, &tab.bulletin_filter)
    );
    tab.bulletin_filter.clear();
    assert_eq!(tab.bulletin_entries().len(), all);
    let room = Path::new("/tmp/room");
    tab.set_snapshot(room, Ok(snapshot(vec![session("sessions/c.md", "z")])));
    tab.settle_graph();
    assert_eq!(
        *tab.all_bulletin_entries(),
        bulletin_entries(tab.notes(), None, &Default::default())
    );
    assert!(tab.bulletin_agents().iter().all(|agent| agent == "z"));
}

#[test]
fn the_stamp_changes_with_any_note_and_not_otherwise() {
    let base = || Snapshot::new("/v".into(), tricky(), false, vec![], 5);
    assert_eq!(base().stamp, base().stamp);
    assert!(Snapshot::same_read(&Ok(base()), &Ok(base())));
    let with = |notes| Snapshot::new("/v".into(), notes, false, vec![], 5).stamp;
    let mut edited = tricky();
    edited[2].note.body.push('x');
    assert_ne!(with(edited), base().stamp);
    let mut stale = tricky();
    stale[0].state = Staleness::MaybeOutdated;
    assert_ne!(with(stale), base().stamp);
    assert_ne!(
        Snapshot::new("/v".into(), tricky(), false, vec![], 6).stamp,
        base().stamp
    );
    let mut fewer = tricky();
    fewer.pop();
    assert_ne!(with(fewer), base().stamp);
    assert!(!Snapshot::same_read(&Ok(base()), &Err("x".into())));
    assert!(Snapshot::same_read(&Err("x".into()), &Err("x".into())));
}

/// Before/after for 5k notes: the old per-render work (search + tree twice, backlinks, recent
/// and three bulletin scans) next to the cached render and the once-per-snapshot build. Run
/// `cargo test --release --manifest-path app/Cargo.toml render_work_5k -- --ignored --nocapture`.
#[test]
#[ignore = "timing"]
fn render_work_5k() {
    let mut tab = tab_with(synthetic_notes(5_000, 11));
    tab.select("files/n-4996.md");
    let path = "files/n-4996.md";
    let time = |label: &str, runs: u32, mut f: Box<dyn FnMut() + '_>| {
        let start = Instant::now();
        for _ in 0..runs {
            f();
        }
        let each = start.elapsed() / runs;
        eprintln!("{label}: {each:?}");
        each
    };
    let old_tree = time(
        "old: tree twice per render",
        5,
        Box::new(|| {
            for _ in 0..2 {
                std::hint::black_box(old_rows(&tab));
            }
        }),
    );
    let old_back = time(
        "old: backlinks per render",
        1,
        Box::new(|| {
            std::hint::black_box(backlinks(tab.notes(), path));
        }),
    );
    let old_other = time(
        "old: 3 bulletin scans",
        5,
        Box::new(|| {
            for _ in 0..3 {
                std::hint::black_box(bulletin_entries(tab.notes(), None, &tab.bulletin_filter));
            }
        }),
    );
    let first = time(
        "new: first render after a snapshot (builds everything)",
        1,
        Box::new(|| {
            std::hint::black_box(tab.tree_rows());
            std::hint::black_box(tab.backlinks());
            std::hint::black_box(tab.bulletin_agents());
        }),
    );
    let cached = time(
        "new: later render (cache hits)",
        1000,
        Box::new(|| {
            std::hint::black_box(tab.tree_rows());
            std::hint::black_box(tab.tree_rows());
            std::hint::black_box(tab.backlinks());
            std::hint::black_box(tab.bulletin_agents());
        }),
    );
    eprintln!(
        "old per render: {:?}; new first: {first:?}; new later: {cached:?}",
        old_tree + old_back + old_other
    );
}
