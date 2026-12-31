use super::tests::*;
use super::*;

#[test]
fn vault_result_follows_completion_order_and_clears_on_room_change() {
    let mut tab = MemoryTab::default();
    tab.show_room(Path::new("/room-a"));
    assert!(tab.vault_result.is_none());

    tab.note_review.open();
    tab.note_review.planned(Err("Review plan failed".into()));
    tab.record_vault_result(VaultResultKind::Review);
    let result = tab.vault_result.as_ref().unwrap();
    assert_eq!(result.kind, VaultResultKind::Review);
    assert_eq!(result.text, "Review plan failed");
    assert!(result.failed);

    tab.page_rebuild.start();
    tab.page_rebuild
        .finish(Ok(roomia_core::vault::RebuildReport {
            days: 2,
            agents: 1,
            committed: true,
        }));
    tab.record_vault_result(VaultResultKind::Rebuild);
    let result = tab.vault_result.as_ref().unwrap();
    assert_eq!(result.kind, VaultResultKind::Rebuild);
    assert_eq!(result.text, "Rebuilt 2 day pages and 1 agent pages");
    assert!(!result.failed);

    tab.note_refresh.open();
    tab.record_vault_result(VaultResultKind::Refresh);
    assert_eq!(
        tab.vault_result.as_ref().unwrap().kind,
        VaultResultKind::Rebuild
    );
    tab.note_refresh
        .planned(Default::default(), Err("Refresh plan failed".into()));
    tab.record_vault_result(VaultResultKind::Refresh);
    assert_eq!(
        tab.vault_result.as_ref().unwrap().kind,
        VaultResultKind::Refresh
    );
    tab.show_room(Path::new("/room-b"));
    assert!(tab.vault_result.is_none());
}

#[test]
fn graph_writers_are_memoized_per_generation() {
    let room = Path::new("/tmp/room-writers-memo");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    tab.set_snapshot(
        room,
        Ok(snapshot(vec![
            note("a.md", "", "writer: zed"),
            note("b.md", "", "writer:  amy "),
            note("c.md", "", "writer: zed"),
            note("d.md", "", "writer: "),
        ])),
    );
    tab.settle_graph();
    let first = tab.graph_writers();
    assert_eq!(*first, ["amy", "zed"]);
    assert!(
        Arc::ptr_eq(&first, &tab.graph_writers()),
        "same generation: the cached value"
    );
    tab.set_snapshot(room, Ok(snapshot(vec![note("a.md", "", "writer: bob")])));
    tab.settle_graph();
    let second = tab.graph_writers();
    assert!(!Arc::ptr_eq(&first, &second), "a new generation rebuilds");
    assert_eq!(*second, ["bob"]);
}

#[test]
fn the_vault_card_mode_switches_and_survives_a_room_change() {
    let mut tab = MemoryTab::default();
    assert_eq!(tab.preview, VaultPreview::Graph);
    tab.cycle_preview();
    assert_eq!(tab.preview, VaultPreview::LastNote);
    tab.show_room(Path::new("/tmp/other-room"));
    assert_eq!(tab.preview, VaultPreview::LastNote);
    tab.cycle_preview();
    assert_eq!(tab.preview, VaultPreview::Graph);
    // The card never runs the physics, in any mode.
    assert!(tab.sync_preview(false).is_none());
    tab.cycle_preview();
    assert!(tab.sync_preview(true).is_none());
    assert!(!tab.graph.has_runner());
}

#[test]
fn closing_a_new_note_before_saving_hands_back_its_path() {
    let mut tab = MemoryTab::default();
    tab.open_new_note("user/note-1.md".into(), String::new());
    assert_eq!(tab.close_editor().as_deref(), Some("user/note-1.md"));
    assert!(tab.editor.is_none());

    tab.open_new_note("user/note-2.md".into(), String::new());
    tab.finish_save(Ok(()));
    assert_eq!(tab.close_editor(), None);

    tab.begin_edit("user/old.md".into(), "text".into(), false);
    assert_eq!(tab.close_editor(), None);
}

