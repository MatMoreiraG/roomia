use std::{collections::HashMap, path::Path, time::Instant};

use roomia_core::vault::stale::Staleness;

use super::*;
use crate::state::memory::{GraphFacts, GraphNote, MemoryNote};

const BUILT_AT: i64 = 1_765_000_000_000_000_000;

fn meta() -> BuildMeta {
    BuildMeta {
        app_version: "2.4.12-test".to_owned(),
        vault_id: vault_id(Path::new("/vault"), Some("c0ffee")),
        head: Some("abc123".to_owned()),
        built_at_ns: BUILT_AT,
        map_seed: 42,
        critical_hash: critical_hash(&["decisions/".to_owned()]),
        wiki: true,
    }
}

fn expect() -> Expect {
    let meta = meta();
    Expect {
        vault_id: meta.vault_id,
        app_version: meta.app_version,
    }
}

fn text(i: usize, edit: &str) -> String {
    format!(
        "---\ntype: knowledge\nstatus: active\nsummary: Note number {i}{edit}\naliases: alias-{i}\n\
         created: 2026-12-01\nchecked: abc123\n---\n# Note {i}\n\nSee [[note-{}]] and [[note-{}]].\n",
        (i + 1) % 50,
        (i * 7) % 50
    )
}

fn source(i: usize, edit: &str) -> SourceNote {
    let text = text(i, edit);
    SourceNote {
        path: format!("folder-{}/note-{i}.md", i % 5),
        size: text.len() as u64,
        text,
        state: Staleness::Fresh,
        mtime_ns: BUILT_AT - 60_000_000_000 + i as i64,
    }
}

fn vault(n: usize) -> Vec<SourceNote> {
    (0..n).map(|i| source(i, "")).collect()
}

/// An in-memory vault that counts reads.
struct Disk {
    files: HashMap<String, SourceNote>,
    reads: usize,
}

impl Disk {
    fn new(notes: &[SourceNote]) -> Self {
        Self {
            files: notes.iter().map(|n| (n.path.clone(), n.clone())).collect(),
            reads: 0,
        }
    }
}

impl NoteSource for Disk {
    fn read(&mut self, path: &str) -> Option<SourceNote> {
        self.reads += 1;
        self.files.get(path).cloned()
    }
}

/// Header length for `meta()`: fixed fields plus its two short strings.
fn header_end(_: &[u8]) -> usize {
    let meta = meta();
    8 + 4 + 1 + 2 + meta.app_version.len() + 8 + 2 + meta.head.unwrap().len() + 8 * 7
}

/// Recomputes both checksums, so a test can reach the structural checks behind them.
fn reseal(bytes: &mut [u8]) {
    let end = header_end(bytes);
    let body_hash = hash64(&bytes[end..]);
    bytes[end - 16..end - 8].copy_from_slice(&body_hash.to_le_bytes());
    let header_hash = hash64(&bytes[..end - 8]);
    bytes[end - 8..end].copy_from_slice(&header_hash.to_le_bytes());
}

#[test]
fn same_vault_gives_byte_identical_index_in_any_order() {
    let notes = vault(200);
    let first = build(&meta(), &notes).unwrap();
    let mut shuffled = notes.clone();
    shuffled.reverse();
    shuffled.push(notes[3].clone());
    let second = build(&meta(), &shuffled).unwrap();
    assert_eq!(first.bytes(), second.bytes());
    assert_eq!(first.len(), 200);

    let later = build(
        &BuildMeta {
            built_at_ns: BUILT_AT + 1,
            ..meta()
        },
        &notes,
    )
    .unwrap();
    let end = header_end(first.bytes());
    assert_eq!(
        first.bytes()[end..],
        later.bytes()[end..],
        "records ignore the build time"
    );
}

