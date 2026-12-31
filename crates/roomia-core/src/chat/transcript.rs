//! Turns a Claude Code session transcript (JSONL) into chat items (#267).
//!
//! The transcript format is not a public contract, so every record is
//! classified ([`RecordClass`]): shown, deliberately left out, incomplete or
//! unsupported. A visible thing the chat cannot show faithfully is never passed
//! over in silence. Only the file passed in is opened. What the user typed becomes [`ChatKind::LeaderMessage`], the side
//! of the chat that sends prompts, and the session's own text becomes
//! [`ChatKind::AgentMessage`].

use std::{
    fs::{File, OpenOptions},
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
    /// Why the first record the chat cannot show faithfully was refused.
    pub unsupported: Option<Unsupported>,
}

/// What became of one transcript line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordClass {
    /// Items for the chat, checked against the text of the record.
    Shown(Vec<ChatItem>),
    /// Nothing the chat is meant to draw.
    LeftOut,
    /// Still being written: read it again later.
    Incomplete,
    /// Something the chat cannot show faithfully.
    Unsupported(Unsupported),
}

/// Why the chat cannot stand in for the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// The transcript cannot be read.
    Unreadable,
    /// Not a JSON object, or a field the record needs is missing.
    Malformed,
    /// A record longer than the reader holds.
    TooLarge,
    /// A message longer than the chat keeps.
    TooLong,
    /// A record type this reader does not know.
    UnknownRecord,
    /// A content block this reader does not know.
    UnknownContent,
    /// The text to draw differs from the text of the record.
    Mismatch,
    /// A question or plan that is answered in the terminal.
    Interactive,
    /// A `!` shell command typed by the user.
    ShellCommand,
    /// An image or document the message text does not stand for.
    Attachment,
}

/// Record types that carry the CLI's own bookkeeping, never the conversation.
const BOOKKEEPING: &[&str] = &[
    "agent-color",
    "agent-name",
    "agent-setting",
    "ai-title",
    "api-request",
    "api-request-blob",
    "api-request-route",
    "api-request-shape",
    "artifact-autoreact-ledger",
    "atis-latch",
    "bridge-session",
    "call-started",
    "continued-in",
    "cost-state",
    "custom-title",
    "data-flow-incomplete",
    "data-flow-records",
    "declined-call",
    "derived-from",
    "file-history-delta",
    "file-history-snapshot",
    "last-prompt",
    "mode",
    "permission-mode",
    "pr-link",
    "progress",
    "queue-operation",
    "session-owner",
    "summary",
    "tag",
    "tools-used",
    "worktree-state",
];

/// Notices of the CLI about itself.
const NOTICES: &[&str] = &[
    "api_error",
    "away_summary",
    "bridge_status",
    "compact_boundary",
    "informational",
    "local_command",
    "microcompact_boundary",
    "permission_retry",
    "scheduled_task_fire",
    "stop_hook_summary",
    "turn_duration",
];

/// Reads complete lines of the transcript at `path` from byte `offset`, at most about 4 MiB per call. A last line
/// without a newline is left for a later call. Pass the same `state` to calls on one file.
/// Every line read is classified; the first refusal is in [`TranscriptChunk::unsupported`].
/// A symlink, anything but a regular file, and a file shorter than `offset` (truncated or replaced: start again with a
/// new state) are errors.
/// A command without a result stays `Requested`; [`super::finish`] marks those `Unknown` once the session is known to
/// have ended.
pub fn read_transcript(
    path: &Path,
    state: &mut ChatParseState,
    offset: u64,
) -> io::Result<TranscriptChunk> {
    read_limited(path, state, offset, CHUNK_BYTES, LINE_BYTES)
}

/// Read from the same open file used to locate the history window. A rename between
/// chunks must never combine two transcripts in one parser.
pub fn read_transcript_file(
    file: &mut File,
    state: &mut ChatParseState,
    offset: u64,
) -> io::Result<TranscriptChunk> {
    read_from(file, state, offset, CHUNK_BYTES, LINE_BYTES)
}