#[test]
fn defaults_to_showing_logs_and_opens_on_start_md() {
    let mut tab = MemoryTab::default();
    assert!(tab.show_logs);
    assert_eq!(tab.graph_filter.sessions, SessionAge::None);
    assert!(!tab.graph_filter.bulletin);
    let room = Path::new("/tmp/room");
    tab.show_room(room);
    assert!(tab.show_logs);
    assert_eq!(tab.graph_filter.sessions, SessionAge::None);
    assert!(!tab.graph_filter.bulletin);

    let notes = vec![
        note("Start.md", "# Start", "type: map"),
        note("agents/claude2.md", "Agent", "type: agent"),
        note("files/a.rs.md", "File", "type: file"),
    ];
    assert!(tab.set_snapshot(room, Ok(snapshot(notes))));
    tab.settle_graph();
    assert_eq!(tab.selected_path(), Some("Start.md"));

    // When Start.md is absent, fall back to the first note.
    let mut no_start = MemoryTab::default();
    no_start.show_room(room);
    let other = vec![
        note("agents/claude2.md", "Agent", "type: agent"),
        note("files/a.rs.md", "File", "type: file"),
    ];
    assert!(no_start.set_snapshot(room, Ok(snapshot(other))));
    no_start.settle_graph();
    assert_eq!(no_start.selected_path(), Some("agents/claude2.md"));
}

#[test]
fn graph_filter_controls_visibility_only_for_the_graph() {
    let mut tab = MemoryTab::default();
    let room = Path::new("/tmp/room");
    tab.show_room(room);
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let notes = vec![
        note("Start.md", "Start", "type: map"),
        note("files/vault.rs.md", "Vault", "type: file"),
        note(
            &format!("sessions/{today}-job-ab12c.md"),
            "Done [[files/vault.rs]]",
            &format!(
                "type: session\njob: ab12c\naccount: claude2\noutcome: merged\ncreated: {today}\nstarted: {today}T12:00:00Z"
            ),
        ),
        note(&format!("log/{today}.md"), "Log", "type: log"),
        note(&format!("bulletin/{today}.md"), "Day", "type: day"),
    ];
    tab.set_snapshot(room, Ok(snapshot(notes)));
    tab.settle_graph();
    let visible_sessions = |tab: &MemoryTab| {
        tab.graph_notes()
            .iter()
            .filter(|n| n.path.starts_with("sessions/"))
            .count()
    };
    let has_log = |tab: &MemoryTab| tab.graph_notes().iter().any(|n| n.path.starts_with("log/"));
    let has_bulletin = |tab: &MemoryTab| {
        tab.graph_notes()
            .iter()
            .any(|n| n.path.starts_with("bulletin/"))
    };
    // Default: SessionAge::None, bulletin off, log/ always hidden.
    assert_eq!(tab.graph_filter.sessions, SessionAge::None);
    assert!(!tab.graph_filter.bulletin);
    assert_eq!(tab.graph.whole_len(), 5, "all notes stay in graph for heat");
    assert_eq!(visible_sessions(&tab), 0);
    assert!(!has_log(&tab));
    assert!(!has_bulletin(&tab));
    assert_eq!(tab.graph_notes().len(), 2);
    assert_eq!(tab.bulletin_entries().len(), 1);

    // Switching session age reveals sessions without showing log/ or bulletin/.
    tab.set_session_age(SessionAge::Days7);
    assert_eq!(visible_sessions(&tab), 1);
    assert!(!has_log(&tab));
    assert!(!has_bulletin(&tab));
    assert_eq!(tab.graph_notes().len(), 3);

    // Toggling bulletin reveals bulletin/ while log/ stays hidden.
    tab.toggle_bulletin();
    assert!(tab.graph_filter.bulletin);
    assert!(has_bulletin(&tab));
    assert!(!has_log(&tab));
    assert_eq!(tab.graph_notes().len(), 4);

    // Switching back to SessionAge::None hides sessions again; sidebar lists stay intact.
    tab.set_session_age(SessionAge::None);
    tab.toggle_bulletin();
    assert!(tab.show_logs);
    assert_eq!(tab.graph_notes().len(), 2);
    assert_eq!(tab.bulletin_entries().len(), 1);
}

