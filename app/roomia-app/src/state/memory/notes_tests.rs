use super::tests::*;
use super::*;

#[test]
fn resolves_wikilinks_and_builds_backlinks_and_search_results() {
    let notes = vec![
        note(
            "knowledge/merge.md",
            "[[decisions/locking|locking]]",
            "summary: Merge locking",
        ),
        note("decisions/locking.md", "A rule", "type: rule"),
        note("user/scratch.md", "nothing", ""),
    ];
    assert_eq!(resolve_link(&notes, "decisions/locking|locking"), Some(1));
    assert_eq!(backlinks(&notes, "decisions/locking.md"), [0]);
    assert_eq!(search(&notes, "merge lock"), [0]);
    assert_eq!(search(&notes, "nothing"), [2]);
}

#[test]
fn the_last_note_is_the_newest_stamped_one() {
    let notes = vec![
        note("a.md", "", "created: 2026-12-01"),
        note("b.md", "", "created: 2026-11-01\nchecked: 2026-12-07"),
        note("c.md", "", ""),
    ];
    assert_eq!(newest_note(&notes).map(|n| n.path.as_str()), Some("b.md"));
    assert!(newest_note(&notes[2..]).is_none());
}

#[test]
fn identifies_faded_notes_and_thick_border_types() {
    let mut outdated = note("knowledge/trap.md", "", "type: trap\nstatus: outdated");
    outdated.state = Staleness::MaybeOutdated;
    assert!(is_faded(&outdated));
    assert!(is_thick_border(&outdated));
}

#[test]
fn rebuild_comes_from_the_tag_not_the_writer() {
    assert!(is_rebuilt(&note("knowledge/a.md", "", "tags: [ Rebuild ]")));
    assert!(!is_rebuilt(&note("knowledge/b.md", "", "writer: rebuild")));
    assert!(!is_rebuilt(&note("knowledge/c.md", "", "")));
}

#[test]
fn outcome_tone_maps_outcomes() {
    assert_eq!(outcome_tone("merged"), OutcomeTone::Good);
    assert_eq!(outcome_tone("failed"), OutcomeTone::Bad);
    assert_eq!(outcome_tone("blocked"), OutcomeTone::Warn);
    assert_eq!(outcome_tone("timeout"), OutcomeTone::Warn);
}

#[test]
fn bulletin_filters_by_agent_outcome_and_about_newest_first() {
    let notes = vec![
        note(
            "files/merge_queue.rs.md",
            "Queue logic",
            "type: file\naliases: [crates/roomia-core/src/merge_queue.rs]",
        ),
        note(
            "sessions/2026-12/Job a1 (2026-12-05).md",
            "Fixed [[merge_queue.rs]] deadlock.",
            "type: session\njob: a1\nagent: claude\naccount: claude2\noutcome: merged\nstarted: 2026-12-05T09:00:00Z\nsummary: Fixed deadlock",
        ),
        note(
            "sessions/2026-12/Job b2 (2026-12-06).md",
            "Tests failed on sandbox.",
            "type: session\njob: b2\nagent: codex\naccount: codex1\noutcome: failed\nstarted: 2026-12-06T11:30:00Z\nsummary: Sandbox check failed",
        ),
        note(
            "sessions/2026-12/Job c3 (2026-12-06).md",
            "Blocked on merge_queue conflict.",
            "type: session\njob: c3\nagent: claude\naccount: claude2\noutcome: blocked\nstarted: 2026-12-06T14:00:00Z\nsummary: Merge conflict",
        ),
    ];

    let all = bulletin_entries(&notes, None, &BulletinFilter::default());
    assert_eq!(
        all.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(),
        ["Merge conflict", "Sandbox check failed", "Fixed deadlock"]
    );

    let by_agent = bulletin_entries(
        &notes,
        None,
        &BulletinFilter {
            agent: Some("claude2".into()),
            ..Default::default()
        },
    );
    assert_eq!(by_agent.len(), 2);
    assert_eq!(by_agent[0].summary, "Merge conflict");
    assert_eq!(by_agent[1].summary, "Fixed deadlock");

    let by_outcome = bulletin_entries(
        &notes,
        None,
        &BulletinFilter {
            outcome: Some("failed".into()),
            ..Default::default()
        },
    );
    assert_eq!(by_outcome.len(), 1);
    assert_eq!(by_outcome[0].summary, "Sandbox check failed");

    // "about" matches both text and wikilink targets resolved by alias.
    let by_about = bulletin_entries(
        &notes,
        None,
        &BulletinFilter {
            about: "crates/roomia-core/src/merge_queue.rs".into(),
            ..Default::default()
        },
    );
    assert_eq!(by_about.len(), 1);
    assert_eq!(by_about[0].summary, "Fixed deadlock");

    let combined = bulletin_entries(
        &notes,
        None,
        &BulletinFilter {
            agent: Some("claude2".into()),
            outcome: Some("blocked".into()),
            about: "merge_queue".into(),
        },
    );
    assert_eq!(combined.len(), 1);
    assert_eq!(combined[0].summary, "Merge conflict");
}

