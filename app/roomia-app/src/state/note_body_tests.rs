use std::{collections::BTreeSet, fs, sync::Arc};

use roomia_core::vault::{note::Note, stale::Staleness};

use super::*;
use crate::state::memory::{MemoryNote, search};

fn body(text: &str) -> BodyResult {
    Ok(Arc::new(LoadedBody::parse(text)))
}

#[test]
fn the_cache_evicts_the_least_recently_used_body_beyond_its_capacity() {
    let mut cache = BodyCache::default();
    cache.insert("a.md", body("A"), 3);
    cache.insert("b.md", body("B"), 3);
    cache.insert("c.md", body("C"), 3);
    assert_eq!(cache.len(), 3);
    // Using `a` makes `b` the oldest.
    assert!(cache.get("a.md").is_some());
    cache.insert("d.md", body("D"), 3);
    assert_eq!(cache.len(), 3);
    assert!(cache.contains("a.md") && cache.contains("c.md") && cache.contains("d.md"));
    assert!(!cache.contains("b.md"));
    // A smaller capacity (a lower hardware level) trims on the next insert, newest kept.
    cache.insert("e.md", body("E"), 1);
    assert_eq!(cache.len(), 1);
    assert!(cache.contains("e.md"));
    // Capacity 0 still keeps the body just read: the note view needs it.
    cache.insert("f.md", body("F"), 0);
    assert!(cache.contains("f.md"));
    assert_eq!(cache.resident_bytes(), 1);
}

#[test]
fn the_cache_evicts_the_least_recently_used_bodies_beyond_its_byte_ceiling() {
    let mut cache = BodyCache::default();
    cache.insert_within("a.md", body("aaaa"), 10, 12);
    cache.insert_within("b.md", body("bbbb"), 10, 12);
    cache.insert_within("c.md", body("cccc"), 10, 12);
    assert_eq!(cache.len(), 3, "at the ceiling nothing goes");
    assert!(cache.get("a.md").is_some());
    cache.insert_within("d.md", body("dddd"), 10, 12);
    assert!(!cache.contains("b.md"), "the oldest goes first");
    assert_eq!(cache.resident_bytes(), 12);
    // A note over the ceiling on its own stays, with the body used just before it.
    let huge = "h".repeat(100);
    cache.insert_within("huge.md", body(&huge), 10, 12);
    assert_eq!(cache.len(), 2);
    assert!(cache.contains("huge.md") && cache.contains("d.md"));
    // Another note on screen beside it does not evict it.
    cache.insert_within("e.md", body("eeee"), 10, 12);
    assert!(cache.contains("huge.md") && cache.contains("e.md"));
    // Once two newer bodies are in use it goes like any other.
    cache.insert_within("f.md", body("ffff"), 10, 12);
    assert!(!cache.contains("huge.md"));
    assert_eq!(cache.resident_bytes(), 8);
}

#[test]
fn a_load_is_asked_once_until_it_lands_and_retain_drops_edited_bodies() {
    let mut cache = BodyCache::default();
    assert!(cache.begin_load("a.md"));
    assert!(!cache.begin_load("a.md"), "already running");
    cache.insert("a.md", body("old"), 10);
    assert!(!cache.begin_load("a.md"), "cached");
    cache.insert("b.md", Err("gone".into()), 10);
    let fresh = hash64(b"new");
    cache.retain(|_, body| body.as_ref().is_ok_and(|body| body.hash == fresh));
    assert!(cache.is_empty(), "edited and failed loads are dropped");
    assert!(cache.begin_load("a.md"));
    cache.clear();
    assert!(cache.begin_load("a.md"), "clear forgets running loads too");
}

#[test]
fn load_reads_exactly_one_file_and_hashes_it_like_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let text = "---\nsummary: One\n---\nBody of [[two]].\n";
    fs::create_dir_all(dir.path().join("knowledge")).unwrap();
    fs::write(dir.path().join("knowledge/one.md"), text).unwrap();
    fs::write(dir.path().join("knowledge/two.md"), "Two").unwrap();
    let before = reads();
    let loaded = load(dir.path(), "knowledge/one.md").unwrap();
    assert_eq!(reads() - before, 1);
    assert_eq!(loaded.note, Note::parse(text));
    assert_eq!(
        loaded.blocks,
        [Block::Lead(vec![
            note_blocks::Span::Text("Body of ".into()),
            note_blocks::Span::Wikilink {
                target: "two".into(),
                label: "two".into(),
            },
            note_blocks::Span::Text(".".into()),
        ])]
    );
    assert_eq!(loaded.hash, hash64(text.as_bytes()));
    assert!(load(dir.path(), "knowledge/missing.md").is_err());
}

fn stub(path: &str, summary: Option<&str>, title: &str) -> MemoryNote {
    let mut note = Note::default();
    if let Some(summary) = summary {
        note = Note::parse(&format!("---\nsummary: {summary}\n---\n"));
    } else {
        note.body = format!("{title}\n");
    }
    MemoryNote {
        path: path.to_owned(),
        note,
        state: Staleness::Unknown,
    }
}

#[test]
fn the_stub_part_of_a_search_reads_no_file() {
    let note = stub("knowledge/alpha.md", Some("About Rust"), "");
    let titled = stub("knowledge/beta.md", None, "Gamma heading");
    let before = reads();
    assert!(meta_matches(&note, &query_key("  ALPHA ")));
    assert!(meta_matches(&note, &query_key("rust")));
    assert!(meta_matches(&titled, &query_key("gamma")));
    assert!(!meta_matches(&note, &query_key("zebra")));
    assert!(meta_matches(&note, ""));
    assert_eq!(reads(), before);
}

