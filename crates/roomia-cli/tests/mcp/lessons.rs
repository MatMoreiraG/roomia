use super::*;

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn job_result_and_room_lessons_use_the_agents_cost_history() -> Result<()> {
    skip_without_nested_bwrap!();
    let temp = fixture_dir()?;
    let home = temp.path();
    let room = Room::init(home.join("room"))?;
    let other = Room::init(home.join("other"))?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nmodels = ['fixture']\neffort = 'high'\n",
    )?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
case "$*" in
*big*) tokens=300000 ;;
*) tokens=100000 ;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"t"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
printf '{"type":"turn.completed","usage":{"input_tokens":%s,"cached_input_tokens":75000,"output_tokens":1000}}\n' "$tokens"
"#,
    )?;
    roomia_core::make_test_program(&codex)?;
    let call = |id: u32, task: &str| {
        tool(
            id,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent": "codex", "task": task, "background": false}),
        )
    };
    let responses = transcript(
        &room,
        home,
        &[call(1, "small one"), call(2, "big one")],
        false,
    )?;
    let job = data(&responses[1])["id"].as_str().unwrap().to_owned();
    let log = room.path().join("agents/codex.lessons.log");
    assert!(fs::read_to_string(&log)?.contains("Input tokens far from this agent's median."));
    let responses = transcript(
        &room,
        home,
        &[
            tool(3, "job_result", json!({"id": job})),
            tool(6, "job_result", json!({"id": job, "full": true})),
            tool(
                4,
                "agent_lesson",
                json!({"agent": "codex", "lesson": "big tasks\nread 3x the input"}),
            ),
            tool(5, "agent_lesson_review", json!({"agent": "codex"})),
        ],
        false,
    )?;
    let result = data(&responses[0]);
    let summary = result["cost_summary"].as_str().unwrap();
    assert!(summary.starts_with("Cost: 300k input"), "{summary}");
    assert!(
        summary.contains("codex's median over 1 earlier job: 100k input"),
        "{summary}"
    );
    assert!(summary.contains("input 3.0x"), "{summary}");
    assert_eq!(data(&responses[1])["cost_summary"], summary);
    let added = data(&responses[2]);
    assert_eq!(added["lesson"], "big tasks read 3x the input");
    assert_eq!(added["entry"]["job"], job);
    assert_eq!(added["entry"]["model"], "fixture");
    assert_eq!(added["entry"]["effort"], "high");
    assert_eq!(added["entry"]["role"], "junior");
    assert!(added["entry"]["seconds"].is_number());
    assert_eq!(added["entry"]["input_tokens"], 300_000);
    assert_eq!(added["entry"]["cached_tokens"], 75_000);
    assert_eq!(added["entry"]["output_tokens"], 1_000);
    assert_eq!(added["entry"]["median"]["input_ratio"], 3.0);
    let reviewed = data(&responses[3]);
    let groups = reviewed["groups"].as_array().unwrap();
    let outlier = groups
        .iter()
        .find(|group| group["text"] == "Input tokens far from this agent's median.")
        .unwrap();
    assert_eq!(outlier["occurrences"], 1);
    assert_eq!(outlier["entries"][0]["job"], job);
    assert_eq!(outlier["entries"][0]["automatic"], true);
    let judgment = groups
        .iter()
        .find(|group| group["text"] == added["lesson"])
        .unwrap();
    assert_eq!(judgment["entries"][0], added["entry"]);

    let responses = transcript(
        &other,
        home,
        &[tool(7, "agent_lesson_review", json!({"agent": "codex"}))],
        false,
    )?;
    assert_eq!(data(&responses[0])["groups"], json!([]));
    assert!(
        !reviewed["card"]
            .as_str()
            .unwrap()
            .contains("big tasks read 3x the input")
    );

    // A called agent cannot write lessons.
    let output = cli(&room, home)
        .env("ROOMIA_ROLE", "senior")
        .args(["lessons", "add", "codex", "self praise"])
        .output()?;
    assert!(!output.status.success());
    Ok(())
}