#[test]
fn applying_a_graph_respects_filter_changes_during_the_build() {
    let mut tab = MemoryTab::default();
    let room = Path::new("/tmp/room");
    tab.show_room(room);
    let notes = vec![note("sessions/job.md", "Done", "type: session")];
    assert!(tab.set_snapshot(room, Ok(snapshot(notes))));
    let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
        panic!("a rebuild should start");
    };
    tab.set_session_age(SessionAge::All);
    assert!(tab.apply_graph(job.run()).is_some());
    assert_eq!(tab.graph_notes()[0].path, "sessions/job.md");
}

#[test]
fn toggling_graph_filter_preserves_positions_and_importance_heat() {
    let mut tab = MemoryTab::default();
    let room = Path::new("/tmp/room");
    tab.show_room(room);
    let notes = vec![
        note("files/cold.md", "Cold", "type: file"),
        note("files/hot.md", "Hot", "type: file"),
        note(
            "sessions/2026-12-08-s1.md",
            "Ref [[files/hot]]",
            "type: session\ncreated: 2026-12-08",
        ),
        note(
            "sessions/2026-12-08-s2.md",
            "Ref [[files/hot]]",
            "type: session\ncreated: 2026-12-08",
        ),
    ];
    tab.set_snapshot(room, Ok(snapshot(notes)));
    tab.settle_graph();
    tab.graph.viewport.set(Viewport {
        origin: [0.0, 0.0],
        size: [800.0, 600.0],
    });
    tab.graph.show();
    let deadline = Instant::now() + Duration::from_secs(10);
    while tab.graph.advance(Instant::now()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    // Hidden sessions still contribute heat to files/hot.md.
    let cold = tab.graph.index_of("files/cold.md").unwrap();
    let hot = tab.graph.index_of("files/hot.md").unwrap();
    let s1 = tab.graph.index_of("sessions/2026-12-08-s1.md").unwrap();
    assert!(!tab.graph.is_visible(s1));
    assert!(
        tab.graph.importance.score_of(hot) > tab.graph.importance.score_of(cold),
        "hidden sessions must still add importance heat"
    );

    let positions_before = tab.graph.positions().to_vec();
    let scores_before = tab.graph.importance.score.clone();
    let build_before = tab.graph.build_id();

    // Toggling filters must not trigger a rebuild, reset positions, or alter importance.
    tab.set_session_age(SessionAge::All);
    assert!(tab.graph.is_visible(s1));
    assert!(matches!(
        tab.next_graph_step(Instant::now()),
        GraphStep::Idle
    ));
    assert_eq!(tab.graph.build_id(), build_before);
    assert_eq!(tab.graph.positions(), positions_before.as_slice());
    assert_eq!(tab.graph.importance.score, scores_before);

    // Hidden nodes are skipped by node_at.
    tab.set_session_age(SessionAge::None);
    assert!(!tab.graph.is_visible(s1));
    let s1_screen = tab.graph.to_screen(tab.graph.positions()[s1]);
    assert_ne!(tab.graph.node_at(s1_screen), Some(s1));
    let hot_screen = tab.graph.to_screen(tab.graph.positions()[hot]);
    assert_eq!(tab.graph.node_at(hot_screen), Some(hot));
}

#[test]
fn selecting_hidden_note_temporarily_reveals_it() {
    let mut tab = MemoryTab::default();
    let room = Path::new("/tmp/room");
    tab.show_room(room);
    let notes = vec![
        note("files/a.md", "A", "type: file"),
        note(
            "sessions/2026-12-08-hidden.md",
            "Hidden session",
            "type: session\ncreated: 2026-12-08",
        ),
    ];
    tab.set_snapshot(room, Ok(snapshot(notes)));
    tab.settle_graph();
    let hidden_idx = tab.graph.index_of("sessions/2026-12-08-hidden.md").unwrap();
    assert!(!tab.graph.is_visible(hidden_idx));
    assert_eq!(tab.graph_filter.temp_revealed, None);

    // Selecting the hidden note sets temp_revealed and makes it visible.
    tab.select("sessions/2026-12-08-hidden.md");
    assert_eq!(
        tab.graph_filter.temp_revealed.as_deref(),
        Some("sessions/2026-12-08-hidden.md")
    );
    assert!(tab.graph.is_visible(hidden_idx));

    // Selecting a visible note clears temp_revealed and hides the session again.
    tab.select("files/a.md");
    assert_eq!(tab.graph_filter.temp_revealed, None);
    assert!(!tab.graph.is_visible(hidden_idx));
}

#[test]
fn graph_filter_persists_to_configured_path_without_temp_revealed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph-filters.toml");
    let mut tab = MemoryTab::with_filter_path(path.clone());
    tab.set_session_age(SessionAge::Days7);
    tab.toggle_bulletin();
    tab.toggle_graph_folder("files");
    tab.set_temp_revealed(Some("log/x.md".into()));

    let reloaded = MemoryTab::with_filter_path(path);
    assert_eq!(reloaded.graph_filter.sessions, SessionAge::Days7);
    assert!(reloaded.graph_filter.bulletin);
    assert!(reloaded.graph_filter.hidden_folders.contains("files"));
    assert_eq!(reloaded.graph_filter.temp_revealed, None);
}

