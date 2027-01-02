use std::{fs, io::Write};

use serde_json::json;

use super::*;
use crate::chat::CommandStatus;

fn jsonl(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

fn kinds(items: &[ChatItem]) -> Vec<ChatKind> {
    items.iter().map(|item| item.kind.clone()).collect()
}

fn said(text: &str, final_: bool) -> ChatKind {
    ChatKind::AgentMessage {
        text: text.into(),
        final_,
    }
}

fn asked(text: &str) -> ChatKind {
    ChatKind::LeaderMessage { text: text.into() }
}

fn command(status: CommandStatus) -> ChatKind {
    ChatKind::Command {
        command: "ls".into(),
        status,
        exit_code: None,
        deviation: false,
    }
}

#[test]
fn a_session_becomes_chat_items() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.jsonl");
    let assistant = |uuid: &str, block: Value| json!({"type":"assistant","uuid":uuid,"message":{"id":"m1","content":[block]}});
    fs::write(
        &path,
        jsonl(&[
            json!({"type":"user","uuid":"u1","message":{"content":"List files"}}),
            assistant("a1", json!({"type":"thinking","thinking":"secret"})),
            assistant("a2", json!({"type":"text","text":"Looking"})),
            assistant("a3", json!({"type":"text","text":"Looking"})),
            assistant(
                "a4",
                json!({"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}),
            ),
            json!({"type":"user","toolUseResult":{},"message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}),
            json!({"type":"assistant","uuid":"a5","message":{"id":"m2","stop_reason":"end_turn",
                "content":[{"type":"text","text":"Done"}],
                "usage":{"input_tokens":1,"cache_read_input_tokens":2,"output_tokens":3}}}),
        ]),
    )?;
    let chunk = read_transcript(&path, &mut ChatParseState::new("s"), 0)?;
    assert_eq!(
        kinds(&chunk.items),
        [
            asked("List files"),
            ChatKind::Thinking,
            said("Looking", false),
            said("Looking", false),
            command(CommandStatus::Requested),
            command(CommandStatus::Completed),
            said("Done", true),
            ChatKind::Usage {
                input: Some(3),
                cached: Some(2),
                output: Some(3)
            },
        ]
    );
    assert_ne!(chunk.items[2].event_id, chunk.items[3].event_id);
    assert_eq!(chunk.next_offset, fs::metadata(&path)?.len());
    assert!(!chunk.more);
    Ok(())
}

fn classify(record: Value) -> RecordClass {
    let line = format!("{record}\n");
    classify_line(&mut ChatParseState::new("s"), line.as_bytes(), 0)
}

fn shown(record: Value) -> Vec<ChatKind> {
    match classify(record) {
        RecordClass::Shown(items) => kinds(&items),
        other => panic!("not shown: {other:?}"),
    }
}

fn user(content: Value) -> Value {
    json!({"type":"user","message":{"content":content}})
}

fn reply(content: Value) -> Value {
    json!({"type":"assistant","uuid":"a","message":{"content":content}})
}

#[test]
fn records_the_chat_is_not_meant_to_draw_are_left_out() {
    let text = |text: &str| user(json!(text));
    for record in [
        json!({"type":"file-history-snapshot"}),
        json!({"type":"data-flow-incomplete"}),
        json!({"type":"declined-call"}),
        json!({"type":"system","subtype":"turn_duration"}),
        json!({"type":"attachment","attachment":{"type":"date"}}),
        json!({"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","isMeta":true,"prompt":"x"}}),
        json!({"type":"user","isMeta":true,"message":{"content":"meta"}}),
        json!({"type":"user","isSidechain":true,"message":{"content":"subagent"}}),
        json!({"type":"user","isCompactSummary":true,"message":{"content":"summary"}}),
        text("<local-command-stdout>out</local-command-stdout>"),
        text("<task-notification>done</task-notification>"),
        text("[Request interrupted by user]"),
        reply(json!([{"type":"tool_use","id":"r","name":"Read","input":{}}])),
        // A meeting read from the mail and answered shows in the meeting, not in the chat.
        reply(
            json!([{"type":"tool_use","id":"m","name":"mcp__plugin_roomia_room__meeting_answer",
            "input":{"request":"conduct.m.1.1","answer":{"message":"Go."}}}]),
        ),
        user(json!([{"type":"tool_result","tool_use_id":"m","content":"Recorded."}])),
    ] {
        assert_eq!(classify(record.clone()), RecordClass::LeftOut, "{record}");
    }
}

#[test]
fn what_cannot_be_shown_faithfully_is_unsupported() {
    use Unsupported::*;
    let tool = |name: &str| reply(json!([{"type":"tool_use","id":"t","name":name,"input":{}}]));
    for (record, reason) in [
        (json!([1]), Malformed),
        (json!({"type":"user"}), Malformed),
        (reply(json!("not blocks")), Malformed),
        (tool("Bash"), Malformed),
        (json!({"type":"new-kind"}), UnknownRecord),
        (reply(json!([{"type":"new-block"}])), UnknownContent),
        (tool("AskUserQuestion"), Interactive),
        (user(json!("<bash-input>ls</bash-input>")), ShellCommand),
        (user(json!([{"type":"image"}])), Attachment),
        (
            user(json!("<system-reminder>a</system-reminder> and this")),
            Mismatch,
        ),
        // Trimming would take the indentation the message starts with.
        (reply(json!([{"type":"text","text":"    code"}])), Mismatch),
        // The second of two equal blocks would replace the first.
        (
            reply(json!([{"type":"text","text":"a"},{"type":"text","text":"a"}])),
            Mismatch,
        ),
    ] {
        assert_eq!(
            classify(record.clone()),
            RecordClass::Unsupported(reason),
            "{record}"
        );
    }
    let mut state = ChatParseState::new("s");
    assert_eq!(
        classify_line(&mut state, b"{broken\n", 0),
        RecordClass::Unsupported(Malformed)
    );
}

#[test]
fn a_record_being_written_is_incomplete() {
    let mut state = ChatParseState::new("s");
    assert_eq!(
        classify_line(&mut state, br#"{"type":"us"#, 0),
        RecordClass::Incomplete
    );
}

#[test]
fn what_the_user_typed_is_shown_whole() {
    assert_eq!(
        shown(user(json!(
            "<command-message>loop</command-message>\n<command-name>/loop</command-name>\n<command-args>5m x</command-args>"
        ))),
        [asked("/loop 5m x")]
    );
    assert_eq!(shown(user(json!("\n  a\r\n  b\n"))), [asked("  a\n  b")]);
    assert_eq!(
        shown(user(
            json!([{"type":"text","text":"[Image #1] look"},{"type":"image"}])
        )),
        [asked("[Image #1] look")]
    );
    assert_eq!(
        shown(
            json!({"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","prompt":"and this"}})
        ),
        [asked("and this")]
    );
}

#[test]
fn a_reader_starts_at_a_whole_line() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "ab\ncd\nef")?;
    assert_eq!(line_start(&path, 0)?, Some(0));
    assert_eq!(line_start(&path, 3)?, Some(3));
    assert_eq!(line_start(&path, 4)?, Some(6));
    assert_eq!(line_start(&path, 7)?, None);
    Ok(())
}

#[test]
fn reads_appended_lines_from_the_offset() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.jsonl");
    let call = jsonl(
        &[json!({"type":"assistant","uuid":"a","message":{"content":[
        {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}})],
    );
    let result = jsonl(&[json!({"type":"user","message":{"content":[
        {"type":"tool_result","tool_use_id":"t1","is_error":true}]}})]);
    let (head, tail) = result.split_at(20);
    fs::write(&path, format!("{call}{head}"))?;
    let mut state = ChatParseState::new("s");
    let first = read_transcript(&path, &mut state, 0)?;
    assert_eq!(kinds(&first.items), [command(CommandStatus::Requested)]);
    assert_eq!(first.next_offset, call.len() as u64);

    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(tail.as_bytes())?;
    let second = read_transcript(&path, &mut state, first.next_offset)?;
    assert_eq!(kinds(&second.items), [command(CommandStatus::Failed)]);
    assert_eq!(second.items[0].offset, first.next_offset);

    fs::write(&path, "")?;
    assert!(read_transcript(&path, &mut state, second.next_offset).is_err());
    Ok(())
}

#[test]
fn limits_a_call_and_skips_an_oversized_record() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.jsonl");
    let user = |content: String| json!({"type":"user","message":{"content":content}});
    let text = jsonl(&[
        user("x".repeat(500)),
        user("one".into()),
        user("two".into()),
    ]);
    fs::write(&path, &text)?;
    let mut state = ChatParseState::new("s");
    let first = read_limited(&path, &mut state, 0, 1, 100)?;
    assert!(first.items.is_empty() && first.more);
    assert_eq!(first.unsupported, Some(Unsupported::TooLarge));
    let second = read_limited(&path, &mut state, first.next_offset, 1, 100)?;
    assert_eq!(kinds(&second.items), [asked("one")]);
    assert!(second.more);
    let third = read_limited(&path, &mut state, second.next_offset, 1, 100)?;
    assert_eq!(kinds(&third.items), [asked("two")]);
    assert!(!third.more);

    // An oversized record still being written is not passed over.
    fs::write(&path, "x".repeat(500))?;
    assert_eq!(read_limited(&path, &mut state, 0, 1, 100)?.next_offset, 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn refuses_a_symlink() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("session.jsonl");
    let link = dir.path().join("link.jsonl");
    fs::write(&file, "")?;
    std::os::unix::fs::symlink(&file, &link)?;
    assert!(read_transcript(&link, &mut ChatParseState::new("s"), 0).is_err());
    Ok(())
}
