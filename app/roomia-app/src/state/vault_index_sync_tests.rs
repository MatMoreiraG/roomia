use std::{collections::HashMap, fs, path::Path};

use roomia_core::vault::stale::Staleness;

use super::*;
use crate::state::hardware::HardwareLevel;
use crate::state::vault_index::{BuildMeta, SourceNote, VaultIndex, build, critical_hash};

const BUILT_AT: i64 = 1_765_000_000_000_000_000;
/// Well before `BUILT_AT`, outside the untrusted-mtime window.
const OLD: i64 = BUILT_AT - 3_600_000_000_000;

fn meta() -> BuildMeta {
    BuildMeta {
        app_version: "test".to_owned(),
        vault_id: 7,
        head: Some("aaa".to_owned()),
        built_at_ns: BUILT_AT,
        map_seed: 1,
        critical_hash: critical_hash(&[]),
        wiki: true,
    }
}

fn note(path: &str, body: &str) -> SourceNote {
    let text = format!("---\ntype: knowledge\nsummary: {path}\n---\n{body}\n");
    SourceNote {
        path: path.to_owned(),
        size: text.len() as u64,
        text,
        state: Staleness::Fresh,
        mtime_ns: OLD,
    }
}

fn fixture() -> (VaultIndex, Vec<StatRow>) {
    let notes = vec![
        note("a/one.md", "[[two]]"),
        note("a/two.md", ""),
        note("b/three.md", "[[one]]"),
    ];
    let rows = notes
        .iter()
        .map(|n| StatRow {
            path: n.path.clone(),
            size: n.size,
            mtime_ns: n.mtime_ns,
        })
        .collect();
    (build(&meta(), &notes).unwrap(), rows)
}

#[test]
fn second_writer_is_refused_until_the_first_lets_go() {
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("cache/vault/index.bin");
    let first = IndexLock::try_acquire(&index).unwrap();
    assert!(first.is_some(), "a free index can be locked");
    assert!(
        IndexLock::path_for(&index).exists(),
        "the lock file sits next to the index"
    );
    assert_eq!(
        IndexLock::path_for(&index),
        dir.path().join("cache/vault/index.lock")
    );
    // A second open of the lock file (as another app instance would) cannot take it.
    assert!(IndexLock::try_acquire(&index).unwrap().is_none());
    assert!(IndexLock::try_acquire(&index).unwrap().is_none());
    drop(first);
    let again = IndexLock::try_acquire(&index).unwrap();
    assert!(again.is_some(), "dropping the lock releases it");
    // The lock never touches the index file itself.
    assert!(!index.exists());
}

#[test]
fn locks_of_two_vaults_do_not_interfere() {
    let dir = tempfile::tempdir().unwrap();
    let one = IndexLock::try_acquire(&dir.path().join("1/index.bin")).unwrap();
    let two = IndexLock::try_acquire(&dir.path().join("2/index.bin")).unwrap();
    assert!(one.is_some() && two.is_some());
}

#[test]
fn indexed_paths_follow_the_vault_listing() {
    for yes in [
        "Start.md",
        "Guide.md",
        "knowledge/how.md",
        "log/2026/today.md",
        "sessions/2026-12/Job ab12c (2026-12-06).md",
        "templates.md",
        "a/index.md",
        "a/templates/x.md",
        "a/wiki/x.md",
        "wiki.md",
    ] {
        assert!(is_indexed_path(yes, true), "{yes}");
        assert!(is_indexed_path(yes, false), "{yes}");
    }
    // The wiki's pages follow the room's setting.
    for page in ["wiki/Home.md", "wiki/files/src/lib.rs.md"] {
        assert!(is_indexed_path(page, true), "{page}");
        assert!(!is_indexed_path(page, false), "{page}");
    }
    for no in [
        "index.md",
        "templates/knowledge.md",
        ".obsidian/x.md",
        "a/.hidden/x.md",
        "a/.x.md",
        "notes.txt",
        "a//b.md",
        "wiki/.x.md",
        "wiki/data.json",
        "",
    ] {
        assert!(!is_indexed_path(no, true), "{no}");
    }
}

#[test]
fn stat_walk_lists_only_indexed_notes_and_reads_no_content() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (path, text) in [
        ("Start.md", "start"),
        ("index.md", "skip"),
        ("knowledge/how.md", "hello"),
        ("log/day.md", "log"),
        ("templates/t.md", "skip"),
        (".git/x.md", "skip"),
        ("knowledge/.draft.md", "skip"),
        ("knowledge/data.json", "skip"),
        ("wiki/Home.md", "home"),
        ("wiki/files/src/lib.rs.md", "page"),
    ] {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    let rows = stat_walk(root, true);
    let paths: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
    let notes = ["Start.md", "knowledge/how.md", "log/day.md"];
    assert_eq!(paths[..3], notes);
    assert_eq!(paths[3..], ["wiki/Home.md", "wiki/files/src/lib.rs.md"]);
    let off = stat_walk(root, false);
    assert_eq!(off, rows[..3], "with the wiki off only the notes are left");
    assert_eq!(rows[1].size, 5);
    assert!(rows[1].mtime_ns > 0);
}