#[test]
fn in_place_links_and_back_navigation_return_through_notes_and_bulletin() {
    let mut tab = MemoryTab::default();
    let room = Path::new("/tmp/room");
    tab.show_room(room);
    let notes = vec![
        note("Start.md", "[[files/a.rs.md]]", "type: map"),
        note("files/a.rs.md", "A", "type: file"),
        note(
            "sessions/2026-12/Job j1 (2026-12-06).md",
            "Touched [[files/a.rs.md]]",
            "type: session\njob: j1\naccount: claude2\noutcome: merged",
        ),
    ];
    tab.set_snapshot(room, Ok(snapshot(notes)));
    tab.settle_graph();
    tab.set_view(MemoryView::Bulletin);
    tab.bulletin_filter.agent = Some("claude2".into());

    assert!(tab.open_link("sessions/2026-12/Job j1 (2026-12-06).md"));
    assert_eq!(tab.view, MemoryView::Notes);
    assert_eq!(
        tab.selected_path(),
        Some("sessions/2026-12/Job j1 (2026-12-06).md")
    );
    assert!(tab.can_go_back());

    assert!(tab.open_link("files/a.rs.md"));
    assert_eq!(tab.selected_path(), Some("files/a.rs.md"));

    assert!(tab.go_back());
    assert_eq!(tab.view, MemoryView::Notes);
    assert_eq!(
        tab.selected_path(),
        Some("sessions/2026-12/Job j1 (2026-12-06).md")
    );

    assert!(tab.go_back());
    assert_eq!(tab.view, MemoryView::Bulletin);
    assert_eq!(tab.bulletin_filter.agent.as_deref(), Some("claude2"));
    assert!(!tab.can_go_back());
}

/// H12: a snapshot from the disk index has body-less stubs, so the graph can only come from
/// its facts; the full read that follows gives the same graph and the bodies.
#[test]
fn a_disk_index_snapshot_paints_the_graph_from_its_facts_until_the_full_read() {
    let room = Path::new("/tmp/room-h12");
    let notes = lite_vault(300);
    let stubs: Vec<MemoryNote> = notes
        .iter()
        .map(|note| MemoryNote {
            path: note.path.clone(),
            note: Note {
                frontmatter: None,
                body: String::new(),
            },
            state: note.state,
        })
        .collect();
    let hashes = vec![0; stubs.len()];
    let mut early = Snapshot::from_index(
        PathBuf::from("/tmp/vault"),
        IndexedNotes {
            notes: stubs,
            facts: GraphNote::from_notes(&notes),
            hashes,
        },
        false,
        Vec::new(),
        0,
        1,
    );
    early.early = true;
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    assert!(tab.set_snapshot(room, Ok(early)));
    assert!(!tab.has_full_read(), "an index snapshot is not a full read");
    tab.settle_graph();
    assert_eq!(tab.graph.len(), notes.len());
    let early_edges = tab.graph.edges.clone();
    assert!(!early_edges.is_empty(), "links came from the facts");

    assert!(tab.set_snapshot(room, Ok(snapshot(notes))));
    assert!(tab.has_full_read());
    tab.settle_graph();
    assert_eq!(tab.graph.edges, early_edges);
}