/// Where the first whole line at or after byte `from` starts, for a reader that begins in
/// the middle of a transcript. `None` while the line cut by `from` is still being written.
pub fn line_start(path: &Path, from: u64) -> io::Result<Option<u64>> {
    let Some(before) = from.checked_sub(1) else {
        return Ok(Some(0));
    };
    let mut file = open_nofollow(path, OpenOptions::new().read(true))?;
    file.seek(SeekFrom::Start(before))?;
    let (length, ended) = skip_line(&mut BufReader::new(file))?;
    Ok(ended.then(|| before + length))
}

/// Consumes up to and including the next newline, holding nothing. Returns the bytes
/// consumed and whether a newline ended them.
fn skip_line(reader: &mut impl BufRead) -> io::Result<(u64, bool)> {
    let mut length = 0;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok((length, false));
        }
        let end = buffer.iter().position(|&byte| byte == b'\n');
        let used = end.map_or(buffer.len(), |end| end + 1);
        reader.consume(used);
        length += used as u64;
        if end.is_some() {
            return Ok((length, true));
        }
    }
}

fn read_limited(
    path: &Path,
    state: &mut ChatParseState,
    offset: u64,
    chunk_bytes: u64,
    line_bytes: u64,
) -> io::Result<TranscriptChunk> {
    let mut file = open_nofollow(path, OpenOptions::new().read(true))?;
    read_from(&mut file, state, offset, chunk_bytes, line_bytes)
}

fn read_from(
    file: &mut File,
    state: &mut ChatParseState,
    offset: u64,
    chunk_bytes: u64,
    line_bytes: u64,
) -> io::Result<TranscriptChunk> {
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
        unsupported: None,
    };
    let mut line = Vec::new();
    while chunk.next_offset - offset < chunk_bytes {
        line.clear();
        let mut size = (&mut reader)
            .take(line_bytes)
            .read_until(b'\n', &mut line)? as u64;
        let class = if line.last() != Some(&b'\n') && size >= line_bytes {
            // Too long: drop the rest, once the whole record is there.
            let (rest, ended) = skip_line(&mut reader)?;
            if !ended {
                return Ok(chunk);
            }
            size += rest;
            RecordClass::Unsupported(Unsupported::TooLarge)
        } else {
            classify_line(state, &line, chunk.next_offset)
        };
        match class {
            RecordClass::Incomplete => return Ok(chunk),
            RecordClass::Shown(items) => chunk.items.extend(items),
            RecordClass::Unsupported(reason) => {
                chunk.unsupported.get_or_insert(reason);
            }
            RecordClass::LeftOut => {}
        }
        chunk.next_offset += size;
    }
    chunk.more = chunk.next_offset < metadata.len();
    Ok(chunk)
}

/// Classifies one line, with its newline. `offset` is where it starts.
pub fn classify_line(state: &mut ChatParseState, line: &[u8], offset: u64) -> RecordClass {
    if line.last() != Some(&b'\n') {
        return RecordClass::Incomplete;
    }
    if line.trim_ascii().is_empty() {
        return RecordClass::LeftOut;
    }
    match serde_json::from_slice::<Value>(line) {
        Ok(record) if record.is_object() => match parse_record(state, &record, offset) {
            Ok(items) if items.is_empty() => RecordClass::LeftOut,
            Ok(items) => RecordClass::Shown(items),
            Err(reason) => RecordClass::Unsupported(reason),
        },
        _ => RecordClass::Unsupported(Unsupported::Malformed),
    }
}

/// The speakers the initial history search looks for.
pub enum Speaker {
    User,
    Assistant,
}

/// Locate conversation without advancing the parser or checking display text. Only
/// the forward replay classifies the selected records and validates their items.
pub fn speaker(line: &[u8]) -> Option<Speaker> {
    let record: Value = serde_json::from_slice(line).ok()?;
    if ignored(&record) {
        return None;
    }
    let content = &record["message"]["content"];
    let blocks = content.as_array().into_iter().flatten();
    let mut texts = blocks
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str());
    match record["type"].as_str()? {
        "assistant" if texts.any(|text| !text.trim().is_empty()) => Some(Speaker::Assistant),
        "user" if content.as_str().into_iter().chain(texts).any(is_prompt) => Some(Speaker::User),
        "attachment" => {
            let queued = &record["attachment"];
            (queued["type"] == "queued_command"
                && queued["isMeta"] != true
                && queued["commandMode"] == "prompt"
                && queued["prompt"].as_str().is_some_and(is_prompt))
            .then_some(Speaker::User)
        }
        _ => None,
    }
}

