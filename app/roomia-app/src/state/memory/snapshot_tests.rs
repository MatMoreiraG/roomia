use super::tests::*;
use super::*;
use crate::state::graph_prepare::CardLimits;

#[test]
fn graph_built_from_lite_notes_matches_the_one_built_from_full_notes() {
    let notes = lite_vault(600);
    let lite = GraphNote::from_notes(&notes);
    let critical = vec!["rules/".to_owned()];
    let full = PreparedGraph::build(&notes, &critical, (0..notes.len()).collect(), 7);
    let from_lite = PreparedGraph::build(&lite, &critical, (0..notes.len()).collect(), 7);
    assert_eq!(graph_edges(&notes), graph_edges(&lite));
    assert!(!full.edges.is_empty());
    assert!(full.entry.iter().any(|&entry| entry));
    assert_eq!(full.indices, from_lite.indices);
    assert_eq!(full.entry, from_lite.entry);
    assert_eq!(full.edges, from_lite.edges);
    assert_eq!(full.degree, from_lite.degree);
    assert_eq!(*full.importance, *from_lite.importance);
    assert_eq!(full.neighbours, from_lite.neighbours);
    assert_eq!(full.groups, from_lite.groups);
    assert_eq!(full.recent, from_lite.recent);
    assert!(full.recent.iter().any(|&recent| recent));
    assert_eq!(format!("{:?}", full.info), format!("{:?}", from_lite.info));
    assert!(full.info.iter().any(|info| info.faded));
    assert!(full.info.iter().any(|info| info.rebuild));
    assert_eq!(full.folders, from_lite.folders);
    assert_eq!(full.incident, from_lite.incident);
    assert_eq!(full.by_path, from_lite.by_path);
    assert!(full.input.map.is_some());
    assert_eq!(*full.input, *from_lite.input);
}

/// Bytes the graph input holds per note before (the whole `MemoryNote` cloned: path, body and
/// the frontmatter text) and after (`GraphNote`: path, title, links, aliases, summary, dates),
/// on 50k notes with 2 KB bodies. Counts string payloads, not allocator overhead.
/// `cargo test --release --manifest-path app/Cargo.toml graph_note_bytes -- --ignored --nocapture`.
#[test]
#[ignore]
fn graph_note_bytes() {
    let notes = lite_vault(50_000);
    let full: usize = notes
        .iter()
        .map(|note| {
            std::mem::size_of::<MemoryNote>()
                + note.path.len()
                + note.note.body.len()
                + note
                    .note
                    .frontmatter
                    .as_ref()
                    .map_or(0, |f| format!("{f:?}").len())
        })
        .sum();
    let lite = GraphNote::from_notes(&notes);
    let small: usize = lite
        .iter()
        .map(|note| {
            let text = |s: &Option<String>| s.as_ref().map_or(0, String::len);
            std::mem::size_of::<GraphNote>()
                + note.path.len()
                + text(&note.note_type)
                + note.aliases.iter().map(|a| a.len() + 24).sum::<usize>()
                + text(&note.summary)
                + note.links.iter().map(|l| l.len() + 24).sum::<usize>()
                + text(&note.created)
                + text(&note.checked)
                + note.title.len()
        })
        .sum();
    eprintln!(
        "graph_note_bytes n=50000: MemoryNote {} MB, GraphNote {} MB",
        full / 1_000_000,
        small / 1_000_000
    );
}

/// Timing of what the UI thread pays for a vault read and a sessions toggle (`set_snapshot`,
/// `apply_graph`, the toggle) next to what the background pays (`Snapshot::new`,
/// `GraphJob::run`, the card's `PreviewJob`), on 5k, 25k and 50k mixed-folder notes.
/// `set_snapshot` is O(1) (it swaps an `Arc`), so the snapshot is built before the timer
/// starts: in the app `Snapshot::new` runs on the background executor (`memory_read::refresh`).
/// The plan's target is `set_snapshot` <= 0.1 ms at every size.
/// "UI total" is only those three calls: the view's `prepare_map_level`, which the UI thread
/// also pays after an apply, is not in it (`t54_scale_check_5k_and_50k` times it).
/// `cargo test --release --manifest-path app/roomia-app/Cargo.toml set_snapshot_sync_graph_cost -- --ignored --nocapture`.
#[test]
#[ignore]
fn set_snapshot_sync_graph_cost() {
    const MIX: [&str; 20] = [
        "modules",
        "modules",
        "modules",
        "modules",
        "modules",
        "modules",
        "files",
        "files",
        "files",
        "files",
        "files",
        "files",
        "concepts",
        "concepts",
        "problems",
        "problems",
        "decisions",
        "decisions",
        "sessions",
        "sessions",
    ];
    let mut rows = Vec::new();
    for n in [5_000usize, 25_000, 50_000] {
        let mut state = 0x1234_5678_u64;
        let mut next = move |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as usize) % below.max(1)
        };
        let path = |i: usize| format!("{}/n-{i}", MIX[i % MIX.len()]);
        let notes: Vec<MemoryNote> = (0..n)
            .map(|i| {
                let links: Vec<String> = if i == 0 {
                    Vec::new()
                } else {
                    (0..3).map(|_| format!("[[{}]]", path(next(i)))).collect()
                };
                note(&format!("{}.md", path(i)), &links.join(" "), "writer: one")
            })
            .collect();
        let room = Path::new("/tmp/room");
        let mut tab = MemoryTab::default();
        tab.show_room(room);
        let ms = |at: Instant| at.elapsed().as_secs_f64() * 1e3;
        // Background work: renders and hashes every note and builds the backlinks.
        let start = Instant::now();
        let built_snapshot = snapshot(notes);
        let snapshot_new = ms(start);
        // The UI thread's part: swap the new read in.
        let start = Instant::now();
        assert!(tab.set_snapshot(room, Ok(built_snapshot)));
        let set = ms(start);
        let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
            panic!("a rebuild should start");
        };
        let start = Instant::now();
        let built = job.run();
        let prep = ms(start);
        let start = Instant::now();
        let retired = tab.apply_graph(built);
        let apply = ms(start);
        drop(retired);
        let start = Instant::now();
        tab.set_session_age(SessionAge::All);
        let toggle = ms(start);
        let preview = tab.graph.preview_job().expect("a card layout is wanted");
        let start = Instant::now();
        let layout = preview.run(CardLimits {
            point_limit: 4_000,
            point_edges: 12_000,
        });
        let card = ms(start);
        assert!(tab.graph.apply_preview(layout));
        rows.push(vec![
            n.to_string(),
            format!("{set:.3}"),
            format!("{apply:.3}"),
            format!("{toggle:.3}"),
            format!("{:.3}", set + apply + toggle),
            format!("{snapshot_new:.1}"),
            format!("{prep:.1}"),
            format!("{card:.1}"),
            if set <= 0.1 { "ok" } else { "OVER" }.to_owned(),
        ]);
    }
    print_table(
        "set_snapshot_sync_graph_cost (ms; UI thread = set_snapshot + apply_graph + filter, \
         background = Snapshot::new + GraphJob + card layout; target: set_snapshot <= 0.1)",
        1,
        &[
            "notes",
            "set_snapshot",
            "apply_graph",
            "filter",
            "UI total",
            "Snapshot::new",
            "GraphJob",
            "card layout",
            "set<=0.1",
        ],
        &rows,
    );
}