#[test]
fn stubs_answer_lists_filters_and_backlinks_like_the_full_notes() {
    let dir = tempfile::tempdir().unwrap();
    let (full, stubbed) = stub_vault(dir.path(), 40);
    assert!(!stubbed.has_bodies());
    for (stub, real) in stubbed.notes.iter().zip(&full) {
        assert_eq!(note_title(stub), note_title(real));
        assert_eq!(stub.note.frontmatter, real.note.frontmatter);
        assert!(
            stub.note.body.len() <= note_title(real).len() + 1,
            "no body kept"
        );
    }
    let room = Path::new("/tmp/room-h13-stubs");
    let mut stub_tab = MemoryTab::default();
    stub_tab.show_room(room);
    stub_tab.set_snapshot(room, Ok(stubbed));
    stub_tab.settle_graph();
    let mut full_tab = MemoryTab::default();
    full_tab.show_room(room);
    full_tab.set_snapshot(room, Ok(snapshot(full.clone())));
    full_tab.settle_graph();
    assert_eq!(stub_tab.graph_writers(), full_tab.graph_writers());
    assert_eq!(stub_tab.graph.edges, full_tab.graph.edges);
    for note in &full {
        stub_tab.select(&note.path);
        full_tab.select(&note.path);
        assert_eq!(stub_tab.backlinks(), full_tab.backlinks(), "{}", note.path);
        assert_eq!(stub_tab.backlinks(), backlinks(&full, &note.path));
    }
}

#[test]
fn the_note_view_reads_its_body_on_demand_and_a_new_hash_drops_it() {
    let dir = tempfile::tempdir().unwrap();
    let (full, stubbed) = stub_vault(dir.path(), 12);
    let room = Path::new("/tmp/room-h13-body");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    tab.set_snapshot(room, Ok(stubbed.clone()));
    tab.settle_graph();
    let path = full[3].path.clone();
    tab.select(&path);
    assert_eq!(tab.body(&path), BodyView::Reading, "a stub until read");
    let reads = note_body::reads();
    let request = tab.request_body(&path).unwrap();
    assert_eq!(tab.request_body(&path), None, "asked once");
    assert_eq!(tab.request_body("not/a/note.md"), None);
    let loaded = note_body::load(&request.root, &request.path);
    tab.finish_body(&request, loaded);
    assert_eq!(note_body::reads() - reads, 1, "one file read, no other");
    let BodyView::Loaded(body) = tab.body(&path) else {
        panic!("expected the body");
    };
    assert_eq!(body.note, full[3].note);
    assert_eq!(tab.request_body(&path), None, "cached");

    // The same snapshot again (same hashes) keeps it.
    tab.set_snapshot(room, Ok(stubbed.clone()));
    tab.settle_graph();
    assert!(matches!(tab.body(&path), BodyView::Loaded(_)));
    // The index saw an edit: another content hash for the path drops it.
    let mut edited = stubbed.clone();
    edited.hashes[3] ^= 1;
    edited.stamp ^= 1;
    tab.set_snapshot(room, Ok(edited));
    tab.settle_graph();
    assert_eq!(tab.body(&path), BodyView::Reading);
    assert!(tab.request_body(&path).is_some());

    // A read for a room that was left is dropped.
    let stale = tab.request_body(&full[4].path).unwrap();
    tab.show_room(Path::new("/tmp/other-room"));
    tab.finish_body(&stale, Err("late".into()));
    assert_eq!(tab.body_cache_stats(), (0, 0));
}

#[test]
fn the_body_cache_holds_the_hardware_levels_count() {
    let dir = tempfile::tempdir().unwrap();
    let (full, stubbed) = stub_vault(dir.path(), 30);
    let room = Path::new("/tmp/room-h13-lru");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    tab.set_snapshot(room, Ok(stubbed));
    tab.settle_graph();
    let mut knobs = crate::state::hardware::presets()[1].1;
    knobs.memory_body_cache = 5;
    tab.graph.set_knobs(knobs);
    for note in &full {
        let request = tab.request_body(&note.path).unwrap();
        let loaded = note_body::load(&request.root, &request.path);
        tab.finish_body(&request, loaded);
    }
    let (count, bytes) = tab.body_cache_stats();
    assert_eq!(count, 5);
    let biggest = full.iter().map(|note| note.note.body.len()).max().unwrap();
    assert!(bytes <= 5 * biggest);
    // The newest five stay.
    for note in &full[25..] {
        assert!(matches!(tab.body(&note.path), BodyView::Loaded(_)));
    }
    assert_eq!(tab.body(&full[0].path), BodyView::Reading);
}

