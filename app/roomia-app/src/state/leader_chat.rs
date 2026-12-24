//! Data behind the chat view of a leader pane: which view a pane shows, and the bounded reader
//! of the leader's own Claude Code transcript. Plain blocking code with no UI types.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use roomia_core::{
    chat::{ChatItem, ChatKind, ChatParseState, transcript::read_transcript},
    settings::LeaderViewMode,
};

use super::job_read::{ReadOutcome, retain_items};

/// The only program whose transcript the chat view reads.
pub const CHAT_PROGRAM: &str = "claude";
/// Bytes read from the end of a transcript on the first read.
pub const INITIAL_BYTES: u64 = 4 * 1024 * 1024;
/// Most bytes kept of one message, command or path.
pub const MAX_ITEM_BYTES: usize = 32 * 1024;
/// Most chunks (about 4 MiB each) one call reads.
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
    /// The file is there and cannot be read.
    pub failed: bool,
}

/// Reader of one transcript file. It opens that file and nothing else.
pub struct TranscriptTail {
    path: PathBuf,
    offset: u64,
    started: bool,
    parse: ChatParseState,
}

impl TranscriptTail {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
            started: false,
            parse: ChatParseState::new(LEADER_JOB),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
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
                read.failed = true;
                return read;
            }
        };
        if self.started && len < self.offset {
            self.started = false;
            self.parse = ChatParseState::new(LEADER_JOB);
            read.outcome.reset = true;
        }
        if !self.started {
            self.started = true;
            // A line cut by this offset is not a record and gives no items.
            self.offset = len.saturating_sub(INITIAL_BYTES);
            read.skipped = self.offset > 0;
        }
        for _ in 0..READS_PER_CALL {
            let Ok(chunk) = read_transcript(&self.path, &mut self.parse, self.offset) else {
                read.failed = true;
                break;
            };
            self.offset = chunk.next_offset;
            retain_items(
                &mut read.outcome.items,
                chunk.items.into_iter().filter_map(shown).collect(),
            );
            if !chunk.more {
                break;
            }
        }
        read
    }
}

/// The item as the view keeps it: no token counts (they draw nothing), and long texts cut.
fn shown(mut item: ChatItem) -> Option<ChatItem> {
    match &mut item.kind {
        ChatKind::LeaderMessage { text } | ChatKind::AgentMessage { text, .. } => clip(text),
        ChatKind::Command { command, .. } => clip(command),
        ChatKind::FileChange { path, .. } => clip(path),
        ChatKind::Thinking => {}
        ChatKind::Usage { .. } => return None,
    }
    Some(item)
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

    fn append(path: &Path, text: &str) {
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
        assert!(!missing.failed && missing.outcome.items.is_empty());

        fs::write(&path, prompt(1, "one") + &prompt(2, "two")).unwrap();
        let first = tail.read();
        assert_eq!(texts(&first), ["one", "two"]);
        assert!(!first.skipped && !first.outcome.reset && !first.failed);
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
        let filler = "x".repeat(64 * 1024);
        let mut all = String::new();
        let mut count = 0;
        while all.len() as u64 <= 2 * INITIAL_BYTES {
            all.push_str(&prompt(count, &filler));
            count += 1;
        }
        all.push_str(&prompt(count, "last"));
        fs::write(&path, &all).unwrap();
        let read = TranscriptTail::new(&path).read();
        assert!(read.skipped);
        assert!(read.outcome.items.len() < count);
        assert_eq!(texts(&read).last(), Some(&"last"));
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
