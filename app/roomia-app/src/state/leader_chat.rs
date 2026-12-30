//! Data behind the chat view of a leader pane: which view a pane shows, and the bounded reader
//! of the leader's own Claude Code transcript. Plain blocking code with no UI types.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

use roomia_core::{
    chat::{
        ChatItem, ChatKind, ChatParseState,
        transcript::{
            RecordClass, Speaker, Unsupported, classify_line, read_transcript_file, speaker,
        },
    },
    leader_input::Delivery,
    settings::LeaderViewMode,
};

use roomia_platform::fs::{FileKey, handle_key, open_nofollow};

use super::job_read::{ReadOutcome, merge_items, retain_items, trim_items};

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

/// What the app can do with a leader of one program. Each is verified on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// The chat view can mirror the conversation.
    pub reads_transcript: bool,
    pub delivery: Option<Delivery>,
    /// The app can change the model of the running session.
    pub selects_model: bool,
}

pub fn capabilities(program: &str) -> Capabilities {
    Capabilities {
        reads_transcript: program == CHAT_PROGRAM,
        delivery: Delivery::of(program),
        // No program has a verified way yet.
        selects_model: false,
    }
}

/// The view a pane shows: the header button's choice, else the room's `[leader] view`, else the
/// general `leader.view`. A program whose transcript cannot be read always shows the terminal.
pub fn view_mode(
    program: &str,
    button: Option<LeaderViewMode>,
    room: Option<LeaderViewMode>,
    general: &str,
) -> LeaderViewMode {
    if !capabilities(program).reads_transcript {
        return LeaderViewMode::Terminal;
    }
    button
        .or(room)
        .unwrap_or_else(|| general.parse().unwrap_or_default())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    #[default]
    Waiting,
    Complete,
    Incomplete,
}

/// What one [`TranscriptTail::read`] found.
#[derive(Debug, Default)]
pub struct TailRead {
    pub outcome: ReadOutcome,
    /// The first read started past the beginning of the file.
    pub skipped: bool,
    /// Exclusive byte limit for a backwards read, including any records evicted in this beat.
    pub before: u64,
    pub progress: Progress,
    /// Why the chat cannot stand in for the terminal, when what was read says so.
    pub fallback: Option<Unsupported>,
}

/// The file and the bytes immediately preceding the next unread record. The key
/// catches renames and the boundary catches truncation followed by regrowth.
struct Cursor {
    key: FileKey,
    offset: u64,
    boundary: Vec<u8>,
}

impl Cursor {
    fn matches(&self, file: &mut File, len: u64) -> io::Result<bool> {
        if len < self.offset || handle_key(file)? != self.key {
            return Ok(false);
        }
        let mut bytes = vec![0; self.boundary.len()];
        file.seek(SeekFrom::Start(self.offset - bytes.len() as u64))?;
        file.read_exact(&mut bytes)?;
        Ok(bytes == self.boundary)
    }

    fn save(file: &mut File, offset: u64) -> io::Result<Self> {
        let mut boundary = vec![0; offset.min(4096) as usize];
        file.seek(SeekFrom::Start(offset - boundary.len() as u64))?;
        file.read_exact(&mut boundary)?;
        Ok(Self {
            key: handle_key(file)?,
            offset,
            boundary,
        })
    }
}

/// Reader of one transcript file. It opens that file and nothing else.
pub struct TranscriptTail {
    path: PathBuf,
    cursor: Option<Cursor>,
    /// While a replacement is unfinished, keep its history limit separate from the old view.
    reset_before: Option<u64>,
    parse: ChatParseState,
}