#[test]
fn search_shows_stub_matches_at_once_and_streams_body_hits_while_typing() {
    let dir = tempfile::tempdir().unwrap();
    let (full, stubbed) = stub_vault(dir.path(), 60);
    let room = Path::new("/tmp/room-h13-search");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    tab.set_snapshot(room, Ok(stubbed));
    tab.settle_graph();

    // The word is in bodies only: nothing shows until a chunk is read.
    tab.search = "secret1".into();
    let reads = note_body::reads();
    assert!(tab.visible_indices().is_empty(), "no stub has the word");
    let mut job = tab.search_job().expect("a body search");
    assert!(tab.search_job().is_none(), "one job per text");
    assert!(tab.searching_bodies());
    assert_eq!(note_body::reads(), reads, "starting a search reads nothing");
    let chunk = job.next_chunk(20).unwrap();
    let hits = note_body::scan_bodies(&job.root, &chunk, &job.key.query);
    assert_eq!(tab.add_body_hits(&job.key, hits), (true, true));
    let after_one_chunk = tab.visible_indices();
    assert!(
        !after_one_chunk.is_empty(),
        "hits show before the search ends"
    );

    // The user types on: the old job's next chunk is refused and it stops.
    tab.search = "secret10".into();
    let chunk = job.next_chunk(8).unwrap();
    let hits = note_body::scan_bodies(&job.root, &chunk, &job.key.query);
    assert!(
        !tab.add_body_hits(&job.key, hits).0,
        "a chunk of the old text is refused"
    );
    let mut job = tab.search_job().expect("the new text gets its own job");
    while let Some(chunk) = job.next_chunk(note_body::SEARCH_CHUNK) {
        let hits = note_body::scan_bodies(&job.root, &chunk, &job.key.query);
        assert!(tab.add_body_hits(&job.key, hits).0);
    }
    assert!(tab.finish_body_search(&job.key));
    assert!(!tab.searching_bodies());
    assert_eq!(tab.visible_indices(), search(&full, "secret10"));
    assert_ne!(tab.tree_rows().len(), 0);

    // A title match needs no body read at all.
    tab.search = "heading 7".into();
    assert_eq!(tab.visible_indices(), search(&full, "heading 7"));
    // Clearing the search shows everything and runs no job.
    tab.search.clear();
    assert!(tab.search_job().is_none());
    assert_eq!(tab.visible_indices().len(), full.len());
}

#[test]
fn what_a_file_affects_is_read_once_and_kept_while_read_again() {
    let mut tab = MemoryTab::default();
    let start = Instant::now();
    tab.show_room(Path::new("/tmp/a"));
    let first = tab.request_affects("files/a.rs.md", start).expect("a read");
    assert_eq!(tab.request_affects("files/a.rs.md", start), None, "running");
    assert_eq!(tab.affects_view("files/a.rs.md"), AffectsView::Reading);

    tab.finish_affects(&first, Err("no".into()));
    assert_eq!(
        tab.affects_view("files/a.rs.md"),
        AffectsView::Failed("no".into())
    );
    assert_eq!(tab.request_affects("files/a.rs.md", start), None, "holds");

    let later = start + STALENESS_EVERY;
    assert!(tab.request_affects("files/a.rs.md", later).is_some());
    assert_eq!(
        tab.affects_view("files/a.rs.md"),
        AffectsView::Failed("no".into()),
        "the last answer stays"
    );

    let other = tab.request_affects("files/b.rs.md", later).expect("a read");
    tab.finish_affects(&first, Ok(None));
    assert_eq!(tab.affects_view("files/b.rs.md"), AffectsView::Reading);
    tab.show_room(Path::new("/tmp/b"));
    tab.finish_affects(&other, Ok(None));
    assert_eq!(tab.affects_view("files/b.rs.md"), AffectsView::Reading);
}

#[test]
fn a_staleness_pass_runs_first_then_once_a_minute() {
    let mut tab = MemoryTab::default();
    let start = Instant::now();
    tab.show_room(Path::new("/tmp/a"));
    assert!(tab.take_staleness_due(start));
    assert!(!tab.take_staleness_due(start + Duration::from_secs(2)));
    assert!(tab.take_staleness_due(start + STALENESS_EVERY));
    tab.show_room(Path::new("/tmp/b"));
    assert!(
        tab.take_staleness_due(start + STALENESS_EVERY),
        "a new room starts over"
    );
}