fn ignored(record: &Value) -> bool {
    ["isSidechain", "isMeta", "isCompactSummary", "isSynthetic"]
        .iter()
        .any(|name| record[*name] == true)
}

/// The items of one transcript record, none when it is left out.
fn parse_record(
    state: &mut ChatParseState,
    record: &Value,
    offset: u64,
) -> Result<Vec<ChatItem>, Unsupported> {
    // Subagent traffic and text the CLI wrote itself are not the conversation.
    if ignored(record) {
        return Ok(Vec::new());
    }
    let uuid = record["uuid"].as_str();
    match record["type"].as_str() {
        Some("assistant") => assistant(state, &record["message"], uuid, offset),
        Some("user") => {
            let content = &record["message"]["content"];
            let mut items = Vec::new();
            if let Some(blocks) = content.as_array()
                && blocks.iter().any(|block| block["type"] == "tool_result")
            {
                items = claude_results(state, content, offset);
            }
            items.extend(prompt(state, content, uuid, offset)?);
            Ok(items)
        }
        // A message typed while the agent works is recorded only here.
        Some("attachment") => {
            let queued = &record["attachment"];
            if queued["type"] != "queued_command" || queued["isMeta"] == true {
                return Ok(Vec::new());
            }
            match queued["commandMode"].as_str() {
                Some("task-notification") => Ok(Vec::new()),
                Some("prompt") => prompt(state, &queued["prompt"], uuid, offset),
                Some("bash") => Err(Unsupported::ShellCommand),
                _ => Err(Unsupported::UnknownContent),
            }
        }
        Some("system") => {
            let known = record["subtype"]
                .as_str()
                .is_some_and(|subtype| NOTICES.contains(&subtype));
            let silent = record["content"].as_str().is_none_or(str::is_empty);
            if known || silent {
                Ok(Vec::new())
            } else {
                Err(Unsupported::UnknownRecord)
            }
        }
        Some(kind) if BOOKKEEPING.contains(&kind) => Ok(Vec::new()),
        _ => Err(Unsupported::UnknownRecord),
    }
}

fn assistant(
    state: &mut ChatParseState,
    message: &Value,
    uuid: Option<&str>,
    offset: u64,
) -> Result<Vec<ChatItem>, Unsupported> {
    let content = &message["content"];
    // What the record holds for the eye, read apart from the items made of it.
    let mut source = Vec::new();
    for block in content.as_array().ok_or(Unsupported::Malformed)? {
        let needed = |value: &Value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or(Unsupported::Malformed)
        };
        match block["type"].as_str() {
            Some("text") => {
                let text = normalized(&needed(&block["text"])?);
                if !text.is_empty() {
                    source.push(text);
                }
            }
            Some("tool_use") => match block["name"].as_str() {
                Some("AskUserQuestion" | "ExitPlanMode") => return Err(Unsupported::Interactive),
                Some("Bash") => source.push(needed(&block["input"]["command"])?),
                Some("Write" | "Edit" | "MultiEdit" | "NotebookEdit") => {
                    let input = &block["input"];
                    let path = input.get("file_path").unwrap_or(&input["notebook_path"]);
                    source.push(needed(path)?);
                }
                // Other tool calls are activity the chat does not draw.
                _ => {}
            },
            Some(
                "thinking" | "redacted_thinking" | "server_tool_use" | "web_search_tool_result",
            ) => {}
            _ => return Err(Unsupported::UnknownContent),
        }
    }
    // Equal texts in two records are two messages, not a repeat.
    state.end_turn();
    // One message is written as several records with the same message
    // id, so blocks are named after the record.
    let mut items = claude_blocks(state, uuid, content, offset);
    check(&source, &items)?;
    if message["stop_reason"] == "end_turn" {
        for item in &mut items {
            if let ChatKind::AgentMessage { final_, .. } = &mut item.kind {
                *final_ = true;
            }
        }
    }
    items.extend(usage(state, message, offset));
    Ok(items)
}