impl TranscriptTail {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            cursor: None,
            reset_before: None,
            parse: ChatParseState::new(LEADER_JOB),
        }
    }

    /// Reads what was appended since the last call. The items of one call are bounded as the
    /// view's own are ([`retain_items`]). A file that is not there yet gives nothing.
    pub fn read(&mut self) -> TailRead {
        let mut read = TailRead::default();
        let mut file = match open_nofollow(&self.path, OpenOptions::new().read(true)) {
            Ok(file) => file,
            // Claude Code creates the file with its first record.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.restart();
                return read;
            }
            Err(_) => {
                read.fallback = Some(Unsupported::Unreadable);
                return read;
            }
        };
        read.progress = Progress::Incomplete;
        if self.read_file(&mut file, &mut read).is_err() {
            read.fallback = Some(Unsupported::Unreadable);
        }
        read
    }

    fn restart(&mut self) {
        if self.cursor.take().is_some() {
            self.parse = ChatParseState::new(LEADER_JOB);
            self.reset_before = Some(0);
        }
    }

    fn read_file(&mut self, file: &mut File, read: &mut TailRead) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let len = meta.len();
        if let Some(cursor) = &self.cursor
            && !cursor.matches(file, len)?
        {
            self.restart();
        }
        let mut offset = if let Some(cursor) = &self.cursor {
            cursor.offset
        } else {
            let Some(start) = history_start(file, len)? else {
                read.fallback = Some(Unsupported::TooLarge);
                return Ok(());
            };
            read.skipped = start > 0;
            read.before = start;
            start
        };
        for _ in 0..READS_PER_CALL {
            let chunk = read_transcript_file(file, &mut self.parse, offset)?;
            offset = chunk.next_offset;
            read.fallback = chunk.unsupported;
            let mut items = Vec::new();
            for item in chunk.items {
                match shown(item) {
                    Ok(item) => items.extend(item),
                    Err(reason) => read.fallback = read.fallback.or(Some(reason)),
                }
            }
            if let Some(before) = retain_items(&mut read.outcome.items, items) {
                read.before = read.before.max(before);
            }
            if !chunk.more || read.fallback.is_some() {
                break;
            }
        }
        self.cursor = Some(Cursor::save(file, offset)?);
        // A rewrite may leave the file empty or mid-record for several polls. Replace the
        // visible history only when there is something to show in its place.
        if let Some(before) = self.reset_before {
            let before = before.max(read.before);
            if read.outcome.items.is_empty() {
                self.reset_before = Some(before);
                read.before = 0;
            } else {
                read.outcome.reset = true;
                self.reset_before = None;
                read.before = before;
            }
        }
        if offset >= len && self.reset_before.is_none() {
            read.progress = Progress::Complete;
        }
        Ok(())
    }

    /// Replay one older window in file order with a private parser. The live offset and
    /// outstanding tool requests belong exclusively to the forward reader.
    /// A page requested against a replaced file expires. The next live read starts over.
    pub fn read_earlier(&self, before: u64) -> Result<Option<Earlier>, Unsupported> {
        let Some(cursor) = &self.cursor else {
            return Ok(None);
        };
        let mut file = match open_nofollow(&self.path, OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Unsupported::Unreadable),
        };
        let meta = file.metadata().map_err(|_| Unsupported::Unreadable)?;
        if !meta.is_file() {
            return Err(Unsupported::Unreadable);
        }
        if self.reset_before.is_some()
            || before > cursor.offset
            || !cursor
                .matches(&mut file, meta.len())
                .map_err(|_| Unsupported::Unreadable)?
        {
            return Ok(None);
        }
        let (start, bytes) = earlier_window(file, before)?;
        let mut parse = ChatParseState::new(LEADER_JOB);
        let mut items = Vec::new();
        let mut offset = start;
        let mut next = start;
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            match classify_line(&mut parse, line, offset) {
                RecordClass::Shown(record) => {
                    let mut visible = Vec::new();
                    for item in record {
                        visible.extend(shown(item)?);
                    }
                    if !visible.is_empty() {
                        merge_items(&mut items, visible);
                        if let Some(dropped) = trim_items(&mut items, false) {
                            next = next.max(dropped);
                        }
                    }
                }
                RecordClass::LeftOut => {}
                RecordClass::Unsupported(reason) => return Err(reason),
                RecordClass::Incomplete => return Err(Unsupported::Unreadable),
            }
            offset += line.len() as u64;
        }
        // A single record that exceeds the entire retention budget cannot be paged
        // by record boundaries. Avoid an endlessly repeating page.
        if next >= before {
            return Err(Unsupported::TooLarge);
        }
        Ok(Some(Earlier {
            items,
            before: next,
        }))
    }
}

pub struct Earlier {
    pub items: Vec<ChatItem>,
    pub before: u64,
}