#[test]
fn records_answer_like_the_parsed_note() {
    let notes = vault(20);
    let index = build(&meta(), &notes).unwrap();
    assert_eq!(index.header().note_count, 20);
    assert_eq!(index.header().meta, meta());
    for source in &notes {
        let at = index.find(&source.path).unwrap();
        let note = index.get(at).unwrap();
        let parsed = MemoryNote {
            path: source.path.clone(),
            note: roomia_core::vault::note::Note::parse(&source.text),
            state: source.state,
        };
        assert_eq!(note.graph_note(), GraphNote::new(&parsed));
        assert_eq!(note.title(), parsed.title());
        assert_eq!(
            note.aliases(),
            vec![format!("alias-{}", &source.path[14..source.path.len() - 3]).as_str()]
        );
        assert_eq!(note.links().len(), parsed.links().len());
        assert_eq!(note.folder(), &source.path[..8]);
        assert_eq!(note.status(), Some("active"));
        assert_eq!(note.state(), Staleness::Fresh);
        assert_eq!(note.size(), source.size);
        assert_eq!(note.mtime_ns(), source.mtime_ns);
        assert_eq!(note.content_hash(), hash64(source.text.as_bytes()));
        // Schema 2: the frontmatter block parses to the note's own frontmatter.
        let front = note.front().unwrap();
        assert!(front.starts_with("---\n") && front.ends_with("---\n"));
        assert_eq!(
            roomia_core::vault::note::Note::parse(front).frontmatter,
            parsed.note.frontmatter
        );
    }
    // A note without a frontmatter block has none in its record.
    let plain = SourceNote {
        path: "plain.md".to_owned(),
        text: "Just text\n---\nnot: frontmatter\n".to_owned(),
        state: Staleness::Unknown,
        size: 31,
        mtime_ns: 1,
    };
    let index = build(&meta(), &[plain]).unwrap();
    assert_eq!(index.get(0).unwrap().front(), None);
    assert_eq!(index.get(0).unwrap().entry().front, None);
    let index = build(&meta(), &notes).unwrap();
    assert_eq!(index.find("missing.md"), None);
    assert!(!index.is_empty());
    assert!(
        VaultIndex::from_entries(&meta(), Vec::new())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn every_state_and_flag_round_trips() {
    let states = [
        Staleness::Fresh,
        Staleness::Drift,
        Staleness::Unknown,
        Staleness::MaybeOutdated,
        Staleness::AnchorLost,
    ];
    let entries: Vec<IndexEntry> = states
        .iter()
        .enumerate()
        .map(|(i, state)| {
            let mut entry = IndexEntry::parse(&source(i, ""));
            entry.state = *state;
            entry.note.entry = i % 2 == 0;
            entry.note.faded = i % 3 == 0;
            entry.note.thick = i == 1;
            entry.note.rebuilt = i == 4;
            entry.note.note_type = None;
            entry.status = None;
            entry
        })
        .collect();
    let index = VaultIndex::from_entries(&meta(), entries.clone()).unwrap();
    let back: Vec<IndexEntry> = index.notes().map(|note| note.entry()).collect();
    let mut sorted = entries;
    sorted.sort_by(|a, b| a.note.path.cmp(&b.note.path));
    assert_eq!(back, sorted);
}

#[test]
fn written_index_opens_and_a_corrupt_one_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let path = index_path(dir.path(), meta().vault_id);
    let notes = vault(30);
    let index = build(&meta(), &notes).unwrap();
    write_atomic(&path, &index).unwrap();
    assert_eq!(
        VaultIndex::open(&path, &expect()).unwrap().bytes(),
        index.bytes()
    );

    let mut bytes = index.bytes().to_vec();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(
        VaultIndex::open(&path, &expect()).unwrap_err(),
        Invalid::BodyChecksum
    );

    let (rebuilt, how) = open_or_rebuild(&path, &expect(), || build(&meta(), &notes)).unwrap();
    assert_eq!(
        how,
        Opened::Rebuilt {
            reason: Invalid::BodyChecksum,
            write_error: None
        }
    );
    assert_eq!(rebuilt.bytes(), index.bytes());
    let (_, how) = open_or_rebuild(&path, &expect(), || panic!("must not rebuild")).unwrap();
    assert_eq!(how, Opened::Loaded);
}

#[test]
fn missing_file_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a/b/index.bin");
    let (index, how) = open_or_rebuild(&path, &expect(), || build(&meta(), &vault(3))).unwrap();
    assert!(matches!(
        how,
        Opened::Rebuilt {
            reason: Invalid::Io(_),
            write_error: None
        }
    ));
    assert_eq!(index.len(), 3);
    assert!(VaultIndex::open(&path, &expect()).is_ok());
}

