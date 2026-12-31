//! Incremental reader of one job log for the chair chat. It remembers the file identity, the
//! byte offset, the bytes of an unfinished line and the parser state, so each call parses only
//! what was appended. Plain blocking code for background threads: no UI types.

use std::{
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use roomia_core::chat::{
    ChatFamily, ChatItem, ChatKind, ChatParseState, detect_family, parse_line,
};
use roomia_platform::fs::{FileKey, handle_key, open_nofollow};
use serde_json::Value;

/// Bytes read from the end of the log on the first read.
pub const INITIAL_TAIL_BYTES: u64 = 512 * 1024;
/// Bytes read from the end of the log by a chair tile preview.
pub const PREVIEW_TAIL_BYTES: u64 = 32 * 1024;
/// Most bytes read by one later call.
pub const MAX_READ_BYTES: u64 = 128 * 1024;
/// A record longer than this is dropped.
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;
/// Most items kept by [`retain_items`].
pub const MAX_ITEMS: usize = 500;
/// Most text bytes kept by [`retain_items`].
pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// What one [`ChatTail::read_new`] call found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReadOutcome {
    /// Items parsed from the newly read records, in log order.
    pub items: Vec<ChatItem>,
    /// The file was replaced or shrank: the caller drops what it kept; `items` start over.
    pub reset: bool,
    /// Log content before `items` was skipped: older lines at the first read, or a record
    /// over [`MAX_RECORD_BYTES`] dropped during this call.
    pub gap_before: bool,
}

/// Where a line stands to the turns around it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnEdge {
    /// A turn starts with this line.
    Starts,
    /// A turn ends with this line.
    Ends,
}

/// Whether a turn starts or ends at `line`. It depends on the line alone, so reading a log
/// forwards or page by page backwards counts the same edges.
fn turn_edge(family: Option<ChatFamily>, line: &str) -> Option<TurnEdge> {
    let family = family?;
    let marks: &[&str] = match family {
        ChatFamily::Codex => &["thread.started", "turn.completed", "turn.failed"],
        ChatFamily::Claude | ChatFamily::Cursor => &["\"result\""],
        ChatFamily::Agy => &["\"result\"", "conversation_id"],
        ChatFamily::Copilot | ChatFamily::OpenCode | ChatFamily::Devin => return None,
    };
    // Only a line that can hold such an event is parsed a second time.
    if !marks.iter().any(|mark| line.contains(*mark)) {
        return None;
    }
    let event: Value = serde_json::from_str(line.trim()).ok()?;
    match (family, event["type"].as_str()) {
        (ChatFamily::Codex, Some("thread.started")) => Some(TurnEdge::Starts),
        (ChatFamily::Codex, Some("turn.completed" | "turn.failed"))
        | (ChatFamily::Claude | ChatFamily::Cursor, Some("result")) => Some(TurnEdge::Ends),
        (ChatFamily::Agy, _)
            if event["event"] == "result"
                || (event["event"].is_null() && event["conversation_id"].is_string()) =>
        {
            Some(TurnEdge::Ends)
        }
        _ => None,
    }
}

/// Parses the lines of one job log. Each turn of a conversation and each send-back goes on in
/// the same log, where the provider starts its event ids over, so an id carries its turn:
/// `@{turn}:{id}`. Turns count from where the reading began, which is turn 0 and keeps its ids
/// as they are; what comes before it is negative.
struct LogParser {
    adapter: String,
    family: Option<ChatFamily>,
    job_id: String,
    parse: ChatParseState,
    turn: i64,
}

impl LogParser {
    fn new(adapter: &str, job_id: &str, turn: i64) -> Self {
        Self {
            adapter: adapter.to_owned(),
            family: detect_family(adapter),
            job_id: job_id.to_owned(),
            parse: ChatParseState::new(job_id),
            turn,
        }
    }

    fn next_turn(&mut self) {
        self.turn += 1;
        // An answer that repeats the one of the turn before is still a new message.
        self.parse = ChatParseState::new(self.job_id.as_str());
    }

    fn line(&mut self, line: &str, offset: u64) -> Vec<ChatItem> {
        let edge = turn_edge(self.family, line);
        if edge == Some(TurnEdge::Starts) {
            self.next_turn();
        }
        let mut items = parse_line(&self.adapter, &mut self.parse, line, offset);
        if self.turn != 0 {
            for id in items.iter_mut().filter_map(|item| item.event_id.as_mut()) {
                *id = format!("@{}:{id}", self.turn);
            }
        }
        if edge == Some(TurnEdge::Ends) {
            self.next_turn();
        }
        items
    }
}