/// The cursor may be just inside an evicted record. Include that whole record, and
/// skip a partial record at the other end. A long line can span multiple blocks.
fn earlier_window(mut file: File, before: u64) -> Result<(u64, Vec<u8>), Unsupported> {
    let mut start = before.saturating_sub(INITIAL_BYTES);
    let mut bytes = Vec::new();
    loop {
        let from = start.saturating_sub(1);
        file.seek(SeekFrom::Start(from))
            .map_err(|_| Unsupported::Unreadable)?;
        bytes.resize((before - from) as usize, 0);
        file.read_exact(&mut bytes)
            .map_err(|_| Unsupported::Unreadable)?;
        if from == 0 {
            start = 0;
            break;
        }
        if let Some(index) = bytes.iter().position(|&byte| byte == b'\n')
            && index + 1 < bytes.len()
        {
            start = from + index as u64 + 1;
            bytes.drain(..=index);
            break;
        }
        if before - start >= INITIAL_BYTES * READS_PER_CALL as u64 {
            return Err(Unsupported::TooLarge);
        }
        start = start.saturating_sub(INITIAL_BYTES);
    }
    if bytes.last().is_some_and(|&byte| byte != b'\n') {
        let limit = INITIAL_BYTES * READS_PER_CALL as u64;
        let mut rest = std::io::BufReader::new(file.take(limit - bytes.len() as u64));
        std::io::BufRead::read_until(&mut rest, b'\n', &mut bytes)
            .map_err(|_| Unsupported::Unreadable)?;
        if bytes.last() != Some(&b'\n') || bytes.len() as u64 > limit {
            return Err(Unsupported::TooLarge);
        }
    }
    Ok((start, bytes))
}

