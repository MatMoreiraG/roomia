//! Turns a job's saved stream log into an ordered list of chat items.
//! The parser works one complete line at a time and keeps state in [`ChatParseState`], so a caller can feed bytes
//! appended later. Only recognized fields are read. Reasoning text is never kept (a thinking block becomes a bare
//! marker). Non-JSON lines or those carrying nothing recognized are skipped.
//! Items describing the same event share an `event_id`; a caller replaces the earlier item with the later one, so a
//! pending command becomes finished and a repeated final answer is not shown twice.

use std::collections::HashMap;

use serde_json::Value;

use crate::expected_shell::within;
use crate::view::PromptPartView;

#[cfg(test)]
mod tests;
pub mod transcript;

/// Metadata for one job turn, in prompt order within each group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptProvenance {
    /// The caller's task and structured brief.
    pub caller: Vec<PromptPartView>,
    /// Context and instructions inserted before or after the caller's text.
    pub additions: Vec<PromptPartView>,
}

impl PromptProvenance {
    pub(crate) fn from_parts(parts: Vec<crate::jobs::PromptPart>) -> Self {
        // Job records can contain arbitrary strings. Only display labels the
        // prompt builder writes, never free text from an unfamiliar field.
        let (caller, additions) = parts
            .into_iter()
            .map(PromptPartView::from)
            .map(|mut part| {
                if !matches!(
                    part.name.as_str(),
                    "task"
                        | "brief_goal"
                        | "brief_decided"
                        | "brief_limits"
                        | "brief_where"
                        | "brief_done"
                        | "call_options"
                        | "worktree"
                        | "saved_work"
                        | "pending_work"
                        | "previous_session"
                        | "interruption"
                        | "vault_pointers"
                        | "vault_draft"
                        | "stored_facts"
                        | "automatic_gate"
                        | "role_instructions"
                        | "report"
                        | "capabilities"
                ) {
                    part.name = "unknown".into();
                }
                if !matches!(
                    part.author.as_str(),
                    "caller" | "room" | "roomia" | "job" | "vault"
                ) {
                    part.author = "unknown".into();
                }
                part
            })
            .partition(|part| part.author == "caller");
        Self { caller, additions }
    }
}

#[test]
fn chat_provenance_hides_unrecognized_record_strings() {
    let parts = PromptProvenance::from_parts(vec![crate::jobs::PromptPart {
        name: "private section text".into(),
        author: "private account".into(),
        start: 12,
        end: 3,
    }]);
    assert!(parts.caller.is_empty());
    assert_eq!(
        parts.additions,
        [PromptPartView {
            name: "unknown".into(),
            author: "unknown".into(),
            bytes: 0,
        }]
    );
}

/// One entry of the chat view of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatItem {
    /// The job whose log the item came from.
    pub job_id: String,
    /// Byte offset of the start of the log line that produced the item.
    pub offset: u64,
    /// Stable id used to update or deduplicate an item. `None` when the item
    /// has no identity of its own.
    pub event_id: Option<String>,
    /// What the item says.
    pub kind: ChatKind,
}

/// The content of a chat item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatKind {
    /// A message from the leader to the agent.
    LeaderMessage { text: String },
    /// A message from the agent. `final_` is true for the closing answer.
    AgentMessage { text: String, final_: bool },
    /// A shell command run by the agent.
    Command {
        command: String,
        status: CommandStatus,
        exit_code: Option<i32>,
        /// Outside the expected shell commands. Set by [`mark_deviations`].
        deviation: bool,
    },
    /// A file the agent changed.
    FileChange {
        path: String,
        op: FileOp,
        additions: Option<u64>,
        deletions: Option<u64>,
    },
    /// The agent was thinking. Marker only, the reasoning text is dropped.
    Thinking,
    /// Token counts of a call.
    Usage {
        input: Option<u64>,
        cached: Option<u64>,
        output: Option<u64>,
    },
}

/// How far a command has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStatus {
    /// The provider asked to run it; nothing else seen yet.
    Requested,
    /// The provider reported that execution started.
    Running,
    /// Finished successfully.
    Completed,
    /// Finished with an error or a non-zero exit code.
    Failed,
    /// The permission system refused it explicitly.
    Denied,
    /// Requested, but the log ends without a trustworthy outcome.
    Unknown,
}

/// What happened to a changed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOp {
    /// The file was created.
    Add,
    /// The file was edited.
    Modify,
    /// The file was removed.
    Delete,
}