#[test]
fn nothing_changed_keeps_the_index_without_reading() {
    let (index, rows) = fixture();
    assert_eq!(
        refresh_plan(&index, &meta(), None, &rows, &HashMap::new()),
        Refresh::Keep
    );
    // A staleness that matches the record is no change either.
    let states = HashMap::from([("a/one.md".to_owned(), Staleness::Fresh)]);
    assert_eq!(
        refresh_plan(&index, &meta(), None, &rows, &states),
        Refresh::Keep
    );
}

#[test]
fn a_moved_head_reads_only_what_git_says_changed() {
    let (index, rows) = fixture();
    let moved = BuildMeta {
        head: Some("bbb".to_owned()),
        ..meta()
    };
    let diff = vec!["a/two.md".to_owned()];
    assert_eq!(
        refresh_plan(&index, &moved, Some(&diff), &rows, &HashMap::new()),
        Refresh::Update(diff.clone())
    );
    // HEAD moved but nothing indexed changed (a commit outside the notes): save the header only.
    assert_eq!(
        refresh_plan(&index, &moved, Some(&[][..]), &rows, &HashMap::new()),
        Refresh::Update(Vec::new())
    );
}

#[test]
fn stat_changes_and_staleness_changes_are_read_again() {
    let (index, mut rows) = fixture();
    rows[2].mtime_ns += 1;
    rows.push(StatRow {
        path: "c/new.md".to_owned(),
        size: 3,
        mtime_ns: OLD,
    });
    rows.remove(0);
    let states = HashMap::from([("a/two.md".to_owned(), Staleness::MaybeOutdated)]);
    assert_eq!(
        refresh_plan(&index, &meta(), None, &rows, &states),
        Refresh::Update(vec![
            "a/one.md".to_owned(),
            "a/two.md".to_owned(),
            "b/three.md".to_owned(),
            "c/new.md".to_owned(),
        ])
    );
}

#[test]
fn a_new_critical_list_map_seed_or_wiki_setting_rewrites_the_header() {
    let (index, rows) = fixture();
    for meta in [
        BuildMeta {
            critical_hash: critical_hash(&["decisions/".to_owned()]),
            ..meta()
        },
        BuildMeta {
            map_seed: 2,
            ..meta()
        },
        BuildMeta {
            wiki: false,
            ..meta()
        },
    ] {
        assert_eq!(
            refresh_plan(&index, &meta, None, &rows, &HashMap::new()),
            Refresh::Update(Vec::new())
        );
    }
}

#[test]
fn git_is_asked_only_when_both_heads_are_known_and_differ() {
    assert_eq!(needs_git_diff(Some("a"), Some("b")), Some("a"));
    assert_eq!(needs_git_diff(Some("a"), Some("a")), None);
    assert_eq!(needs_git_diff(None, Some("b")), None);
    assert_eq!(needs_git_diff(Some("a"), None), None);
}

#[test]
fn stat_walk_periodic_gates_the_walk_by_level() {
    for level in [
        HardwareLevel::Auto,
        HardwareLevel::Medium,
        HardwareLevel::High,
        HardwareLevel::Max,
    ] {
        assert!(stat_walk_periodic(level), "{level:?}");
    }
    assert!(!stat_walk_periodic(HardwareLevel::Light));
}

#[test]
fn disk_source_takes_staleness_from_the_read_then_the_old_record() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("a")).unwrap();
    fs::write(root.join("a/one.md"), "one").unwrap();
    fs::write(root.join("a/two.md"), "two").unwrap();
    fs::write(root.join("a/new.md"), "new").unwrap();
    let (index, _) = fixture();
    let states = HashMap::from([("a/one.md".to_owned(), Staleness::AnchorLost)]);
    let mut source = DiskSource {
        root,
        states: &states,
        old: Some(&index),
        wiki: true,
        reads: 0,
    };
    let state = |source: &mut DiskSource, path: &str| source.read(path).unwrap().state;
    assert_eq!(state(&mut source, "a/one.md"), Staleness::AnchorLost);
    assert_eq!(state(&mut source, "a/two.md"), Staleness::Fresh);
    assert_eq!(state(&mut source, "a/new.md"), Staleness::Unknown);
    assert!(source.read("a/gone.md").is_none());
    assert!(source.read("../escape.md").is_none());
    assert!(source.read(".git/x.md").is_none());
    assert_eq!(source.reads, 3);
    // A page is never stale, and reads as gone once the wiki is off.
    fs::create_dir_all(root.join("wiki")).unwrap();
    fs::write(root.join("wiki/Home.md"), "home").unwrap();
    assert_eq!(state(&mut source, "wiki/Home.md"), Staleness::Fresh);
    source.wiki = false;
    assert!(source.read("wiki/Home.md").is_none());
    let read = source.read("a/one.md").unwrap();
    assert_eq!(read.text, "one");
    assert_eq!(read.size, 3);
    assert!(Path::new(&root.join(&read.path)).is_file());
}