/// Find a whole-record boundary, keeping the usual recent window and looking further back
/// for the latest prompt and reply. Replay forwards so tool results see their requests.
fn history_start(file: &mut File, len: u64) -> io::Result<Option<u64>> {
    if len <= INITIAL_BYTES {
        return Ok(Some(0));
    }
    let base = len.saturating_sub(INITIAL_BYTES * READS_PER_CALL as u64);
    let mut bytes = vec![0; (len - base) as usize];
    let mut start = bytes.len();
    let mut end = None;
    let mut history = None;
    let mut prompt = false;
    let mut reply = false;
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
            // Outside the usual window, extend only for a missing speaker.
            match speaker(&bytes[boundary..last]) {
                Some(Speaker::User) if !prompt => prompt = true,
                Some(Speaker::Assistant) if !reply => reply = true,
                _ => continue,
            }
            history = Some(offset);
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
    use std::{fs, io::Write};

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
    fn reading_delivery_and_model_selection_are_separate() {
        let claude = capabilities("claude");
        assert!(claude.reads_transcript && !claude.selects_model);
        assert_eq!(claude.delivery, Some(Delivery::Terminal));
        // Codex can be sent to although its conversation cannot be read.
        let codex = capabilities("codex");
        assert!(!codex.reads_transcript && !codex.selects_model);
        assert_eq!(codex.delivery, Some(Delivery::CodexQueue));
        assert_eq!(capabilities("gemini").delivery, None);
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
    fn progress_tracks_missing_empty_and_unfinished_transcripts() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut tail = TranscriptTail::new(&path);
        assert_eq!(tail.read().progress, Progress::Waiting);
        fs::write(&path, "").unwrap();
        assert_eq!(tail.read().progress, Progress::Complete);
        let line = prompt(1, "one");
        append(&path, &line[..10]);
        assert_eq!(tail.read().progress, Progress::Incomplete);
        append(&path, &line[10..]);
        assert_eq!(tail.read().progress, Progress::Complete);
    }

    #[test]
    fn replacement_of_equal_length_resets_the_reader_and_rejects_old_pages() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let previous = prompt(1, "old");
        fs::write(&path, &previous).unwrap();
        let mut tail = TranscriptTail::new(&path);
        assert_eq!(texts(&tail.read()), ["old"]);

        let other = dir.path().join("other.jsonl");
        fs::write(&other, prompt(1, "new")).unwrap();
        fs::rename(&other, &path).unwrap();
        assert!(tail.read_earlier(previous.len() as u64).unwrap().is_none());
        let replaced = tail.read();
        assert!(replaced.outcome.reset);
        assert_eq!(texts(&replaced), ["new"]);
        assert!(tail.read().outcome.items.is_empty());
    }

    #[test]
    fn truncation_and_regrowth_between_polls_replays_from_a_whole_record() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        fs::write(&path, prompt(1, "old")).unwrap();
        let mut tail = TranscriptTail::new(&path);
        tail.read();
        fs::write(&path, prompt(2, "replacement") + &prompt(3, "next")).unwrap();
        let read = tail.read();
        assert!(read.outcome.reset);
        assert_eq!(texts(&read), ["replacement", "next"]);
        assert_eq!(read.fallback, None);
    }

    #[test]
    fn a_disappearing_file_discards_the_interrupted_record_and_open_commands() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let command = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","id":"run","input":{"command":"ls"}}]}}"#;
        fs::write(&path, format!("{command}\n{{\"type\":")).unwrap();
        let mut tail = TranscriptTail::new(&path);
        assert_eq!(tail.read().progress, Progress::Incomplete);
        fs::remove_file(&path).unwrap();
        assert_eq!(tail.read().progress, Progress::Waiting);
        let result =
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"run"}]}}"#;
        fs::write(&path, format!("{result}\n{}", prompt(2, "new"))).unwrap();
        let read = tail.read();
        assert!(read.outcome.reset);
        assert_eq!(read.outcome.items.len(), 1);
        assert_eq!(texts(&read), ["new"]);
    }

    #[test]
    fn a_partial_record_waits_but_a_damaged_completed_line_requires_the_terminal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        fs::write(&path, prompt(1, "first") + "{\"type\":").unwrap();
        let mut tail = TranscriptTail::new(&path);
        let first = tail.read();
        assert_eq!(texts(&first), ["first"]);
        assert_eq!(first.progress, Progress::Incomplete);
        assert_eq!(tail.read().fallback, None);
        append(&path, &prompt(2, "next"));
        assert_eq!(tail.read().fallback, Some(Unsupported::Malformed));
    }

    #[test]
    fn an_unverifiable_new_reply_sets_the_terminal_reason() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        fs::write(&path, prompt(1, "question")).unwrap();
        let mut tail = TranscriptTail::new(&path);
        assert_eq!(tail.read().fallback, None);
        append(
            &path,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"    indented"}]}}"#,
        );
        append(&path, "\n");
        assert_eq!(tail.read().fallback, Some(Unsupported::Mismatch));
    }

    #[test]
    fn pages_recover_evictions_even_within_the_initial_window() {
        use super::super::job_read::MAX_ITEMS;

        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let count = 2 * MAX_ITEMS + 1;
        let log: String = (0..count).map(|i| prompt(i, "same text")).collect();
        fs::write(&path, &log).unwrap();
        let mut tail = TranscriptTail::new(&path);
        let latest = tail.read();
        assert!(!latest.skipped);
        assert_eq!(latest.outcome.items.len(), MAX_ITEMS);
        let mut items = latest.outcome.items;
        let mut before = latest.before;
        while before > 0 {
            let page = tail.read_earlier(before).unwrap().unwrap();
            assert!(page.before < before);
            assert!(page.items.len() <= MAX_ITEMS);
            before = page.before;
            items.splice(..0, page.items);
        }
        assert_eq!(items.len(), count);
        for (index, item) in items.iter().enumerate() {
            assert_eq!(item.event_id.as_deref(), Some(format!("u{index}").as_str()));
        }
        append(&path, &prompt(count, "new"));
        assert_eq!(texts(&tail.read()), ["new"]);
    }

    #[test]
    fn backward_read_aligns_whole_records_and_leaves_live_commands_open() {
        use roomia_core::chat::CommandStatus;

        let dir = tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut log = prompt(1, "old");
        log.push_str(&format!(
            "{{\"type\":\"progress\",\"data\":\"{}\"}}\n",
            "x".repeat(INITIAL_BYTES as usize)
        ));
        log.push_str(&prompt(2, "recent"));
        log.push_str(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","id":"run","input":{"command":"ls"}}]}}"#);
        log.push('\n');
        fs::write(&path, log).unwrap();
        let mut tail = TranscriptTail::new(&path);
        let live = tail.read();
        assert!(live.skipped);
        let page = tail.read_earlier(live.before).unwrap().unwrap();
        assert_eq!(page.before, 0);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].event_id.as_deref(), Some("u1"));
        append(
            &path,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"run"}]}}"#,
        );
        append(&path, "\n");
        assert!(matches!(
            tail.read().outcome.items[0].kind,
            ChatKind::Command {
                status: CommandStatus::Completed,
                ..
            }
        ));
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