/// The agent families whose log formats are understood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatFamily {
    Claude,
    Codex,
    Agy,
    Copilot,
    Cursor,
    Devin,
    /// OpenCode, and the local adapter that delegates to it.
    OpenCode,
}

/// Finds the log format family from an adapter name, ignoring case.
/// Returns `None` for names that are not recognized.
pub fn detect_family(adapter: &str) -> Option<ChatFamily> {
    let name = adapter.trim().to_ascii_lowercase();
    let has = |part: &str| name.contains(part);
    if has("claude") {
        Some(ChatFamily::Claude)
    } else if has("codex") {
        Some(ChatFamily::Codex)
    } else if has("agy") {
        Some(ChatFamily::Agy)
    } else if has("copilot") {
        Some(ChatFamily::Copilot)
    } else if has("cursor") {
        Some(ChatFamily::Cursor)
    } else if has("devin") {
        Some(ChatFamily::Devin)
    } else if has("opencode") || has("local") {
        Some(ChatFamily::OpenCode)
    } else {
        None
    }
}

/// A command that has been requested or started and has no outcome yet.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenCommand {
    command: String,
    offset: u64,
}

/// State kept between lines of one job log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatParseState {
    job_id: String,
    /// Last agent text of the current turn: event id, offset and text.
    last_text: Option<(String, u64, String)>,
    /// Commands started but not finished, by tool call id.
    open_commands: HashMap<String, OpenCommand>,
    /// Plain text collected so far for adapters that print no JSON.
    plain: String,
    /// Offset of the first plain line.
    plain_offset: u64,
    /// Number of generated ids, used to keep them unique.
    counter: u64,
}

impl ChatParseState {
    /// Starts a fresh state for the log of `job_id`.
    pub fn new(job_id: impl Into<String>) -> Self {
        Self {
            job_id: job_id.into(),
            ..Self::default()
        }
    }

    fn item(&self, offset: u64, event_id: Option<String>, kind: ChatKind) -> ChatItem {
        ChatItem {
            job_id: self.job_id.clone(),
            offset,
            event_id,
            kind,
        }
    }

    fn next_id(&mut self, prefix: &str, offset: u64) -> String {
        self.counter += 1;
        format!("{prefix}-{offset}-{}", self.counter)
    }

    /// Remembers agent text and returns its item. When the same text was
    /// already shown in this turn, the earlier item is returned again (same id
    /// and offset) so it replaces itself, marked final when `final_`.
    fn agent_text(
        &mut self,
        offset: u64,
        id: Option<String>,
        text: &str,
        final_: bool,
    ) -> Option<ChatItem> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let message = |final_| ChatKind::AgentMessage {
            text: text.to_owned(),
            final_,
        };
        if let Some((last_id, last_offset, last)) = &self.last_text
            && last == text
        {
            return Some(self.item(*last_offset, Some(last_id.clone()), message(final_)));
        }
        let id = id.unwrap_or_else(|| self.next_id("text", offset));
        self.last_text = Some((id.clone(), offset, text.to_owned()));
        Some(self.item(offset, Some(id), message(final_)))
    }

    fn end_turn(&mut self) {
        // Open commands survive the turn: only `finish` or an outcome closes them.
        self.last_text = None;
    }

    fn command_item(
        &self,
        offset: u64,
        id: Option<String>,
        command: &str,
        status: CommandStatus,
        exit_code: Option<i32>,
    ) -> ChatItem {
        self.item(
            offset,
            id,
            ChatKind::Command {
                command: command.to_owned(),
                status,
                exit_code,
                deviation: false,
            },
        )
    }
}

/// Parses one complete log line of `adapter` and returns the chat items it
/// carries. `offset` is the byte offset of the start of the line. Unknown
/// adapters and unrecognized or malformed lines give no items.
pub fn parse_line(
    adapter: &str,
    state: &mut ChatParseState,
    line: &str,
    offset: u64,
) -> Vec<ChatItem> {
    let Some(family) = detect_family(adapter) else {
        return Vec::new();
    };
    let line = line.trim();
    if line.is_empty() {
        return Vec::new();
    }
    if family == ChatFamily::Devin {
        return plain_text(state, line, offset);
    }
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    if !event.is_object() {
        return Vec::new();
    }
    match family {
        ChatFamily::Claude => claude(state, &event, offset),
        ChatFamily::Codex => codex(state, &event, offset),
        ChatFamily::Agy => agy(state, &event, offset),
        ChatFamily::Copilot => copilot(state, &event, offset),
        ChatFamily::Cursor => cursor(state, &event, offset),
        ChatFamily::OpenCode => opencode(state, &event, offset),
        ChatFamily::Devin => Vec::new(),
    }
}