#[test]
fn lessons_commands_group_review_rotate_and_promote() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    let other = Room::init(home.join("other"))?;
    fs::write(room.path().join("room.toml"), "[lessons]\nmax_lines = 3\n")?;
    trust_fixture(&room, home)?;
    trust_fixture(&other, home)?;
    let run = |room: &Room, args: &[&str]| -> Result<(String, String)> {
        let output = cli(room, home).args(args).output()?;
        let stderr = String::from_utf8(output.stderr)?;
        anyhow::ensure!(output.status.success(), "{args:?}: {stderr}");
        Ok((String::from_utf8(output.stdout)?, stderr))
    };
    let add = |agent: &str, lesson: &str| run(&room, &["lessons", "add", agent, lesson]);
    let phrase = "Use a specific fixture.";
    let (added, _) = add("codex", phrase)?;
    let added: Value = serde_json::from_str(&added)?;
    assert_eq!(added["entry"]["text"], phrase);
    assert!(added["entry"]["date"].is_string());
    assert!(added["entry"]["job"].is_null());
    add("codex", "  USE a specific\nfixture!  ")?;
    add("codex", "Check generated files.")?;
    add("opencode", phrase)?;
    run(&room, &["lessons", "promote", "codex", phrase])?;
    run(&room, &["lessons", "promote", "codex", phrase])?;
    run(
        &room,
        &["lessons", "promote", "codex", "Check the quota.", "--user"],
    )?;
    assert_eq!(
        fs::read_to_string(room.path().join("agents/codex.md"))?,
        "- Use a specific fixture.\n"
    );
    assert_eq!(
        fs::read_to_string(home.join(".config/roomia/agents/codex.md"))?,
        "- Check the quota.\n"
    );
    let (card, _) = run(&other, &["agents", "--manual", "codex"])?;
    assert!(card.contains("Check the quota."));
    assert!(!card.contains(phrase));

    let review = || run(&room, &["lessons", "review", "codex"]).map(|(text, _)| text);
    let exact = review()?;
    assert!(exact.contains("codex lessons (3/3 lines)"), "{exact}");
    assert!(
        exact.contains("2 occurrence(s), 1 line, ~7 tokens, card keywords: match"),
        "{exact}"
    );
    assert!(
        exact.contains("Room counts: codex 2, opencode 1"),
        "{exact}"
    );
    assert!(
        exact.find(phrase) < exact.find("Check generated files."),
        "{exact}"
    );
    assert!(
        exact.contains("Current card")
            && exact.contains("## Your notes")
            && exact.contains("## Room notes")
    );
    // The log is full at 3/3, so that review archived it.
    assert!(
        exact.contains("Archived to agents/codex.lessons.log.old"),
        "{exact}"
    );
    let active = room.path().join("agents/codex.lessons.log");
    let archived = room.path().join("agents/codex.lessons.log.old");
    assert_eq!(fs::read_to_string(&active)?, "# Roomia lessons v1\n");
    assert_eq!(fs::read_to_string(&archived)?.lines().count(), 4);
    add("codex", "Fourth lesson.")?;
    assert!(!review()?.contains("Archived to"));
    add("codex", "Fifth lesson.")?;
    add("codex", "Sixth lesson.")?;
    let reviewed = review()?;
    assert!(
        reviewed.contains("Fourth lesson.")
            && reviewed.contains("Archived to agents/codex.lessons.log.old"),
        "{reviewed}"
    );
    assert_eq!(fs::read_to_string(&active)?, "# Roomia lessons v1\n");
    // The second rotation is appended after the first, not written over it.
    let archived_text = fs::read_to_string(&archived)?;
    assert_eq!(archived_text.lines().count(), 7, "{archived_text}");
    assert!(archived_text.contains(phrase) && archived_text.contains("Sixth lesson."));
    assert!(review()?.contains("codex lessons (0/3 lines)"));
    Ok(())
}

#[test]
fn lesson_full_notice_is_shared_by_cli_and_mcp_and_resets_after_rotation() -> Result<()> {
    let fixture = fixture_dir()?;
    let home = fixture.path();
    let room = Room::init(home.join("room"))?;
    fs::write(room.path().join("room.toml"), "[lessons]\nmax_lines = 1\n")?;
    let add = |text: &str| tool(1, "agent_lesson", json!({"agent": "codex", "lesson": text}));
    let status = tool(2, "room_status", json!({"compact": true}));
    let responses = transcript(&room, home, &[add("First lesson."), status.clone()], false)?;
    let notice = data(&responses[0])["lesson_notices"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        notice.contains("codex's lesson log is full (1/1 lines)"),
        "{notice}"
    );
    assert!(data(&responses[1]).get("lesson_notices").is_none());
    let output = cli(&room, home)
        .args(["lessons", "add", "codex", "Second lesson."])
        .output()?;
    assert!(output.status.success());
    assert!(!String::from_utf8(output.stderr)?.contains("lesson log is full"));
    let reviewed = transcript(
        &room,
        home,
        &[tool(3, "agent_lesson_review", json!({"agent": "codex"}))],
        false,
    )?;
    assert_eq!(data(&reviewed[0])["archived"], true);
    assert_eq!(data(&reviewed[0])["lines"], 2);
    let output = cli(&room, home)
        .args(["lessons", "add", "codex", "Third lesson."])
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains(&notice));
    let responses = transcript(&room, home, &[status], false)?;
    assert!(data(&responses[0]).get("lesson_notices").is_none());
    Ok(())
}
