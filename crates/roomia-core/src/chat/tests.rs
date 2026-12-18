use super::*;

fn run(adapter: &str, lines: &[&str]) -> Vec<ChatItem> {
    let mut state = ChatParseState::new("job1");
    let mut items = Vec::new();
    let mut offset = 0;
    for line in lines {
        items.extend(parse_line(adapter, &mut state, line, offset));
        offset += line.len() as u64 + 1;
    }
    items
}

fn agent(text: &str, final_: bool) -> ChatKind {
    ChatKind::AgentMessage {
        text: text.into(),
        final_,
    }
}

fn usage(input: u64, cached: u64, output: u64) -> ChatKind {
    ChatKind::Usage {
        input: Some(input),
        cached: Some(cached),
        output: Some(output),
    }
}

#[test]
fn family_detection() {
    assert_eq!(detect_family("Claude"), Some(ChatFamily::Claude));
    assert_eq!(detect_family("local"), Some(ChatFamily::OpenCode));
    assert_eq!(detect_family("opencode"), Some(ChatFamily::OpenCode));
    assert_eq!(detect_family("nope"), None);
}

#[test]
fn claude_fixture() {
    let items = run(
        "claude",
        &[
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Looking"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":false}]}}"#,
            r#"{"type":"result","result":"Done","usage":{"input_tokens":5,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":7}}"#,
        ],
    );
    assert_eq!(items.len(), 5);
    assert_eq!(items[0].kind, agent("Looking", false));
    assert_eq!(items[0].job_id, "job1");
    assert_eq!(items[1].event_id.as_deref(), Some("t1"));
    assert!(matches!(
        items[2].kind,
        ChatKind::Command {
            status: CommandStatus::Done,
            ..
        }
    ));
    assert_eq!(items[3].kind, agent("Done", true));
    assert_eq!(items[4].kind, usage(10, 3, 7));
}

#[test]
fn repeated_final_answer_is_deduplicated() {
    let items = run(
        "claude",
        &[
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"All set"}]}}"#,
            r#"{"type":"result","result":"All set"}"#,
        ],
    );
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].event_id, items[1].event_id);
    assert_eq!(items[0].offset, items[1].offset);
    assert_eq!(items[1].kind, agent("All set", true));
}

#[test]
fn empty_thinking_is_marker_only() {
    for block in [
        r#"{"type":"thinking","thinking":"","signature":"x"}"#,
        r#"{"type":"thinking","thinking":"secret"}"#,
    ] {
        let line = format!(r#"{{"type":"assistant","message":{{"id":"m1","content":[{block}]}}}}"#);
        let items = run("claude", &[&line]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, ChatKind::Thinking);
    }
}

#[test]
fn codex_pending_then_completed_command() {
    let items = run(
        "codex",
        &[
            r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"cargo fmt","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"cargo fmt","exit_code":1,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"hidden"}}"#,
            r#"{"type":"item.completed","item":{"id":"a1","type":"agent_message","text":"Done"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":14,"cached_input_tokens":3,"output_tokens":8}}"#,
        ],
    );
    assert_eq!(items.len(), 6);
    assert_eq!(items[0].event_id, items[1].event_id);
    assert!(matches!(
        items[0].kind,
        ChatKind::Command {
            status: CommandStatus::Pending,
            exit_code: None,
            ..
        }
    ));
    assert!(matches!(
        items[1].kind,
        ChatKind::Command {
            status: CommandStatus::Failed,
            exit_code: Some(1),
            ..
        }
    ));
    assert_eq!(items[2].kind, ChatKind::Thinking);
    assert_eq!(items[3].kind, agent("Done", false));
    // The turn end marks the last message final under the same id.
    assert_eq!(items[4].event_id.as_deref(), Some("a1"));
    assert_eq!(items[4].kind, agent("Done", true));
    assert_eq!(items[5].kind, usage(14, 3, 8));
}

#[test]
fn agy_envelope_and_bare_response() {
    let wrapped = run(
        "agy",
        &[
            r#"{"event":"result","result":{"conversation_id":"c","status":"SUCCESS","response":"Hi","usage":{"input_tokens":4,"cache_read_tokens":1,"output_tokens":2}}}"#,
        ],
    );
    assert_eq!(wrapped.len(), 2);
    assert_eq!(wrapped[0].kind, agent("Hi", true));
    assert_eq!(wrapped[1].kind, usage(4, 1, 2));
    let bare = run("agy", &[r#"{"conversation_id":"c","response":"Yo"}"#]);
    assert_eq!(bare[0].kind, agent("Yo", true));
    let step = run("agy", &[r#"{"event":"step_update","text":"working"}"#]);
    assert!(step.is_empty());
}

#[test]
fn copilot_fixture() {
    let items = run(
        "copilot",
        &[
            r#"{"type":"assistant.message","data":{"content":"calling","toolRequests":[{"id":"x"}]}}"#,
            r#"{"type":"assistant.message","data":{"content":"The answer","phase":"final_answer","toolRequests":[]}}"#,
        ],
    );
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, agent("The answer", true));
}

#[test]
fn cursor_fixture() {
    let items = run(
        "cursor",
        &[
            r#"{"type":"result","subtype":"success","result":"Ok","usage":{"inputTokens":10,"outputTokens":3,"cacheReadTokens":4,"cacheWriteTokens":1}}"#,
        ],
    );
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].kind, agent("Ok", true));
    assert_eq!(items[1].kind, usage(15, 4, 3));
}

#[test]
fn devin_plain_text_is_one_message() {
    let items = run("devin", &["first line", "second line"]);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].event_id, items[1].event_id);
    assert_eq!(items[1].kind, agent("first line\nsecond line", true));
    assert_eq!(items[1].offset, 0);
}

#[test]
fn opencode_and_local_fixture() {
    let lines = [
        r#"{"type":"text","part":{"id":"p1","text":"Hello"}}"#,
        r#"{"type":"tool_use","part":{"tool":"bash","state":{"input":{"command":"ls"}}}}"#,
        r#"{"type":"step_finish","part":{"tokens":{"input":100,"output":5,"reasoning":2,"cache":{"read":40,"write":0}}}}"#,
    ];
    for adapter in ["opencode", "local"] {
        let items = run(adapter, &lines);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, agent("Hello", false));
        assert_eq!(items[1].kind, usage(140, 40, 7));
    }
}

#[test]
fn malformed_and_foreign_lines_are_skipped() {
    let items = run(
        "claude",
        &[
            "{not json",
            "warning: something on stderr",
            "[1,2]",
            "",
            r#"{"type":"assistant","message":{"content":"oops"}}"#,
        ],
    );
    assert!(items.is_empty());
    assert!(run("unknown", &[r#"{"type":"result","result":"x"}"#]).is_empty());
}

#[test]
fn partial_line_is_skipped_then_whole_line_parses() {
    let line = r#"{"type":"result","result":"Fine"}"#;
    let mut state = ChatParseState::new("job1");
    assert!(parse_line("claude", &mut state, &line[..15], 0).is_empty());
    let items = parse_line("claude", &mut state, line, 40);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].offset, 40);
}