/// Call once when the log has ended. Every command still without an outcome
/// is returned again, under its event id, as [`CommandStatus::Unknown`].
pub fn finish(state: &mut ChatParseState) -> Vec<ChatItem> {
    let mut open: Vec<_> = std::mem::take(&mut state.open_commands)
        .into_iter()
        .collect();
    open.sort_by(|a, b| (a.1.offset, &a.0).cmp(&(b.1.offset, &b.0)));
    open.into_iter()
        .map(|(id, open)| {
            state.command_item(
                open.offset,
                Some(id),
                &open.command,
                CommandStatus::Unknown,
                None,
            )
        })
        .collect()
}

/// Sets `deviation` on every command that is not within `expected`, using the
/// same rule as the final classification. Other items are left alone, so a log
/// without commands never deviates.
pub fn mark_deviations(items: &mut [ChatItem], expected: &[String]) {
    for item in items {
        if let ChatKind::Command {
            command, deviation, ..
        } = &mut item.kind
        {
            *deviation = !within(expected, command);
        }
    }
}

/// Plain stdout is one message. Each new line replaces the earlier item with
/// the longer text, under the same id.
fn plain_text(state: &mut ChatParseState, line: &str, offset: u64) -> Vec<ChatItem> {
    if state.plain.is_empty() {
        state.plain_offset = offset;
    } else {
        state.plain.push('\n');
    }
    state.plain.push_str(line);
    vec![state.item(
        state.plain_offset,
        Some("plain-text".to_owned()),
        ChatKind::AgentMessage {
            text: state.plain.clone(),
            final_: true,
        },
    )]
}

fn count(value: &Value, key: &str) -> Option<u64> {
    value[key].as_u64()
}

/// Adds the counts that are present. `None` when none of them is.
fn sum(parts: &[Option<u64>]) -> Option<u64> {
    parts.iter().flatten().copied().reduce(u64::saturating_add)
}

fn usage_item(state: &ChatParseState, offset: u64, counts: [Option<u64>; 3]) -> Option<ChatItem> {
    let [input, cached, output] = counts;
    counts.iter().any(Option::is_some).then(|| {
        state.item(
            offset,
            Some("usage".to_owned()),
            ChatKind::Usage {
                input,
                cached,
                output,
            },
        )
    })
}

fn file_op_from(kind: &str) -> FileOp {
    match kind {
        "add" | "added" | "create" | "created" => FileOp::Add,
        "delete" | "deleted" | "remove" | "removed" => FileOp::Delete,
        _ => FileOp::Modify,
    }
}

fn claude(state: &mut ChatParseState, event: &Value, offset: u64) -> Vec<ChatItem> {
    let mut items = Vec::new();
    match event["type"].as_str() {
        Some("assistant") => {
            let message = &event["message"];
            items = claude_blocks(state, message["id"].as_str(), &message["content"], offset);
        }
        // A tool result closes a command that was started above.
        Some("user") => items = claude_results(state, &event["message"]["content"], offset),
        Some("result") => {
            if event["is_error"].as_bool() != Some(true)
                && let Some(text) = event["result"].as_str()
            {
                items.extend(state.agent_text(offset, Some("result".to_owned()), text, true));
            }
            for denial in event["permission_denials"].as_array().into_iter().flatten() {
                items.extend(claude_denial(state, denial, offset));
            }
            let usage = &event["usage"];
            if usage.is_object() {
                let cached = count(usage, "cache_read_input_tokens");
                let input = sum(&[
                    count(usage, "input_tokens"),
                    count(usage, "cache_creation_input_tokens"),
                    cached,
                ]);
                items.extend(usage_item(
                    state,
                    offset,
                    [input, cached, count(usage, "output_tokens")],
                ));
            }
            state.end_turn();
        }
        _ => {}
    }
    items
}