/// The turn an event id of a job log carries.
pub fn turn_of(event_id: &str) -> i64 {
    event_id
        .strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(turn, _)| turn.parse().ok())
        .unwrap_or(0)
}

/// Parses the whole lines `bytes`, which start at offset `start` of the log of `job_id` and are
/// followed by turn `next`. Returns their items and the turn the page starts in.
pub fn parse_page(
    adapter: &str,
    job_id: &str,
    bytes: &[u8],
    start: u64,
    next: i64,
) -> (Vec<ChatItem>, i64) {
    let lines: Vec<_> = bytes
        .split_inclusive(|&byte| byte == b'\n')
        .map(|line| (line.len() as u64, String::from_utf8_lossy(line)))
        .collect();
    let family = detect_family(adapter);
    let edges = lines
        .iter()
        .filter(|(_, line)| turn_edge(family, line).is_some())
        .count();
    let first = next - edges as i64;
    let mut parser = LogParser::new(adapter, job_id, first);
    let mut items = Vec::new();
    let mut offset = start;
    for (len, line) in &lines {
        items.extend(parser.line(line, offset));
        offset += len;
    }
    (items, first)
}

/// Reader state for one job log.
pub struct ChatTail {
    tail_bytes: u64,
    started: bool,
    key: Option<FileKey>,
    /// Offset of the first byte not read yet.
    offset: u64,
    /// Bytes of the unfinished last line; they start at `offset - pending.len()`.
    pending: Vec<u8>,
    /// Inside an oversized record: drop bytes up to the next newline.
    discarding: bool,
    parser: LogParser,
}

impl ChatTail {
    /// A reader for the full chat (initial tail of 512 KiB).
    pub fn new(adapter: &str, job_id: &str) -> Self {
        Self::with_tail(adapter, job_id, INITIAL_TAIL_BYTES)
    }

    /// A reader for a chair tile (initial tail of 32 KiB).
    pub fn preview(adapter: &str, job_id: &str) -> Self {
        Self::with_tail(adapter, job_id, PREVIEW_TAIL_BYTES)
    }

    fn with_tail(adapter: &str, job_id: &str, tail_bytes: u64) -> Self {
        Self {
            tail_bytes,
            started: false,
            key: None,
            offset: 0,
            pending: Vec::new(),
            discarding: false,
            parser: LogParser::new(adapter, job_id, 0),
        }
    }