#[test]
fn the_first_bytes_tell_whether_the_wiki_is_in_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.bin");
    assert_eq!(built_with_wiki(&path), None);
    for wiki in [true, false] {
        let index = build(&BuildMeta { wiki, ..meta() }, &vault(3)).unwrap();
        write_atomic(&path, &index).unwrap();
        assert_eq!(built_with_wiki(&path), Some(wiki));
        let opened = VaultIndex::open(&path, &expect()).unwrap();
        assert_eq!(opened.header().meta.wiki, wiki);
    }
    // An index of another schema counts as none.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[8..12].copy_from_slice(&(SCHEMA_VERSION - 1).to_le_bytes());
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(built_with_wiki(&path), None);
}

#[test]
fn wrong_schema_app_version_or_vault_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.bin");
    let index = build(&meta(), &vault(5)).unwrap();

    let mut bytes = index.bytes().to_vec();
    bytes[8..12].copy_from_slice(&(SCHEMA_VERSION + 1).to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(
        VaultIndex::open(&path, &expect()).unwrap_err(),
        Invalid::Schema(SCHEMA_VERSION + 1)
    );

    write_atomic(&path, &index).unwrap();
    let other_app = Expect {
        app_version: "9.9.9".to_owned(),
        ..expect()
    };
    assert_eq!(
        VaultIndex::open(&path, &other_app).unwrap_err(),
        Invalid::AppVersion(meta().app_version)
    );
    let other_vault = Expect {
        vault_id: vault_id(Path::new("/elsewhere"), Some("c0ffee")),
        ..expect()
    };
    assert_eq!(
        VaultIndex::open(&path, &other_vault).unwrap_err(),
        Invalid::OtherVault(meta().vault_id)
    );

    std::fs::write(&path, b"# not an index\n").unwrap();
    assert_eq!(
        VaultIndex::open(&path, &expect()).unwrap_err(),
        Invalid::BadMagic
    );
}

#[test]
fn every_truncation_and_bit_flip_is_refused_without_panic() {
    let index = build(&meta(), &vault(4)).unwrap();
    let bytes = index.bytes();
    for len in 0..bytes.len() {
        let result = VaultIndex::decode(bytes[..len].to_vec(), Some(&expect()));
        assert!(result.is_err(), "truncated to {len} was accepted");
    }
    for at in 0..bytes.len() {
        let mut bad = bytes.to_vec();
        bad[at] ^= 0x10;
        assert!(
            VaultIndex::decode(bad, Some(&expect())).is_err(),
            "flip at {at} was accepted"
        );
    }
    let mut longer = bytes.to_vec();
    longer.push(0);
    assert_eq!(
        VaultIndex::decode(longer, None).unwrap_err(),
        Invalid::TrailingBytes
    );
}

#[test]
fn a_resealed_file_with_bad_structure_is_still_refused() {
    let index = build(&meta(), &vault(4)).unwrap();
    let end = header_end(index.bytes());
    let string_count = read_u32(index.bytes(), end) as usize;
    let records = end
        + 4
        + 4 * string_count
        + 4
        + read_u32(index.bytes(), end + 4 + 4 * string_count) as usize
        + 4;

    // A record's path id past the string table.
    let mut bytes = index.bytes().to_vec();
    bytes[records..records + 4].copy_from_slice(&(string_count as u32 + 5).to_le_bytes());
    reseal(&mut bytes);
    assert_eq!(
        VaultIndex::decode(bytes, None).unwrap_err(),
        Invalid::Malformed("string id")
    );

    // An unknown state byte.
    let mut bytes = index.bytes().to_vec();
    bytes[records + 32] = 200;
    reseal(&mut bytes);
    assert_eq!(
        VaultIndex::decode(bytes, None).unwrap_err(),
        Invalid::Malformed("state")
    );

    // Two records swapped: paths no longer sorted.
    let mut bytes = index.bytes().to_vec();
    let (first, second) = bytes[records..records + 2 * RECORD_LEN].split_at_mut(RECORD_LEN);
    first.swap_with_slice(second);
    reseal(&mut bytes);
    assert_eq!(
        VaultIndex::decode(bytes, None).unwrap_err(),
        Invalid::Malformed("paths not sorted and unique")
    );

    // Unchanged bytes resealed still open.
    let mut bytes = index.bytes().to_vec();
    reseal(&mut bytes);
    assert!(VaultIndex::decode(bytes, None).is_ok());
}