/// RAM evidence: what a snapshot keeps per note, full notes against stubs. Prints with
/// `--nocapture`.
#[test]
fn stub_snapshot_keeps_no_body_bytes() {
    let notes = lite_vault(5_000);
    let body_bytes =
        |notes: &[MemoryNote]| -> usize { notes.iter().map(|note| note.note.body.len()).sum() };
    let full_bytes = body_bytes(&notes);
    let stubbed = Snapshot::new(PathBuf::new(), notes, false, Vec::new(), 0).into_stubs();
    let stub_bytes = body_bytes(&stubbed.notes);
    let title_bytes: usize = stubbed
        .facts
        .as_deref()
        .unwrap()
        .iter()
        .map(|fact| fact.title.len() + 1)
        .sum();
    assert!(stub_bytes <= title_bytes);
    eprintln!("h13 5k notes: body bytes full {full_bytes}, stubs {stub_bytes} (title lines only)");
}

#[test]
fn set_snapshot_on_the_ui_thread_is_o1_and_the_graph_is_swapped_in_o1() {
    const N: usize = 10_000;
    let room = Path::new("/tmp/room-t45");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    // Built (and stamped) by the read, off the UI thread, before `set_snapshot` is called.
    let read = snapshot(synthetic_notes(N, 5));
    let start = Instant::now();
    assert!(tab.set_snapshot(room, Ok(read)));
    let set = start.elapsed();
    // Nothing was built or copied: the graph and the notes are still the old (empty) ones.
    assert_eq!(tab.graph.len(), 0);
    assert!(tab.notes().is_empty());
    assert!(set < Duration::from_millis(5), "set_snapshot took {set:?}");

    // The work is a job a background thread runs; the result is applied by swapping.
    let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
        panic!("a rebuild should have been due");
    };
    let built = std::thread::spawn(move || job.run()).join().unwrap();
    let start = Instant::now();
    let retired = tab.apply_graph(built);
    let apply = start.elapsed();
    assert!(
        apply < Duration::from_millis(5),
        "apply_graph took {apply:?}"
    );
    assert_eq!(tab.graph.len(), N);
    assert_eq!(tab.notes().len(), N);
    drop(retired);

    // Filtering updates only the visibility mask without rebuilding the graph.
    let start = Instant::now();
    tab.set_session_age(SessionAge::All);
    assert!(start.elapsed() < Duration::from_millis(50));
    assert_eq!(tab.graph.len(), N, "not rebuilt on the UI thread");
}

#[test]
fn a_burst_of_reads_rebuilds_at_most_ten_times_a_second_and_ends_on_the_latest() {
    let room = Path::new("/tmp/room-t45");
    let mut tab = MemoryTab::default();
    tab.show_room(room);
    let start = Instant::now();
    let mut starts = 0;
    let mut wake: Option<u64> = None;
    for ms in 0..=1_000u64 {
        // A new read every 5 ms, each with one more note than the last.
        if ms % 5 == 0 {
            let count = 1 + (ms / 5) as usize;
            assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(count, 1)))));
        }
        if wake == Some(ms) {
            tab.graph_timer_fired();
            wake = None;
        }
        match tab.next_graph_step(start + Duration::from_millis(ms)) {
            GraphStep::Start(job) => {
                starts += 1;
                assert!(tab.apply_graph(job.run()).is_some());
            }
            GraphStep::Wait(after) => {
                assert!(wake.is_none(), "one timer at a time");
                wake = Some(ms + after.as_millis() as u64);
            }
            GraphStep::Idle => {}
        }
    }
    assert!(starts <= 11, "{starts} rebuilds in one second");
    assert!(starts >= 9, "the burst should still be served ({starts})");
    // Quiet again: the last read is built, none is lost.
    let last = start + Duration::from_millis(1_200);
    if let GraphStep::Start(job) = tab.next_graph_step(last) {
        tab.apply_graph(job.run());
    }
    assert_eq!(tab.notes().len(), 201);
    assert_eq!(tab.graph.len(), 201);
}