/// The text with the only differences the chat may have from its source: line ends, blank
/// lines before it and white space after it.
fn normalized(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let mut rest = text.trim_end();
    while let Some((line, after)) = rest.split_once('\n')
        && line.trim().is_empty()
    {
        rest = after;
    }
    rest.to_owned()
}

/// Refuses items that would not draw exactly the texts, commands and paths of `source`, in
/// order. An item that repeats an id replaces the earlier one, as in the view.
fn check(source: &[String], items: &[ChatItem]) -> Result<(), Unsupported> {
    let mut drawn: Vec<(Option<&str>, String)> = Vec::new();
    for item in items {
        let text = match &item.kind {
            ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => {
                normalized(text)
            }
            ChatKind::Command { command, .. } => command.clone(),
            ChatKind::FileChange { path, .. } => path.clone(),
            ChatKind::Thinking | ChatKind::Usage { .. } => continue,
        };
        let id = item.event_id.as_deref();
        match drawn.iter_mut().find(|(other, _)| *other == id) {
            Some(entry) => entry.1 = text,
            None => drawn.push((id, text)),
        }
    }
    if drawn.iter().map(|(_, text)| text).eq(source) {
        Ok(())
    } else {
        Err(Unsupported::Mismatch)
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

/// The message the user typed, if this user content holds one.
fn prompt(
    state: &ChatParseState,
    content: &Value,
    uuid: Option<&str>,
    offset: u64,
) -> Result<Vec<ChatItem>, Unsupported> {
    let mut raw = Vec::new();
    let mut image = false;
    match content {
        Value::String(text) => raw.push(text.as_str()),
        Value::Array(blocks) => {
            for block in blocks {
                match block["type"].as_str() {
                    Some("text") => raw.push(block["text"].as_str().ok_or(Unsupported::Malformed)?),
                    Some("tool_result") => {}
                    Some("image") => image = true,
                    Some("document") => return Err(Unsupported::Attachment),
                    _ => return Err(Unsupported::UnknownContent),
                }
            }
        }
        _ => return Err(Unsupported::Malformed),
    }
    let mut source = Vec::new();
    let mut texts = Vec::new();
    for text in raw {
        if let Some(shown) = typed(text)? {
            // A slash command is recorded in tags and drawn as it was typed.
            source.push(if is_command(text.trim()) {
                shown.clone()
            } else {
                normalized(text)
            });
            texts.push(shown);
        }
    }
    // The terminal draws an image as this placeholder.
    if image && !texts.iter().any(|text| text.contains("[Image")) {
        return Err(Unsupported::Attachment);
    }
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let id = uuid.map_or_else(|| format!("prompt-{offset}"), str::to_owned);
    let text = texts.join("\n");
    let items = vec![state.item(offset, Some(id), ChatKind::LeaderMessage { text })];
    check(&[normalized(&source.join("\n"))], &items)?;
    Ok(items)
}

fn is_command(text: &str) -> bool {
    text.starts_with("<command-name>") || text.starts_with("<command-message>")
}

/// The trimmed text between `<name>` and `</name>`.
fn tagged<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{name}>"))?;
    Some(rest.split_once(&format!("</{name}>"))?.0.trim())
}

/// Drops the text the CLI records as the user's, and shows a slash command the
/// way it was typed.
fn typed(text: &str) -> Result<Option<String>, Unsupported> {
    let whole = normalized(text);
    let text = text.trim();
    if is_command(text) {
        let command = tagged(text, "command-name").ok_or(Unsupported::Malformed)?;
        let args = tagged(text, "command-args").unwrap_or_default();
        return Ok(Some(format!("{command} {args}").trim_end().to_owned()));
    }
    if text.starts_with("<bash-input>") {
        return Err(Unsupported::ShellCommand);
    }
    // Words after a reminder would be lost with it.
    if text.starts_with("<system-reminder>") && !text.ends_with("</system-reminder>") {
        return Err(Unsupported::Mismatch);
    }
    Ok(is_prompt(text).then_some(whole))
}

fn is_prompt(text: &str) -> bool {
    let text = text.trim();
    let generated = [
        "<local-command-",
        "<task-notification>",
        "<system-reminder>",
        "<bash-",
        "[Request interrupted",
    ];
    !text.is_empty() && !generated.iter().any(|start| text.starts_with(start))
}

#[cfg(test)]
mod tests;