    /// Offset of the first byte not read yet. A read that gives no items but moves it was inside
    /// a long record, not at the end of the log.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    fn clear(&mut self) {
        self.started = false;
        self.key = None;
        self.offset = 0;
        self.pending.clear();
        self.discarding = false;
        self.parser = LogParser::new(&self.parser.adapter, &self.parser.job_id, 0);
    }

    /// Reads what was appended since the last call. A missing or unreadable file gives an empty
    /// outcome; the next call tries again.
    pub fn read_new(&mut self, path: &Path) -> ReadOutcome {
        let mut out = ReadOutcome::default();
        let Ok(mut file) = open_nofollow(path, OpenOptions::new().read(true)) else {
            return out;
        };
        let (Ok(meta), Ok(key)) = (file.metadata(), handle_key(&file)) else {
            return out;
        };
        let len = meta.len();
        if self.started && (self.key != Some(key) || len < self.offset) {
            self.clear();
            out.reset = true;
        }
        let mut buf = Vec::new();
        if !self.started {
            let start = len.saturating_sub(self.tail_bytes);
            // Start one byte early to learn whether `start` begins on a line.
            let from = start.saturating_sub(1);
            if file.seek(SeekFrom::Start(from)).is_err()
                || (&mut file).take(len - from).read_to_end(&mut buf).is_err()
            {
                return out;
            }
            self.started = true;
            self.key = Some(key);
            self.offset = from + buf.len() as u64;
            if start > 0 {
                out.gap_before = true;
                let skip = match buf.iter().position(|&b| b == b'\n') {
                    Some(newline) => newline + 1,
                    None => {
                        self.discarding = true;
                        buf.len()
                    }
                };
                buf.drain(..skip);
            }
        } else {
            if len == self.offset {
                return out;
            }
            if file.seek(SeekFrom::Start(self.offset)).is_err()
                || (&mut file)
                    .take(MAX_READ_BYTES.min(len - self.offset))
                    .read_to_end(&mut buf)
                    .is_err()
            {
                return out;
            }
            self.offset += buf.len() as u64;
        }
        self.feed(&buf, &mut out);
        out
    }

    /// Splits `bytes` (which end at `self.offset`) into records and parses the complete ones.
    fn feed(&mut self, bytes: &[u8], out: &mut ReadOutcome) {
        let base = self.offset - bytes.len() as u64;
        let mut rest = bytes;
        while !rest.is_empty() {
            let at = bytes.len() - rest.len();
            let Some(newline) = rest.iter().position(|&b| b == b'\n') else {
                if self.discarding {
                    return;
                }
                if self.pending.len() + rest.len() > MAX_RECORD_BYTES {
                    self.pending.clear();
                    self.discarding = true;
                    out.gap_before = true;
                } else {
                    self.pending.extend_from_slice(rest);
                }
                return;
            };
            let (head, tail) = rest.split_at(newline);
            rest = &tail[1..];
            if self.discarding {
                self.discarding = false;
                continue;
            }
            if self.pending.len() + head.len() > MAX_RECORD_BYTES {
                self.pending.clear();
                out.gap_before = true;
                continue;
            }
            let line_start = base + at as u64 - self.pending.len() as u64;
            self.pending.extend_from_slice(head);
            self.emit_pending(line_start, out);
        }
    }

    fn emit_pending(&mut self, line_start: u64, out: &mut ReadOutcome) {
        let line = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        out.items.extend(self.parser.line(&line, line_start));
    }

    /// Parses the last line when it has no newline. Call it once the job is finished.
    pub fn drain(&mut self) -> Vec<ChatItem> {
        if self.discarding || self.pending.is_empty() {
            self.pending.clear();
            return Vec::new();
        }
        let line_start = self.offset - self.pending.len() as u64;
        let mut out = ReadOutcome::default();
        self.emit_pending(line_start, &mut out);
        out.items
    }
}

pub(in crate::state) fn text_bytes(item: &ChatItem) -> usize {
    match &item.kind {
        ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => text.len(),
        ChatKind::Command { command, .. } => command.len(),
        ChatKind::FileChange { path, .. } => path.len(),
        ChatKind::Thinking | ChatKind::Usage { .. } => 0,
    }
}

/// Adds `new` to `items`, replacing in place any item with the same `event_id`, then drops the
/// oldest items until at most [`MAX_ITEMS`] items and [`MAX_TEXT_BYTES`] bytes of text remain.
/// The newest item is always kept. For a leader transcript, also keep the latest prompt and
/// reply so a long run of activity cannot evict the conversation.
/// Returns the exclusive byte limit for recovering evicted records.
pub fn retain_items(items: &mut Vec<ChatItem>, new: Vec<ChatItem>) -> Option<u64> {
    merge_items(items, new);
    trim_items(items, true)
}

pub(in crate::state) fn merge_items(items: &mut Vec<ChatItem>, new: Vec<ChatItem>) {
    for item in new {
        let slot = item.event_id.as_ref().and_then(|id| {
            items
                .iter()
                .rposition(|old| old.event_id.as_ref() == Some(id))
        });
        match slot {
            Some(index) => items[index] = item,
            None => items.push(item),
        }
    }
}