#[test]
fn a_wiki_page_never_counts_as_a_note_to_look_at() {
    let front = "type: decision\nstatus: proposed\nverified_by: []\ncreated: 2026-12-01";
    let mut page = note("wiki/files/a.rs.md", "", front);
    page.state = Staleness::AnchorLost;
    assert!(!is_proposed(&page) && !is_unverified(&page) && !is_faded(&page));
    assert!(newest_note(std::slice::from_ref(&page)).is_none());

    // Links between pages ask for no concept; the same links from notes do.
    let concepts = |folder: &str| {
        let mut tab = MemoryTab::default();
        let room = Path::new("/tmp/room");
        tab.show_room(room);
        let body = "[[locking]] [[wiki/files/gone.rs]]";
        let notes = (0..3).map(|i| note(&format!("{folder}/n{i}.md"), body, ""));
        tab.set_snapshot(room, Ok(snapshot(notes.collect())));
        tab.settle_graph();
        let concepts = tab.finder_concepts().into_iter();
        concepts.map(|concept| concept.term).collect::<Vec<_>>()
    };
    assert!(concepts("wiki/files").is_empty());
    assert_eq!(concepts("knowledge"), ["locking"]);
}

#[test]
fn identifies_unverified_and_proposed_badges() {
    let unverified = note(
        "files/vault.rs.md",
        "body",
        "type: file\nstatus: written\nverified_by: []",
    );
    let verified = note(
        "files/vault.rs.md",
        "body",
        "type: file\nstatus: written\nverified_by: [claude2]",
    );
    let stub = note(
        "files/stub.rs.md",
        "body",
        "type: file\nstatus: stub\nverified_by: []",
    );
    let proposed = note(
        "decisions/use-report.md",
        "body",
        "type: decision\nstatus: proposed",
    );
    let user_note = note("user/scratch.md", "plain text", "");

    assert!(is_unverified(&unverified));
    assert!(!is_proposed(&unverified));
    assert!(!is_unverified(&verified));
    assert!(!is_unverified(&stub));
    assert!(is_proposed(&proposed));
    assert!(!is_unverified(&proposed));
    assert!(!is_unverified(&user_note));
    assert!(!is_proposed(&user_note));
}

#[test]
fn finding_a_note_in_the_graph_focuses_it_without_leaving_the_graph() {
    let mut tab = MemoryTab::default();
    let room = Path::new("/tmp/room");
    tab.show_room(room);
    let notes = vec![
        note("knowledge/locking.md", "", ""),
        note("knowledge/merge.md", "", ""),
    ];
    tab.set_snapshot(room, Ok(snapshot(notes)));
    tab.settle_graph();
    tab.set_view(MemoryView::Graph);

    tab.set_graph_find_query("  ".into());
    assert!(tab.graph_find_hits.is_empty());

    tab.graph_find_row = 3;
    tab.set_graph_find_query("locking".into());
    assert_eq!(tab.graph_find_row, 0);
    let paths: Vec<_> = tab.graph_find_hits.iter().map(|hit| &hit.path).collect();
    assert_eq!(paths, ["knowledge/locking.md"]);

    let selected = tab.selected_path().map(str::to_owned);
    assert!(tab.focus_graph_note("knowledge/locking.md"));
    assert_eq!(
        tab.graph.focus_on_entry.as_deref(),
        Some("knowledge/locking.md")
    );
    assert_eq!(tab.view, MemoryView::Graph);
    assert_eq!(tab.selected_path(), selected.as_deref());

    assert!(!tab.focus_graph_note("knowledge/gone.md"));
}
