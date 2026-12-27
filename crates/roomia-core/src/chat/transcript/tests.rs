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

#[test]
fn unknown_malformed_and_generated_records_are_skipped() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("session.jsonl");
    let user = |content: &str| json!({"type":"user","message":{"content":content}});
    let mut text = String::from("{broken\n\n[1]\nnull\n\"user\"\n");
    text += &jsonl(&[
        json!({"type":"new-kind","message":{"content":"x"}}),
        json!({"type":"user"}),
        json!({"type":"assistant","message":{"content":"not blocks"}}),
        json!({"type":"user","isMeta":true,"message":{"content":"meta"}}),
        json!({"type":"user","isSidechain":true,"message":{"content":"subagent"}}),
        json!({"type":"user","isCompactSummary":true,"message":{"content":"summary"}}),
        user("<local-command-stdout>out</local-command-stdout>"),
        user("<task-notification>done</task-notification>"),
        user("[Request interrupted by user]"),
        user(
            "<command-message>loop</command-message>\n<command-name>/loop</command-name>\n<command-args>5m x</command-args>",
        ),
    ]);
    fs::write(&path, text)?;
    let chunk = read_transcript(&path, &mut ChatParseState::new("s"), 0)?;
    assert_eq!(kinds(&chunk.items), [asked("/loop 5m x")]);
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