pub(in crate::state) fn trim_items(items: &mut Vec<ChatItem>, keep_speakers: bool) -> Option<u64> {
    let mut total: usize = items.iter().map(text_bytes).sum();
    if items.len() <= MAX_ITEMS && total <= MAX_TEXT_BYTES {
        return None;
    }
    let mut prompt = None;
    let mut reply = None;
    if keep_speakers
        && items
            .last()
            .is_some_and(|item| item.job_id == super::super::leader_chat::LEADER_JOB)
    {
        prompt = items
            .iter()
            .rposition(|item| matches!(item.kind, ChatKind::LeaderMessage { .. }));
        reply = items
            .iter()
            .rposition(|item| matches!(item.kind, ChatKind::AgentMessage { .. }));
    }
    let mut before = None;
    let mut remaining = items.len();
    let mut index = 0;
    items.retain(|item| {
        let keep = (remaining <= MAX_ITEMS && total <= MAX_TEXT_BYTES)
            || remaining == 1
            || Some(index) == prompt
            || Some(index) == reply;
        index += 1;
        if !keep {
            remaining -= 1;
            total -= text_bytes(item);
            before = before.max(Some(item.offset.saturating_add(1)));
        }
        keep
    });
    before
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write};

    use roomia_core::chat::CommandStatus;
    use tempfile::tempdir;

    use super::*;

    fn line(i: usize) -> String {
        format!(
            r#"{{"type":"item.completed","item":{{"id":"a{i}","type":"agent_message","text":"msg {i}"}}}}"#
        ) + "\n"
    }

    fn text(item: &ChatItem) -> &str {
        match &item.kind {
            ChatKind::AgentMessage { text, .. } => text,
            other => panic!("not agent text: {other:?}"),
        }
    }

    fn append(path: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        file.write_all(bytes).unwrap();
    }

    #[test]
    fn utf8_character_split_across_reads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("job.log");
        let full = line(1).replace("msg 1", "caf\u{e9}");
        let bytes = full.as_bytes();
        let cut = full.find('\u{e9}').unwrap() + 1; // between the two bytes of é
        fs::write(&path, &bytes[..cut]).unwrap();
        let mut tail = ChatTail::new("codex", "j");
        assert!(tail.read_new(&path).items.is_empty());
        append(&path, &bytes[cut..]);
        let out = tail.read_new(&path);
        assert_eq!(out.items.len(), 1);
        assert_eq!(text(&out.items[0]), "caf\u{e9}");
        assert_eq!(out.items[0].offset, 0);
    }

    #[test]
    fn partial_line_completed_later_and_drain() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("job.log");
        let first = line(1);
        let second = line(2);
        fs::write(&path, format!("{first}{}", &second[..20])).unwrap();
        let mut tail = ChatTail::new("codex", "j");
        let out = tail.read_new(&path);
        assert_eq!(out.items.len(), 1);
        assert!(!out.gap_before && !out.reset);
        append(&path, &second.as_bytes()[20..]);
        let out = tail.read_new(&path);
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].offset, first.len() as u64);
        // An unterminated last line only appears through drain.
        append(&path, line(3).trim_end().as_bytes());
        assert!(tail.read_new(&path).items.is_empty());
        let drained = tail.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(text(&drained[0]), "msg 3");
        assert!(tail.drain().is_empty());
    }

    #[test]
    fn a_repeated_answer_of_a_later_turn_is_its_own_item() {
        let dir = tempdir().unwrap();
        let answers = [
            (
                "cursor",
                r#"{"type":"result","subtype":"success","result":"ok"}"#,
            ),
            (
                "agy",
                r#"{"event":"result","result":{"conversation_id":"c","response":"ok"}}"#,
            ),
        ];
        for (adapter, answer) in answers {
            let path = dir.path().join(adapter);
            let bytes = format!("{answer}\n{answer}\n");
            fs::write(&path, &bytes).unwrap();
            let live = ChatTail::new(adapter, "j").read_new(&path).items;
            assert_eq!(live.len(), 2, "{adapter}");
            assert_ne!(live[0].event_id, live[1].event_id, "{adapter}");
            assert_eq!(live[1].offset, answer.len() as u64 + 1, "{adapter}");
            // The page before the second answer names the first one as the live read does.
            let turn = turn_of(live[1].event_id.as_deref().unwrap());
            let page = &bytes.as_bytes()[..answer.len() + 1];
            let (items, start) = parse_page(adapter, "j", page, 0, turn);
            assert_eq!((items.as_slice(), start), (&live[..1], 0), "{adapter}");
        }
    }

    #[test]
    fn truncation_resets() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("job.log");
        fs::write(&path, line(1) + &line(2)).unwrap();
        let mut tail = ChatTail::new("codex", "j");
        assert_eq!(tail.read_new(&path).items.len(), 2);
        fs::write(&path, line(7)).unwrap();
        let out = tail.read_new(&path);
        assert!(out.reset);
        assert_eq!(out.items.len(), 1);
        assert_eq!(text(&out.items[0]), "msg 7");
    }

    #[test]
    fn replacement_resets() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("job.log");
        fs::write(&path, line(1)).unwrap();
        let mut tail = ChatTail::new("codex", "j");
        assert_eq!(tail.read_new(&path).items.len(), 1);
        let other = dir.path().join("new.log");
        fs::write(&other, line(1) + &line(2) + &line(3)).unwrap();
        fs::rename(&other, &path).unwrap();
        let out = tail.read_new(&path);
        assert!(out.reset);
        assert_eq!(out.items.len(), 3);
    }

    #[test]
    fn many_lines_in_batches_and_initial_tail() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("job.log");
        let mut tail = ChatTail::new("codex", "j");
        assert!(tail.read_new(&path).items.is_empty()); // missing file
        fs::write(&path, "").unwrap();
        assert!(tail.read_new(&path).items.is_empty());
        let all: String = (0..8000).map(line).collect();
        assert!(all.len() > 3 * MAX_READ_BYTES as usize);
        append(&path, all.as_bytes());
        let mut seen = Vec::new();
        let mut calls = 0;
        loop {
            let out = tail.read_new(&path);
            if out.items.is_empty() {
                break;
            }
            calls += 1;
            assert!(!out.reset);
            seen.extend(out.items);
        }
        assert!(calls > 3);
        assert_eq!(seen.len(), 8000);
        for (i, item) in seen.iter().enumerate() {
            assert_eq!(text(item), format!("msg {i}"));
        }

        // A fresh reader starts at the tail, on a whole line, and says it skipped.
        let mut fresh = ChatTail::new("codex", "j");
        let out = fresh.read_new(&path);
        assert!(out.gap_before);
        assert!(out.items.len() < 8000 && out.items.len() > 1000);
        assert_eq!(text(out.items.last().unwrap()), "msg 7999");
        assert_eq!(
            text(&out.items[0]),
            format!("msg {}", 8000 - out.items.len())
        );
        let mut preview = ChatTail::preview("codex", "j");
        let small = preview.read_new(&path);
        assert!(small.gap_before && small.items.len() < out.items.len());
        assert_eq!(text(small.items.last().unwrap()), "msg 7999");
    }

    #[test]
    fn oversized_record_is_dropped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("job.log");
        fs::write(&path, line(1)).unwrap();
        let mut tail = ChatTail::new("codex", "j");
        assert_eq!(tail.read_new(&path).items.len(), 1);
        let big = vec![b'x'; MAX_RECORD_BYTES + 10];
        append(&path, &big);
        let mut gap = false;
        for _ in 0..20 {
            let out = tail.read_new(&path);
            assert!(out.items.is_empty());
            gap |= out.gap_before;
        }
        assert!(gap);
        append(&path, b"\n");
        append(&path, line(2).as_bytes());
        let out = tail.read_new(&path);
        assert_eq!(out.items.len(), 1);
        assert_eq!(text(&out.items[0]), "msg 2");
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("none.log");
        let mut tail = ChatTail::new("codex", "j");
        assert_eq!(tail.read_new(&path), ReadOutcome::default());
        fs::write(&path, line(1)).unwrap();
        assert_eq!(tail.read_new(&path).items.len(), 1);
    }

    fn msg(id: &str, text: &str) -> ChatItem {
        ChatItem {
            job_id: "j".into(),
            offset: 0,
            event_id: Some(id.into()),
            kind: ChatKind::AgentMessage {
                text: text.into(),
                final_: false,
            },
        }
    }

    #[test]
    fn retention_caps_items_and_text() {
        let mut items = Vec::new();
        retain_items(
            &mut items,
            (0..600).map(|i| msg(&format!("i{i}"), "x")).collect(),
        );
        assert_eq!(items.len(), MAX_ITEMS);
        assert_eq!(items[0].event_id.as_deref(), Some("i100"));

        let mut items = Vec::new();
        let chunk = "y".repeat(512 * 1024);
        retain_items(
            &mut items,
            (0..6).map(|i| msg(&format!("t{i}"), &chunk)).collect(),
        );
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].event_id.as_deref(), Some("t2"));
    }

    #[test]
    fn update_in_place_by_event_id() {
        let command = |status| ChatItem {
            job_id: "j".into(),
            offset: 5,
            event_id: Some("c1".into()),
            kind: ChatKind::Command {
                command: "ls".into(),
                status,
                exit_code: None,
                deviation: false,
            },
        };
        let mut items = vec![msg("a", "one")];
        retain_items(&mut items, vec![command(CommandStatus::Requested)]);
        retain_items(&mut items, vec![msg("b", "two")]);
        retain_items(&mut items, vec![command(CommandStatus::Completed)]);
        assert_eq!(items.len(), 3);
        assert!(matches!(
            items[1].kind,
            ChatKind::Command {
                status: CommandStatus::Completed,
                ..
            }
        ));
    }
}
