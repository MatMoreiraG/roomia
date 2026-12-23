//! Turns a Claude Code session transcript (JSONL) into chat items (#267).
//!
//! The transcript format is not a public contract: a record that is unknown,
//! malformed or missing a field gives no items. Only the file passed in is
//! opened. What the user typed becomes [`ChatKind::LeaderMessage`], the side
//! of the chat that sends prompts, and the session's own text becomes
//! [`ChatKind::AgentMessage`].

use std::{
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use roomia_platform::fs::open_nofollow;
use serde_json::Value;

use super::{ChatItem, ChatKind, ChatParseState, claude_blocks, claude_results, count, sum};

/// Once this many bytes are consumed, a read stops at the end of the line.
const CHUNK_BYTES: u64 = 4 * 1024 * 1024;
/// A longer record is skipped without being held in memory.
const LINE_BYTES: u64 = 16 * 1024 * 1024;

/// What one [`read_transcript`] call found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptChunk {
    /// Items in file order. A later item replaces an earlier one with the
    /// same `event_id`.
    pub items: Vec<ChatItem>,
    /// Where the next call starts.
    pub next_offset: u64,
    /// The call stopped at its size limit; call again to read the rest.
    pub more: bool,
}

/// Reads complete lines of the transcript at `path` from byte `offset`, at most
/// about 4 MiB per call. A last line without a newline is left for a later
/// call. Pass the same `state` to the calls on one file.
///
/// A symlink, anything but a regular file, and a file shorter than `offset`
/// (truncated or replaced: start again with a new state) are errors.
///
/// A command without a result stays `Requested`; [`super::finish`] marks those
/// `Unknown` once the session is known to have ended.
pub fn read_transcript(
    path: &Path,
    state: &mut ChatParseState,
    offset: u64,
) -> io::Result<TranscriptChunk> {
    read_limited(path, state, offset, CHUNK_BYTES, LINE_BYTES)
}

fn read_limited(
    path: &Path,
    state: &mut ChatParseState,
    offset: u64,
    chunk_bytes: u64,
    line_bytes: u64,
) -> io::Result<TranscriptChunk> {
    let mut file = open_nofollow(path, OpenOptions::new().read(true))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() < offset {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file, or shorter than the offset",
        ));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let mut chunk = TranscriptChunk {
        items: Vec::new(),
        next_offset: offset,
        more: false,
    };
    let mut line = Vec::new();
    while chunk.next_offset - offset < chunk_bytes {
        line.clear();
        let mut size = (&mut reader)
            .take(line_bytes)
            .read_until(b'\n', &mut line)? as u64;
        if line.last() != Some(&b'\n') {
            if size < line_bytes {
                return Ok(chunk);
            }
            // Too long: drop the rest, once the whole record is there.
            line.clear();
            loop {
                let buffer = reader.fill_buf()?;
                if buffer.is_empty() {
                    return Ok(chunk);
                }
                let end = buffer.iter().position(|&byte| byte == b'\n');
                let used = end.map_or(buffer.len(), |end| end + 1);
                reader.consume(used);
                size += used as u64;
                if end.is_some() {
                    break;
                }
            }
        }
        if let Ok(record) = serde_json::from_slice::<Value>(&line) {
            chunk
                .items
                .extend(parse_record(state, &record, chunk.next_offset));
        }
        chunk.next_offset += size;
    }
    chunk.more = chunk.next_offset < metadata.len();
    Ok(chunk)
}

/// The items of one transcript record. `offset` is where its line starts.
fn parse_record(state: &mut ChatParseState, record: &Value, offset: u64) -> Vec<ChatItem> {
    let flag = |name: &str| record[name].as_bool() == Some(true);
    // Subagent traffic and text the CLI wrote itself are not the conversation.
    if flag("isSidechain") || flag("isMeta") || flag("isCompactSummary") || flag("isSynthetic") {
        return Vec::new();
    }
    let message = &record["message"];
    let content = &message["content"];
    let uuid = record["uuid"].as_str();
    match record["type"].as_str() {
        Some("assistant") => {
            // Equal texts in two records are two messages, not a repeat.
            state.end_turn();
            // One message is written as several records with the same message
            // id, so blocks are named after the record.
            let mut items = claude_blocks(state, uuid, content, offset);
            if message["stop_reason"] == "end_turn" {
                for item in &mut items {
                    if let ChatKind::AgentMessage { final_, .. } = &mut item.kind {
                        *final_ = true;
                    }
                }
            }
            items.extend(usage(state, message, offset));
            items
        }
        Some("user") => {
            let has_result = content
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"));
            if has_result {
                return claude_results(state, content, offset);
            }
            let Some(text) = prompt(content) else {
                return Vec::new();
            };
            let id = uuid.map_or_else(|| format!("prompt-{offset}"), str::to_owned);
            vec![state.item(offset, Some(id), ChatKind::LeaderMessage { text })]
        }
        _ => Vec::new(),
    }
}

/// Token counts of the call behind a message. The records of one message repeat
/// them under one id, so each replaces the one before.
fn usage(state: &ChatParseState, message: &Value, offset: u64) -> Option<ChatItem> {
    let id = message["id"].as_str()?;
    let usage = &message["usage"];
    let cached = count(usage, "cache_read_input_tokens");
    let input = sum(&[
        count(usage, "input_tokens"),
        count(usage, "cache_creation_input_tokens"),
        cached,
    ]);
    let output = count(usage, "output_tokens");
    (input.is_some() || output.is_some()).then(|| {
        state.item(
            offset,
            Some(format!("usage:{id}")),
            ChatKind::Usage {
                input,
                cached,
                output,
            },
        )
    })
}

/// What the user typed, if this user content holds any.
fn prompt(content: &Value) -> Option<String> {
    let texts: Vec<String> = match content {
        Value::String(text) => typed(text).into_iter().collect(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| typed(block["text"].as_str()?))
            .collect(),
        _ => Vec::new(),
    };
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// The trimmed text between `<name>` and `</name>`.
fn tagged<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{name}>"))?;
    Some(rest.split_once(&format!("</{name}>"))?.0.trim())
}

/// Drops the text the CLI records as the user's, and shows a slash command the
/// way it was typed.
fn typed(text: &str) -> Option<String> {
    let text = text.trim();
    if text.starts_with("<command-name>") || text.starts_with("<command-message>") {
        let command = tagged(text, "command-name")?;
        let args = tagged(text, "command-args").unwrap_or_default();
        return Some(format!("{command} {args}").trim_end().to_owned());
    }
    let generated = [
        "<local-command-",
        "<task-notification>",
        "<system-reminder>",
        "<bash-",
        "[Request interrupted",
    ];
    (!text.is_empty() && !generated.iter().any(|start| text.starts_with(start)))
        .then(|| text.to_owned())
}

#[cfg(test)]
mod tests;
