//! Data behind the chat view of a leader pane: which view a pane shows, and the bounded reader
//! of the leader's own Claude Code transcript. Plain blocking code with no UI types.

use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use roomia_core::{
    chat::{
        ChatItem, ChatKind, ChatParseState,
        transcript::{RecordClass, Unsupported, classify_line, read_transcript},
    },
    settings::LeaderViewMode,
};

use roomia_platform::fs::open_nofollow;

use super::job_read::{ReadOutcome, retain_items};

/// The only program whose transcript the chat view reads.
pub const CHAT_PROGRAM: &str = "claude";
/// Start with this much recent history, extending backwards if a speaker is missing.
pub const INITIAL_BYTES: u64 = 4 * 1024 * 1024;
/// Most bytes kept of one message, command or path.
pub const MAX_ITEM_BYTES: usize = 32 * 1024;
/// Bound both the initial search and the number of forward reads per call.
const READS_PER_CALL: usize = 4;
/// The job id of the items: a leader's conversation belongs to no job.
pub const LEADER_JOB: &str = "leader";

/// The view a pane shows: the header button's choice, else the room's `[leader] view`, else the
/// general `leader.view`. Other programs than Claude Code always show the terminal.
pub fn view_mode(
    program: &str,
    button: Option<LeaderViewMode>,
    room: Option<LeaderViewMode>,
    general: &str,
) -> LeaderViewMode {
    if program != CHAT_PROGRAM {
        return LeaderViewMode::Terminal;
    }
    button
        .or(room)
        .unwrap_or_else(|| general.parse().unwrap_or_default())
}

/// What one [`TranscriptTail::read`] found.
#[derive(Debug, Default)]
pub struct TailRead {
    pub outcome: ReadOutcome,
    /// The first read started past the beginning of the file.
    pub skipped: bool,
    /// Why the chat cannot stand in for the terminal, when what was read says so.
    pub fallback: Option<Unsupported>,
}

/// Reader of one transcript file. It opens that file and nothing else.
pub struct TranscriptTail {
    path: PathBuf,
    offset: u64,
    started: bool,
    reset_pending: bool,
    parse: ChatParseState,
}

impl TranscriptTail {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
            started: false,
            reset_pending: false,
            parse: ChatParseState::new(LEADER_JOB),
        }
    }

    /// Reads what was appended since the last call. The items of one call are bounded as the
    /// view's own are ([`retain_items`]). A file that is not there yet gives nothing.
    pub fn read(&mut self) -> TailRead {
        let mut read = TailRead::default();
        let len = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata.len(),
            // Claude Code creates the file with its first record.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return read,
            Err(_) => {
                read.fallback = Some(Unsupported::Unreadable);
                return read;
            }
        };
        if self.started && len < self.offset {
            self.started = false;
            self.parse = ChatParseState::new(LEADER_JOB);
            self.reset_pending = true;
        }
        if !self.started {
            match history_start(&self.path, len) {
                Ok(Some(start)) => self.offset = start,
                Ok(None) => return read,
                Err(_) => {
                    read.fallback = Some(Unsupported::Unreadable);
                    return read;
                }
            }
            self.started = true;
            read.skipped = self.offset > 0;
        }
        for _ in 0..READS_PER_CALL {
            let Ok(chunk) = read_transcript(&self.path, &mut self.parse, self.offset) else {
                read.fallback = Some(Unsupported::Unreadable);
                break;
            };
            self.offset = chunk.next_offset;
            read.fallback = chunk.unsupported;
            let mut items = Vec::new();
            for item in chunk.items {
                match shown(item) {
                    Ok(item) => items.extend(item),
                    Err(reason) => read.fallback = read.fallback.or(Some(reason)),
                }
            }
            retain_items(&mut read.outcome.items, items);
            if !chunk.more || read.fallback.is_some() {
                break;
            }
        }
        // A rewrite may leave the file empty or mid-record for several polls. Replace the
        // visible history only when there is something to show in its place.
        if self.reset_pending && !read.outcome.items.is_empty() {
            read.outcome.reset = true;
            self.reset_pending = false;
        }
        read
    }
}