#[test]
fn a_rebuild_for_a_room_that_was_left_is_dropped() {
    let (mut tab, room) = tab_with(10);
    tab.gate.forget_clock();
    assert!(tab.set_snapshot(room, Ok(snapshot(synthetic_notes(11, 1)))));
    let GraphStep::Start(job) = tab.next_graph_step(Instant::now()) else {
        panic!("due");
    };
    tab.show_room(Path::new("/tmp/another-room"));
    assert!(tab.apply_graph(job.run()).is_none());
    assert!(tab.notes().is_empty());
    assert_eq!(tab.graph.len(), 0);
}

#[test]
fn graph_shape_persists_across_restarts_and_room_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph-shape.toml");
    let mut tab = MemoryTab::with_shape_path(path.clone());
    assert_eq!(tab.graph_shape(), GraphShape::Brain);

    let room_a = Path::new("/tmp/room-a");
    tab.show_room(room_a);
    assert!(tab.set_snapshot(room_a, Ok(snapshot(synthetic_notes(6, 1)))));
    tab.settle_graph();
    assert_eq!(tab.graph.shape_buffer().unwrap().shape, GraphShape::Brain);

    let job = tab
        .set_graph_shape(GraphShape::World)
        .expect("switch job created");
    assert_eq!(tab.graph_shape(), GraphShape::World);
    assert!(tab.apply_shape_switch(job.run()).is_some());
    assert_eq!(tab.graph.shape_buffer().unwrap().shape, GraphShape::World);

    // Switching rooms keeps the chosen shape and builds the next room's buffer for it.
    let room_b = Path::new("/tmp/room-b");
    tab.show_room(room_b);
    assert_eq!(tab.graph_shape(), GraphShape::World);
    assert_eq!(tab.graph.shape(), GraphShape::World);
    assert!(tab.set_snapshot(room_b, Ok(snapshot(synthetic_notes(4, 1)))));
    tab.settle_graph();
    assert_eq!(tab.graph.shape_buffer().unwrap().shape, GraphShape::World);

    // Reloading from disk remembers the chosen shape.
    let reloaded = MemoryTab::with_shape_path(path);
    assert_eq!(reloaded.graph_shape(), GraphShape::World);
    assert_eq!(reloaded.graph.shape(), GraphShape::World);
}

#[test]
fn comments_go_only_where_core_takes_them() {
    for path in ["decisions/a.md", "knowledge/a.md", "open/a.md"] {
        assert!(can_comment(path, Some("codex")), "{path}");
        assert!(!can_comment(path, Some("roomia")), "{path}");
        assert!(!can_comment(path, None), "{path}");
    }
    for path in ["user/a.md", "problems/a.md", "Start.md"] {
        assert!(!can_comment(path, Some("codex")), "{path}");
    }
}

#[test]
fn a_comment_draft_survives_a_failed_save_and_clears_on_success() {
    let mut tab = MemoryTab::default();
    tab.open_comment("decisions/a.md");
    let comment = tab.comment.as_mut().unwrap();
    assert_eq!(comment.submit(), None);
    comment.input = crate::state::line_input::LineInput::new(" Still true ");
    assert_eq!(comment.submit().as_deref(), Some("Still true"));
    assert_eq!(comment.submit(), None, "one save at a time");

    // A save in flight keeps its box, and another note's result is not this one's.
    tab.open_comment("decisions/b.md");
    tab.finish_comment("decisions/b.md", Ok(()));
    assert!(tab.comment.as_ref().unwrap().saving());

    tab.finish_comment("decisions/a.md", Err("locked".into()));
    tab.open_comment("decisions/a.md");
    let comment = tab.comment.as_mut().unwrap();
    assert_eq!(comment.status, CommentStatus::Failed("locked".into()));
    assert_eq!(comment.submit().as_deref(), Some("Still true"));

    tab.finish_comment("decisions/a.md", Ok(()));
    let comment = tab.comment.as_ref().unwrap();
    assert_eq!(comment.status, CommentStatus::Saved("Still true".into()));
    assert_eq!(comment.input.text(), "");

    tab.open_comment("decisions/a.md");
    assert_eq!(tab.comment.as_ref().unwrap().status, CommentStatus::Editing);
}