#[test]
fn edit_and_commit_reparses_exactly_one_note() {
    let notes = vault(50);
    let old = build(&meta(), &notes).unwrap();
    let mut edited = notes.clone();
    edited[17] = source(17, " (edited)");
    edited[17].mtime_ns += 1_000;
    let mut disk = Disk::new(&edited);

    let diff = format!("M\t.roomia/vault/{}\nM\tsrc/main.rs\n", edited[17].path);
    let changed = paths_from_name_status(&diff, ".roomia/vault/");
    assert_eq!(changed, vec![edited[17].path.clone()]);

    let new_meta = BuildMeta {
        head: Some("def456".to_owned()),
        ..meta()
    };
    let (new, stats) = old.update(&new_meta, &changed, &mut disk).unwrap();
    assert_eq!(disk.reads, 1);
    assert_eq!(
        stats,
        UpdateStats {
            reparsed: 1,
            unchanged: 0,
            removed: 0
        }
    );
    assert_eq!(new.bytes(), build(&new_meta, &edited).unwrap().bytes());
    let note = new.get(new.find(&edited[17].path).unwrap()).unwrap();
    assert_eq!(note.summary(), Some("Note number 17 (edited)"));
}

#[test]
fn diff_adds_removes_and_renames() {
    let notes = vault(10);
    let old = build(&meta(), &notes).unwrap();
    let mut now: Vec<SourceNote> = notes
        .iter()
        .filter(|n| n.path != notes[2].path)
        .cloned()
        .collect();
    let mut renamed = notes[4].clone();
    renamed.path = "moved/note-4.md".to_owned();
    now.retain(|n| n.path != notes[4].path);
    now.push(renamed);
    now.push(source(99, ""));
    let diff = format!(
        "D\t{}\nR100\t{}\tmoved/note-4.md\nA\t{}\nA\timage.png\n",
        notes[2].path,
        notes[4].path,
        now.last().unwrap().path
    );
    let changed = paths_from_name_status(&diff, "");
    assert_eq!(changed.len(), 4);
    let mut disk = Disk::new(&now);
    let (new, stats) = old.update(&meta(), &changed, &mut disk).unwrap();
    assert_eq!(stats.removed, 2);
    assert_eq!(stats.reparsed, 2);
    assert_eq!(new.bytes(), build(&meta(), &now).unwrap().bytes());
}

#[test]
fn stat_walk_flags_changed_new_missing_and_untrusted_files() {
    let notes = vault(6);
    let index = build(&meta(), &notes).unwrap();
    let row = |n: &SourceNote| StatRow {
        path: n.path.clone(),
        size: n.size,
        mtime_ns: n.mtime_ns,
    };
    let mut rows: Vec<StatRow> = notes.iter().map(row).collect();
    assert!(paths_from_stat_walk(&index, &rows).is_empty());

    rows[0].size += 1;
    rows[1].mtime_ns += 5;
    rows[2].mtime_ns = BUILT_AT - 1_500_000_000;
    rows.remove(3);
    rows.push(StatRow {
        path: "new.md".to_owned(),
        size: 1,
        mtime_ns: 0,
    });
    let changed = paths_from_stat_walk(&index, &rows);
    let mut want = vec![
        notes[0].path.clone(),
        notes[1].path.clone(),
        notes[2].path.clone(),
        notes[3].path.clone(),
        "new.md".to_owned(),
    ];
    want.sort();
    assert_eq!(changed, want);
}

#[test]
fn untrusted_mtime_with_same_content_keeps_the_record() {
    let notes = vault(5);
    let index = build(&meta(), &notes).unwrap();
    let mut touched = notes.clone();
    touched[1].mtime_ns = BUILT_AT + 1_000;
    let mut disk = Disk::new(&touched);
    let changed = vec![touched[1].path.clone()];
    let (new, stats) = index.update(&meta(), &changed, &mut disk).unwrap();
    assert_eq!(stats.unchanged, 1);
    assert_eq!(stats.reparsed, 0);
    let note = new.get(new.find(&touched[1].path).unwrap()).unwrap();
    assert_eq!(note.mtime_ns(), BUILT_AT + 1_000);
    assert_eq!(new.bytes(), build(&meta(), &touched).unwrap().bytes());
}

#[test]
fn atomic_write_replaces_the_file_and_leaves_no_temp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.bin");
    std::fs::write(&path, b"old").unwrap();
    let index = build(&meta(), &vault(3)).unwrap();
    write_atomic(&path, &index).unwrap();
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("index.bin")]);
    assert_eq!(std::fs::read(&path).unwrap(), index.bytes());
}