/// A vault on disk plus its stubs: what the full search found before H13 is what the stub match
/// plus the streamed body chunks find now, in the same order.
#[test]
fn streamed_body_search_ends_with_the_full_search_in_vault_order() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<(String, String)> = (0..300)
        .map(|i| {
            let path = format!("f{}/note-{i:03}.md", i % 4);
            let text = match i % 3 {
                0 => format!("---\nsummary: Needle summary {i}\n---\nplain\n"),
                1 => format!("---\nsummary: Note {i}\n---\nThe body hides a NEEDLE here.\n"),
                _ => format!("# Heading {i}\n\nnothing to find\n"),
            };
            (path, text)
        })
        .collect();
    let mut full = Vec::new();
    let mut stubs = Vec::new();
    for (path, text) in &files {
        let at = dir.path().join(path);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(&at, text).unwrap();
        let note = MemoryNote {
            path: path.clone(),
            note: Note::parse(text),
            state: Staleness::Unknown,
        };
        let parsed = Note::parse(text);
        stubs.push(match parsed.summary() {
            Some(summary) => stub(path, Some(summary), ""),
            None => stub(path, None, &note_title(&note)),
        });
        full.push(note);
    }
    // Vault order is path order, as in a snapshot.
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|a, b| files[*a].0.cmp(&files[*b].0));
    let full: Vec<MemoryNote> = order.iter().map(|&i| full[i].clone()).collect();
    let stubs: Vec<MemoryNote> = order.iter().map(|&i| stubs[i].clone()).collect();

    let query = query_key("needle");
    let key = SearchKey {
        generation: 7,
        query: query.clone(),
    };
    let meta: Vec<usize> = (0..stubs.len())
        .filter(|&i| meta_matches(&stubs[i], &query))
        .collect();
    assert_eq!(meta.len(), 100, "the summaries match at once, with no read");
    let candidates: Vec<(usize, String)> = (0..stubs.len())
        .filter(|i| !meta.contains(i))
        .map(|i| (i, stubs[i].path.clone()))
        .collect();
    let mut job = SearchJob::new(key.clone(), dir.path().to_owned(), candidates);
    let mut state = BodySearch::default();
    state.follow(&key);
    assert!(state.start());
    assert!(!state.start(), "one job per key");

    let mut seen = Vec::new();
    let mut steps = 0;
    while let Some(chunk) = job.next_chunk(SEARCH_CHUNK) {
        let indices: Vec<usize> = chunk.iter().map(|(i, _)| *i).collect();
        assert!(
            indices.windows(2).all(|w| w[0] < w[1]),
            "chunks in vault order"
        );
        let before = reads();
        let hits = scan_bodies(&job.root, &chunk, &job.key.query);
        assert_eq!(reads() - before, chunk.len(), "one read per candidate");
        let (alive, _) = state.add(&key, hits);
        assert!(alive);
        steps += 1;
        // After every step the visible list is sorted and only grows.
        let visible = merge_hits(&meta, state.hits_for(&key).unwrap());
        assert!(visible.windows(2).all(|w| w[0] < w[1]));
        assert!(visible.len() >= seen.len());
        seen = visible;
        assert!(state.running(&key));
    }
    assert_eq!(steps, job.candidate_count().div_ceil(SEARCH_CHUNK));
    assert!(state.finish(&key));
    assert!(!state.running(&key));
    assert_eq!(seen, search(&full, "needle"));
    assert_eq!(seen.len(), 200);
}

#[test]
fn a_new_query_drops_the_old_hits_and_stops_the_old_job() {
    let old = SearchKey {
        generation: 1,
        query: "ab".into(),
    };
    let new = SearchKey {
        generation: 1,
        query: "abc".into(),
    };
    let mut state = BodySearch::default();
    state.follow(&old);
    assert!(state.start());
    assert_eq!(state.add(&old, vec![3, 1]), (true, true));
    assert_eq!(state.add(&old, vec![1]), (true, false));
    let rev = state.rev();
    // The user typed one more letter while the old job was reading.
    state.follow(&new);
    assert!(state.rev() > rev);
    assert_eq!(state.hits_for(&old), None);
    assert_eq!(
        state.add(&old, vec![5]),
        (false, false),
        "the old job stops"
    );
    assert!(!state.finish(&old));
    assert_eq!(state.hits_for(&new), Some(&BTreeSet::new()));
    assert!(state.start());
    assert_eq!(state.add(&new, vec![2]), (true, true));
    // A new snapshot is a new key too.
    let next = SearchKey {
        generation: 2,
        ..new.clone()
    };
    state.follow(&next);
    assert_eq!(state.hits_for(&next).map(BTreeSet::len), Some(0));
    state.clear();
    assert_eq!(state.hits_for(&next), None);
}

#[test]
fn merge_keeps_vault_order_without_repeats() {
    let hits: BTreeSet<usize> = [0, 4, 5, 9].into_iter().collect();
    assert_eq!(merge_hits(&[1, 4, 6], &hits), vec![0, 1, 4, 5, 6, 9]);
    assert_eq!(merge_hits(&[], &hits), vec![0, 4, 5, 9]);
    assert_eq!(merge_hits(&[2], &BTreeSet::new()), vec![2]);
}