/// Find a whole-record boundary, keeping the usual recent window and looking further back
/// for the latest prompt and reply. Replay forwards so tool results see their requests.
fn history_start(path: &Path, len: u64) -> io::Result<Option<u64>> {
    if len <= INITIAL_BYTES {
        return Ok(Some(0));
    }
    let mut file = open_nofollow(path, OpenOptions::new().read(true))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }

    let base = len.saturating_sub(INITIAL_BYTES * READS_PER_CALL as u64);
    let mut bytes = vec![0; (len - base) as usize];
    let mut start = bytes.len();
    let mut end = None;
    let mut history = None;
    let mut prompt = false;
    let mut reply = false;
    let mut probe = ChatParseState::new(LEADER_JOB);
    while start > 0 {
        let previous = start.saturating_sub(INITIAL_BYTES as usize);
        file.seek(SeekFrom::Start(base + previous as u64))?;
        file.read_exact(&mut bytes[previous..start])?;

        // Carry the end across blocks. The first newline skips any unfinished suffix,
        // and only the actual start of the file can stand in for a preceding newline.
        let boundaries = bytes[previous..start]
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, &byte)| (byte == b'\n').then_some(previous + index + 1))
            .chain((previous == 0 && base == 0).then_some(0));
        for boundary in boundaries {
            let offset = base + boundary as u64;
            if offset >= len - INITIAL_BYTES {
                history = Some(offset);
            }
            let Some(last) = end.replace(boundary) else {
                continue;
            };
            if let RecordClass::Shown(items) =
                classify_line(&mut probe, &bytes[boundary..last], offset)
            {
                // Outside the usual window, extend only for a missing speaker. A log
                // with just one speaker can still start near its end.
                for item in items {
                    match item.kind {
                        ChatKind::LeaderMessage { .. } if !prompt => prompt = true,
                        ChatKind::AgentMessage { .. } if !reply => reply = true,
                        _ => continue,
                    }
                    history = Some(offset);
                }
            }
            if prompt && reply && offset <= len - INITIAL_BYTES {
                break;
            }
        }
        if prompt && reply {
            break;
        }
        start = previous;
    }
    Ok(history.or_else(|| end.map(|boundary| base + boundary as u64)))
}

/// The item as the view keeps it: no token counts (they draw nothing), and long commands and
/// paths cut, as the terminal cuts them. A message is never cut: one too long is refused.
fn shown(mut item: ChatItem) -> Result<Option<ChatItem>, Unsupported> {
    match &mut item.kind {
        ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => {
            if text.len() > MAX_ITEM_BYTES {
                return Err(Unsupported::TooLong);
            }
        }
        ChatKind::Command { command, .. } => clip(command),
        ChatKind::FileChange { path, .. } => clip(path),
        ChatKind::Thinking => {}
        ChatKind::Usage { .. } => return Ok(None),
    }
    Ok(Some(item))
}

/// Cuts `text` to at most [`MAX_ITEM_BYTES`] on a char boundary, ending in `…` when cut.
fn clip(text: &mut String) {
    if text.len() <= MAX_ITEM_BYTES {
        return;
    }
    let mut end = MAX_ITEM_BYTES - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
    text.shrink_to_fit();
}

#[cfg(test)]
mod tests {
    use std::{fs::OpenOptions, io::Write};

    use tempfile::tempdir;

    use super::*;

    fn prompt(id: usize, text: &str) -> String {
        format!(
            r#"{{"type":"user","uuid":"u{id}","message":{{"role":"user","content":"{text}"}}}}"#
        ) + "\n"
    }