/// The content blocks of an assistant message. `message_id` plus the block's
/// index names each text and thinking block.
fn claude_blocks(
    state: &mut ChatParseState,
    message_id: Option<&str>,
    content: &Value,
    offset: u64,
) -> Vec<ChatItem> {
    let mut items = Vec::new();
    for (index, block) in content.as_array().into_iter().flatten().enumerate() {
        let block_id = |kind: &str| match message_id {
            Some(id) => format!("{id}:{index}"),
            None => format!("{kind}-{offset}-{index}"),
        };
        match block["type"].as_str() {
            // Thinking arrives empty and is never read.
            Some("thinking" | "redacted_thinking") => {
                items.push(state.item(offset, Some(block_id("thinking")), ChatKind::Thinking));
            }
            Some("text") => {
                let text = block["text"].as_str().unwrap_or_default();
                items.extend(state.agent_text(offset, Some(block_id("text")), text, false));
            }
            Some("tool_use") => {
                let id = block["id"]
                    .as_str()
                    .map_or_else(|| block_id("tool"), str::to_owned);
                let input = &block["input"];
                match block["name"].as_str() {
                    Some("Bash") => {
                        if let Some(command) = input["command"].as_str() {
                            state.open_commands.insert(
                                id.clone(),
                                OpenCommand {
                                    command: command.to_owned(),
                                    offset,
                                },
                            );
                            items.push(state.command_item(
                                offset,
                                Some(id),
                                command,
                                CommandStatus::Requested,
                                None,
                            ));
                        }
                    }
                    Some(name @ ("Write" | "Edit" | "MultiEdit" | "NotebookEdit")) => {
                        let path = input["file_path"]
                            .as_str()
                            .or_else(|| input["notebook_path"].as_str());
                        if let Some(path) = path {
                            let op = if name == "Write" {
                                FileOp::Add
                            } else {
                                FileOp::Modify
                            };
                            items.push(state.item(
                                offset,
                                Some(id),
                                ChatKind::FileChange {
                                    path: path.to_owned(),
                                    op,
                                    additions: None,
                                    deletions: None,
                                },
                            ));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    items
}

/// The tool results of a user message, as outcomes of open commands.
fn claude_results(state: &mut ChatParseState, content: &Value, offset: u64) -> Vec<ChatItem> {
    let mut items = Vec::new();
    for block in content.as_array().into_iter().flatten() {
        let Some(id) = block["tool_use_id"].as_str() else {
            continue;
        };
        if block["type"] != "tool_result" {
            continue;
        }
        if let Some(open) = state.open_commands.remove(id) {
            let failed = block["is_error"].as_bool() == Some(true);
            let status = if failed {
                CommandStatus::Failed
            } else {
                CommandStatus::Completed
            };
            items.push(state.command_item(
                offset,
                Some(id.to_owned()),
                &open.command,
                status,
                None,
            ));
        }
    }
    items
}

/// One entry of `permission_denials`. A denial of a known request marks that
/// command Denied (same id and offset); any other denial that names a command
/// or tool becomes a Denied command of its own.
fn claude_denial(state: &mut ChatParseState, denial: &Value, offset: u64) -> Option<ChatItem> {
    let id = denial["tool_use_id"].as_str();
    if let Some(id) = id
        && let Some(open) = state.open_commands.remove(id)
    {
        return Some(state.command_item(
            open.offset,
            Some(id.to_owned()),
            &open.command,
            CommandStatus::Denied,
            None,
        ));
    }
    let name = denial["tool_name"].as_str();
    let command = denial["tool_input"]["command"]
        .as_str()
        .filter(|_| name.is_none() || name == Some("Bash"))
        .or(name)?;
    let event_id = match id {
        Some(id) => id.to_owned(),
        None => state.next_id("denied", offset),
    };
    Some(state.command_item(offset, Some(event_id), command, CommandStatus::Denied, None))
}

fn codex(state: &mut ChatParseState, event: &Value, offset: u64) -> Vec<ChatItem> {
    let item = &event["item"];
    let id = item["id"].as_str().map(str::to_owned);
    match event["type"].as_str() {
        Some(kind @ ("item.started" | "item.completed")) => {
            let done = kind == "item.completed";
            match item["type"].as_str() {
                Some("command_execution") => {
                    let Some(command) = item["command"].as_str() else {
                        return Vec::new();
                    };
                    let exit_code = item["exit_code"]
                        .as_i64()
                        .and_then(|code| i32::try_from(code).ok());
                    let status = if !done {
                        CommandStatus::Running
                    } else if exit_code.is_some_and(|code| code != 0) || item["status"] == "failed"
                    {
                        CommandStatus::Failed
                    } else {
                        CommandStatus::Completed
                    };
                    if let Some(id) = &id {
                        if done {
                            state.open_commands.remove(id);
                        } else {
                            state.open_commands.insert(
                                id.clone(),
                                OpenCommand {
                                    command: command.to_owned(),
                                    offset,
                                },
                            );
                        }
                    }
                    vec![state.command_item(offset, id, command, status, exit_code)]
                }
                Some("agent_message") if done => item["text"]
                    .as_str()
                    .and_then(|text| state.agent_text(offset, id, text, false))
                    .into_iter()
                    .collect(),
                Some("reasoning") => vec![state.item(
                    offset,
                    id.or_else(|| Some(format!("thinking-{offset}"))),
                    ChatKind::Thinking,
                )],
                Some("file_change") if done => item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|change| {
                        let path = change["path"].as_str()?;
                        let op = file_op_from(change["kind"].as_str().unwrap_or_default());
                        Some(state.item(
                            offset,
                            id.as_ref().map(|id| format!("{id}:{path}")),
                            ChatKind::FileChange {
                                path: path.to_owned(),
                                op,
                                additions: None,
                                deletions: None,
                            },
                        ))
                    })
                    .collect(),
                _ => Vec::new(),
            }
        }
        Some("turn.completed") => {
            let mut items = Vec::new();
            // The last message of a Codex turn is its answer.
            if let Some((id, at, text)) = state.last_text.clone() {
                items.push(state.item(at, Some(id), ChatKind::AgentMessage { text, final_: true }));
            }
            let usage = &event["usage"];
            if usage.is_object() {
                items.extend(usage_item(
                    state,
                    offset,
                    [
                        count(usage, "input_tokens"),
                        count(usage, "cached_input_tokens"),
                        count(usage, "output_tokens"),
                    ],
                ));
            }
            state.end_turn();
            items
        }
        _ => Vec::new(),
    }
}

fn agy(state: &mut ChatParseState, event: &Value, offset: u64) -> Vec<ChatItem> {
    // The final reply is nested under `result`, or it is the bare object.
    let response = if event["event"] == "result" {
        &event["result"]
    } else if event["event"].is_null() && event["conversation_id"].is_string() {
        event
    } else {
        return Vec::new();
    };
    let ok = (response["error"].is_null() || response["error"] == "")
        && response["status"]
            .as_str()
            .is_none_or(|status| status.eq_ignore_ascii_case("SUCCESS"));
    let mut items = Vec::new();
    if ok && let Some(text) = response["response"].as_str() {
        items.extend(state.agent_text(offset, Some("result".to_owned()), text, true));
    }
    let usage = &response["usage"];
    if usage.is_object() {
        items.extend(usage_item(
            state,
            offset,
            [
                count(usage, "input_tokens"),
                count(usage, "cache_read_tokens"),
                count(usage, "output_tokens"),
            ],
        ));
    }
    items
}

fn copilot(state: &mut ChatParseState, event: &Value, offset: u64) -> Vec<ChatItem> {
    if event["type"] != "assistant.message" {
        return Vec::new();
    }
    let data = &event["data"];
    let has_tools = data["toolRequests"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let final_ = data["phase"] == "final_answer";
    let id = data["messageId"].as_str().map(str::to_owned);
    match data["content"].as_str() {
        Some(text) if final_ || !has_tools => state
            .agent_text(offset, id, text, final_)
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

fn cursor(state: &mut ChatParseState, event: &Value, offset: u64) -> Vec<ChatItem> {
    if event["type"] != "result" {
        return Vec::new();
    }
    let failed = event["is_error"].as_bool() == Some(true)
        || event["subtype"]
            .as_str()
            .is_some_and(|kind| kind != "success");
    let mut items = Vec::new();
    if !failed && let Some(text) = event["result"].as_str() {
        items.extend(state.agent_text(offset, Some("result".to_owned()), text, true));
    }
    let usage = &event["usage"];
    if usage.is_object() {
        let cached = count(usage, "cacheReadTokens");
        let input = sum(&[
            count(usage, "inputTokens"),
            count(usage, "cacheWriteTokens"),
            cached,
        ]);
        items.extend(usage_item(
            state,
            offset,
            [input, cached, count(usage, "outputTokens")],
        ));
    }
    items
}

fn opencode(state: &mut ChatParseState, event: &Value, offset: u64) -> Vec<ChatItem> {
    match event["type"].as_str() {
        Some("text") => {
            let id = event["part"]["id"].as_str().map(str::to_owned);
            event["part"]["text"]
                .as_str()
                .and_then(|text| state.agent_text(offset, id, text, false))
                .into_iter()
                .collect()
        }
        Some("step_finish") => {
            let tokens = &event["part"]["tokens"];
            let cached = tokens["cache"]["read"].as_u64();
            let input = tokens["input"]
                .as_u64()
                .and_then(|input| sum(&[Some(input), cached, tokens["cache"]["write"].as_u64()]));
            let output = sum(&[count(tokens, "output"), count(tokens, "reasoning")]);
            usage_item(state, offset, [input, cached, output])
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}