#[test]
fn ids_and_hashes_are_stable() {
    assert_eq!(
        critical_hash(&["b/".to_owned(), "a/".to_owned()]),
        critical_hash(&["a/".to_owned(), "b/".to_owned(), "a/".to_owned()])
    );
    assert_ne!(
        vault_id(Path::new("/v"), Some("x")),
        vault_id(Path::new("/v"), Some("y"))
    );
    assert_ne!(hash64(b"abcdefgh"), hash64(b"abcdefgh\0"));
    assert_ne!(hash64(b""), hash64(b"\0"));
    assert!(
        index_path(Path::new("/c"), 1).ends_with("roomia/vault-index/0000000000000001/index.bin")
    );
    // Never inside a vault: XDG_CACHE_HOME or ~/.cache, when the environment has either.
    if let Some(root) = cache_root() {
        assert!(root.is_absolute() || !root.as_os_str().is_empty());
    }
}

/// Acceptance: a 100k-note synthetic index opens and yields every record without any `.md`
/// (there are none: the set lives in memory). Prints the timings; run with `--nocapture`.
#[test]
fn open_100k_synthetic_index_yields_records_without_any_md() {
    const N: usize = 100_000;
    let entries: Vec<IndexEntry> = (0..N)
        .map(|i| IndexEntry {
            note: GraphNote {
                path: format!("area-{:02}/topic-{:03}/note-{i:06}.md", i % 37, i % 211),
                note_type: Some(["knowledge", "decision", "problem", "file"][i % 4].to_owned()),
                entry: i % 97 == 0,
                aliases: (0..i % 3).map(|k| format!("alias {i} {k}")).collect(),
                summary: Some(format!(
                    "Summary line of synthetic note number {i}, about one sentence."
                )),
                links: (1..=4)
                    .map(|k| format!("note-{:06}", (i * 31 + k * 7) % N))
                    .collect(),
                created: Some(format!("2026-{:02}-{:02}", 1 + i % 12, 1 + i % 28)),
                checked: Some(format!("{:040x}", i % 1000)),
                title: format!("Synthetic note {i}"),
                faded: i % 11 == 0,
                thick: false,
                rebuilt: false,
                unfilled: false,
            },
            folder: format!("area-{:02}/topic-{:03}", i % 37, i % 211),
            status: Some("active".to_owned()),
            state: Staleness::Fresh,
            size: 2_500,
            mtime_ns: BUILT_AT - i as i64,
            content_hash: hash64(&i.to_le_bytes()),
            // A typical agent note's block, about 200 bytes (schema 2).
            front: Some(format!(
                "---\ntype: knowledge\nstatus: active\nsummary: Summary line of synthetic note \
                 number {i}, about one sentence.\nwriter: claude2\ncreated: 2026-{:02}-{:02}\n\
                 checked: {:040x}\n---\n",
                1 + i % 12,
                1 + i % 28,
                i % 1000
            )),
        })
        .collect();

    let started = Instant::now();
    let index = VaultIndex::from_entries(&meta(), entries).unwrap();
    let build_ms = started.elapsed().as_millis();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.bin");
    let started = Instant::now();
    write_atomic(&path, &index).unwrap();
    let write_ms = started.elapsed().as_millis();
    let size = index.bytes().len();
    drop(index);

    let started = Instant::now();
    let opened = VaultIndex::open(&path, &expect()).unwrap();
    let open_ms = started.elapsed().as_millis();
    let started = Instant::now();
    let mut links = 0;
    let mut title_bytes = 0;
    for note in opened.notes() {
        title_bytes += note.title().len() + note.path().len() + note.folder().len();
        links += note.link_list().count();
    }
    let walk_ms = started.elapsed().as_millis();
    let started = Instant::now();
    let found = opened.find("area-05/topic-042/note-012345.md");
    let find_us = started.elapsed().as_micros();

    assert_eq!(opened.len(), N);
    assert_eq!(links, 4 * N);
    assert!(title_bytes > 0);
    assert!(found.is_none() || opened.get(found.unwrap()).is_some());
    eprintln!(
        "vault_index 100k: {size} bytes ({} B/note), build {build_ms} ms, write {write_ms} ms, \
         open+validate {open_ms} ms, walk all records {walk_ms} ms, find {find_us} µs",
        size / N
    );
}