    fn texts(read: &TailRead) -> Vec<&str> {
        read.outcome
            .items
            .iter()
            .filter_map(|item| match &item.kind {
                ChatKind::LeaderMessage { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn append(path: &std::path::Path, text: &str) {
        OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn the_button_wins_over_the_room_and_the_room_over_the_general_setting() {
        use LeaderViewMode::{Chat, Terminal};
        assert_eq!(view_mode("claude", None, None, "terminal"), Terminal);
        assert_eq!(view_mode("claude", None, None, "chat"), Chat);
        assert_eq!(view_mode("claude", None, Some(Terminal), "chat"), Terminal);
        assert_eq!(view_mode("claude", Some(Chat), Some(Terminal), "x"), Chat);
        assert_eq!(view_mode("claude", None, None, "unknown"), Terminal);
        assert_eq!(view_mode("codex", Some(Chat), Some(Chat), "chat"), Terminal);
    }

    #[test]
    fn reads_what_is_appended_and_starts_over_after_a_truncation() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut tail = TranscriptTail::new(&path);
        let missing = tail.read();
        assert!(missing.fallback.is_none() && missing.outcome.items.is_empty());

        fs::write(&path, prompt(1, "one") + &prompt(2, "two")).unwrap();
        let first = tail.read();
        assert_eq!(texts(&first), ["one", "two"]);
        assert!(!first.skipped && !first.outcome.reset && first.fallback.is_none());
        assert!(tail.read().outcome.items.is_empty());

        append(&path, &prompt(3, "three"));
        assert_eq!(texts(&tail.read()), ["three"]);

        fs::write(&path, prompt(4, "four")).unwrap();
        let again = tail.read();
        assert!(again.outcome.reset);
        assert_eq!(texts(&again), ["four"]);
    }

    #[test]
    fn a_large_transcript_is_read_from_its_end() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let filler = "x".repeat(MAX_ITEM_BYTES);
        let mut all = String::new();
        let mut count = 0;
        while all.len() as u64 <= 2 * INITIAL_BYTES {
            all.push_str(&prompt(count, &filler));
            count += 1;
        }
        all.push_str(&prompt(count, "last"));
        fs::write(&path, &all).unwrap();
        let read = TranscriptTail::new(&path).read();
        assert!(read.skipped && read.fallback.is_none());
        assert!(read.outcome.items.len() < count);
        assert_eq!(texts(&read).last(), Some(&"last"));
    }

    #[test]
    fn finds_both_speakers_across_a_long_bookkeeping_suffix_and_retries_a_partial_line() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let reply =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"answer"}]}}"#;
        let mut log = prompt(1, "question");
        log.push_str(&format!(
            "{{\"type\":\"progress\",\"data\":\"{}\"}}\n",
            "x".repeat(INITIAL_BYTES as usize)
        ));
        log.push_str(reply);
        log.push('\n');
        log.push_str(&format!(
            "{{\"type\":\"summary\",\"data\":\"{}\"}}\n",
            "x".repeat(INITIAL_BYTES as usize)
        ));
        let next = prompt(2, "next");
        log.push_str(&next[..10]);
        fs::write(&path, log).unwrap();

        let mut tail = TranscriptTail::new(&path);
        let first = tail.read();
        assert!(first.fallback.is_none());
        assert_eq!(texts(&first), ["question"]);
        assert!(
            matches!(&first.outcome.items[1].kind, ChatKind::AgentMessage { text, .. } if text == "answer")
        );
        append(&path, &next[10..]);
        assert_eq!(texts(&tail.read()), ["next"]);
        assert!(tail.read().outcome.items.is_empty());
    }

    #[test]
    fn a_long_command_run_keeps_the_conversation_and_resolves_the_last_command() {
        use roomia_core::chat::CommandStatus;

        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut log = prompt(1, "question");
        log.push_str(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"answer"}]}}"#,
        );
        log.push('\n');
        let command = "x".repeat(8192);
        for id in 0..600 {
            log.push_str(&format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Bash","id":"{id}","input":{{"command":"{command}"}}}}]}}}}"#
            ));
            log.push('\n');
        }
        assert!(log.len() as u64 > INITIAL_BYTES);
        fs::write(&path, log).unwrap();
        let mut tail = TranscriptTail::new(&path);
        let first = tail.read();
        assert!(first.fallback.is_none());
        assert_eq!(texts(&first), ["question"]);
        assert!(
            matches!(&first.outcome.items[1].kind, ChatKind::AgentMessage { text, .. } if text == "answer")
        );
        assert!(first.outcome.items.len() <= 500);

        append(
            &path,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"599"}]}}"#,
        );
        append(&path, "\n");
        let result = tail.read();
        assert!(matches!(
            result.outcome.items[0].kind,
            ChatKind::Command {
                status: CommandStatus::Completed,
                ..
            }
        ));
    }

    #[test]
    fn an_empty_rewrite_waits_for_visible_replacement_items_before_resetting() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        fs::write(&path, prompt(1, "previous")).unwrap();
        let mut tail = TranscriptTail::new(&path);
        let mut state = super::super::chat::ChatState::new(dir.path(), LEADER_JOB, "");
        state.apply(tail.read().outcome);

        fs::write(&path, "").unwrap();
        assert!(!state.apply(tail.read().outcome));
        let line = prompt(2, "replacement");
        append(&path, &line[..10]);
        assert!(!state.apply(tail.read().outcome));
        assert!(!state.is_empty());

        append(&path, &line[10..]);
        let read = tail.read();
        assert!(read.outcome.reset);
        assert_eq!(texts(&read), ["replacement"]);
        state.apply(read.outcome);
        assert_eq!(state.display_items().len(), 1);
    }

    #[test]
    fn a_message_too_long_to_keep_falls_back_and_a_line_being_written_does_not() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let line = prompt(1, "one");
        fs::write(&path, &line[..10]).unwrap();
        let mut tail = TranscriptTail::new(&path);
        assert!(tail.read().fallback.is_none());
        append(&path, &line[10..]);
        assert_eq!(texts(&tail.read()), ["one"]);
        append(&path, &prompt(2, &"x".repeat(MAX_ITEM_BYTES + 1)));
        assert_eq!(tail.read().fallback, Some(Unsupported::TooLong));
    }

    #[test]
    fn long_texts_are_cut_on_a_char_boundary() {
        let mut text = "é".repeat(MAX_ITEM_BYTES);
        clip(&mut text);
        assert!(text.len() <= MAX_ITEM_BYTES);
        assert!(text.ends_with('…'));
        let mut short = "short".to_owned();
        clip(&mut short);
        assert_eq!(short, "short");
    }
}
